// Rolling disk-backed read-ahead block cache for VOD/series playback.
//
// Stores completed 1 MiB blocks under `<root>/<key_hash>/b_<idx>.blk` with atomic temp+rename
// writes on a bounded background thread (`spool-disk-writer`). Playback never blocks if the
// writer channel is full: excess writes are dropped cleanly.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_MAX_DISK_BYTES: u64 = 16 * 1024 * 1024 * 1024; // 16 GiB

const GIB: u64 = 1024 * 1024 * 1024;
const MIN_FREE_E_BYTES: u64 = 25 * GIB;
const MIN_FREE_D_BYTES: u64 = 12 * GIB;
const WRITER_QUEUE_CAP: usize = 64;
const META_FLUSH_INTERVAL_MS: i64 = 10_000;

static STORE: RwLock<Option<Arc<DiskCacheStore>>> = RwLock::new(None);
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(windows)]
fn free_bytes(path: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut avail: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut total_free)
    };
    if ok != 0 {
        avail
    } else {
        0
    }
}

#[cfg(not(windows))]
fn free_bytes(_path: &Path) -> u64 {
    0
}

fn select_root(custom_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = custom_dir {
        if !p.as_os_str().is_empty() {
            return Some(p.to_path_buf());
        }
        return None;
    }
    if let Ok(env_dir) = std::env::var("PHOSPHOR_SPOOL_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let e_drive = Path::new(r"E:\");
    if e_drive.exists() && free_bytes(e_drive) >= MIN_FREE_E_BYTES {
        return Some(PathBuf::from(r"E:\PhosphorSpoolCache"));
    }
    let d_drive = Path::new(r"D:\");
    if d_drive.exists() && free_bytes(d_drive) >= MIN_FREE_D_BYTES {
        return Some(PathBuf::from(r"D:\PhosphorSpoolCache"));
    }
    None
}

fn is_valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'_' || b == b'-')
}

fn fnv1a_128(bytes: &[u8]) -> u128 {
    const OFFSET: u128 = 0x6c62272e07bb0142_62b821756295c58d;
    const PRIME: u128 = 0x0000000001000000_000000000000013b;
    let mut h = OFFSET;
    for &b in bytes {
        h ^= b as u128;
        h = h.wrapping_mul(PRIME);
    }
    h
}

/// Derive a deterministic, credential-free 32-char lowercase hex key from the media path suffix.
///
/// Strips scheme, authority (`user:pass@host:port`), query, and fragment, then extracts only the
/// media path suffix (handling both `/movie/12345.mkv` and credentialed 4-segment paths like
/// `/movie/<user>/<pass>/12345.mkv`).
pub fn key_for_url(url: &str) -> String {
    let trimmed = url.trim();
    let no_qf = trimmed.split(&['?', '#'][..]).next().unwrap_or("");
    let path_part = if let Some(idx) = no_qf.find("://") {
        let after_scheme = &no_qf[idx + 3..];
        match after_scheme.find('/') {
            Some(slash) => &after_scheme[slash..],
            None => "",
        }
    } else {
        no_qf
    };

    let segs: Vec<&str> = path_part.split('/').filter(|s| !s.is_empty()).collect();
    let suffix = if segs.len() >= 4
        && matches!(segs[segs.len() - 4], "movie" | "series" | "live")
    {
        format!("{}/{}", segs[segs.len() - 4], segs[segs.len() - 1])
    } else if segs.len() >= 2 {
        format!("{}/{}", segs[segs.len() - 2], segs[segs.len() - 1])
    } else if segs.len() == 1 {
        segs[0].to_string()
    } else {
        String::new()
    };

    format!("{:032x}", fnv1a_128(suffix.as_bytes()))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct TitleMeta {
    total: Option<u64>,
    last_used: i64,
}

#[derive(Debug, Default)]
struct EntryInfo {
    bytes: u64,
    total: Option<u64>,
    last_used: i64,
    last_meta_flush_ms: i64,
    seq: u64,
    block_sizes: HashMap<u64, u64>,
}

struct CacheIndex {
    entries: HashMap<String, EntryInfo>,
    seq_counter: u64,
}

impl CacheIndex {
    fn next_seq(&mut self) -> u64 {
        self.seq_counter = self.seq_counter.wrapping_add(1);
        self.seq_counter
    }
}

enum WriteCmd {
    Block {
        key: String,
        idx: u64,
        total: Option<u64>,
        data: Bytes,
    },
    Touch {
        key: String,
        last_used: i64,
        total: Option<u64>,
    },
    #[allow(dead_code)]
    Flush(mpsc::SyncSender<()>),
}

fn write_atomic(dest: &Path, data: &[u8]) -> std::io::Result<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("blk");
    let tmp_name = format!(".{fname}.{}.{seq}.tmp", std::process::id());
    let tmp = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };
    if let Err(e) = std::fs::write(&tmp, data) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if std::fs::rename(&tmp, dest).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(dest);
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn parse_block_idx(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("b_")?.strip_suffix(".blk")?;
    rest.parse::<u64>().ok()
}

fn scan_existing_root(dir: &Path) -> (HashMap<String, EntryInfo>, u64) {
    let mut entries = HashMap::new();
    let mut total_used = 0u64;
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (entries, 0);
    };
    for ent in rd.flatten() {
        let path = ent.path();
        if !path.is_dir() {
            continue;
        }
        let Some(key) = ent.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        if !is_valid_key(&key) {
            continue;
        }

        let meta_path = path.join("meta.json");
        let meta: TitleMeta = std::fs::read(&meta_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();

        let mut info = EntryInfo {
            total: meta.total.filter(|&t| t > 0),
            last_used: meta.last_used,
            ..Default::default()
        };

        if let Ok(inner) = std::fs::read_dir(&path) {
            for f in inner.flatten() {
                let fpath = f.path();
                let Some(fname) = f.file_name().to_str().map(|s| s.to_string()) else {
                    continue;
                };
                if fname.ends_with(".tmp") {
                    let _ = std::fs::remove_file(&fpath);
                    continue;
                }
                if let Some(idx) = parse_block_idx(&fname) {
                    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                    if len == 0 {
                        let _ = std::fs::remove_file(&fpath);
                        continue;
                    }
                    info.block_sizes.insert(idx, len);
                    info.bytes += len;
                }
            }
        }

        if info.bytes == 0 && info.total.is_none() {
            let _ = std::fs::remove_dir_all(&path);
            continue;
        }
        total_used += info.bytes;
        entries.insert(key, info);
    }
    (entries, total_used)
}

pub struct DiskCacheStore {
    dir: PathBuf,
    max_bytes: u64,
    used_bytes: Arc<AtomicU64>,
    hits: Arc<AtomicU64>,
    writes: Arc<AtomicU64>,
    evictions: Arc<AtomicU64>,
    index: Arc<Mutex<CacheIndex>>,
    tx: Mutex<Option<mpsc::SyncSender<WriteCmd>>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl DiskCacheStore {
    pub fn open(dir: PathBuf, max_bytes: u64) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let (entries, initial_used) = scan_existing_root(&dir);
        let used_bytes = Arc::new(AtomicU64::new(initial_used));
        let hits = Arc::new(AtomicU64::new(0));
        let writes = Arc::new(AtomicU64::new(0));
        let evictions = Arc::new(AtomicU64::new(0));
        let index = Arc::new(Mutex::new(CacheIndex {
            entries,
            seq_counter: 0,
        }));

        let (tx, rx) = mpsc::sync_channel::<WriteCmd>(WRITER_QUEUE_CAP);

        let w_dir = dir.clone();
        let w_used = used_bytes.clone();
        let w_writes = writes.clone();
        let w_evictions = evictions.clone();
        let w_index = index.clone();

        let handle = std::thread::Builder::new()
            .name("spool-disk-writer".into())
            .spawn(move || {
                writer_loop(
                    w_dir,
                    max_bytes,
                    rx,
                    w_used,
                    w_writes,
                    w_evictions,
                    w_index,
                );
            })?;

        Ok(Self {
            dir,
            max_bytes,
            used_bytes,
            hits,
            writes,
            evictions,
            index,
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(handle)),
        })
    }

    pub fn known_total(&self, key: &str) -> Option<u64> {
        if !is_valid_key(key) {
            return None;
        }
        let g = self.index.lock().unwrap();
        g.entries.get(key).and_then(|e| e.total).filter(|&t| t > 0)
    }

    pub fn read_block(&self, key: &str, idx: u64) -> Option<Bytes> {
        if !is_valid_key(key) {
            return None;
        }
        let blk_path = self.dir.join(key).join(format!("b_{idx}.blk"));
        let data = std::fs::read(&blk_path).ok()?;
        if data.is_empty() {
            return None;
        }

        self.hits.fetch_add(1, Ordering::Relaxed);
        let now = now_ms();
        let touch_cmd = {
            let mut g = self.index.lock().unwrap();
            let seq = g.next_seq();
            if let Some(entry) = g.entries.get_mut(key) {
                entry.last_used = now;
                entry.seq = seq;
                if now - entry.last_meta_flush_ms >= META_FLUSH_INTERVAL_MS {
                    entry.last_meta_flush_ms = now;
                    Some(WriteCmd::Touch {
                        key: key.to_string(),
                        last_used: now,
                        total: entry.total,
                    })
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(cmd) = touch_cmd {
            self.try_send(cmd);
        }

        Some(Bytes::from(data))
    }

    pub fn write_block(&self, key: String, idx: u64, total: Option<u64>, data: Bytes) {
        if !is_valid_key(&key) || data.is_empty() || self.max_bytes == 0 {
            return;
        }
        self.try_send(WriteCmd::Block {
            key,
            idx,
            total: total.filter(|&t| t > 0),
            data,
        });
    }

    fn try_send(&self, cmd: WriteCmd) {
        let g = self.tx.lock().unwrap();
        if let Some(ref tx) = *g {
            let _ = tx.try_send(cmd);
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn flush(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let sent = {
            let g = self.tx.lock().unwrap();
            if let Some(ref tx) = *g {
                tx.send(WriteCmd::Flush(ack_tx)).is_ok()
            } else {
                false
            }
        };
        if sent {
            let _ = ack_rx.recv();
        }
    }

    pub fn stats(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": true,
            "dir": self.dir.display().to_string(),
            "usedMB": self.used_bytes.load(Ordering::Relaxed) >> 20,
            "capMB": self.max_bytes >> 20,
            "hits": self.hits.load(Ordering::Relaxed),
            "writes": self.writes.load(Ordering::Relaxed),
            "evictions": self.evictions.load(Ordering::Relaxed),
        })
    }
}

impl Drop for DiskCacheStore {
    fn drop(&mut self) {
        if let Ok(mut g) = self.tx.lock() {
            g.take();
        }
        if let Ok(mut g) = self.worker.lock() {
            if let Some(h) = g.take() {
                let _ = h.join();
            }
        }
    }
}

fn writer_loop(
    root: PathBuf,
    max_bytes: u64,
    rx: mpsc::Receiver<WriteCmd>,
    used_bytes: Arc<AtomicU64>,
    writes: Arc<AtomicU64>,
    evictions: Arc<AtomicU64>,
    index: Arc<Mutex<CacheIndex>>,
) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WriteCmd::Flush(ack) => {
                let _ = ack.send(());
            }
            WriteCmd::Touch {
                key,
                last_used,
                total,
            } => {
                let title_dir = root.join(&key);
                if title_dir.is_dir() {
                    let meta = TitleMeta { total, last_used };
                    if let Ok(bytes) = serde_json::to_vec(&meta) {
                        let _ = write_atomic(&title_dir.join("meta.json"), &bytes);
                    }
                }
            }
            WriteCmd::Block {
                key,
                idx,
                total,
                data,
            } => {
                handle_write_block(
                    &root,
                    max_bytes,
                    &key,
                    idx,
                    total,
                    &data,
                    &used_bytes,
                    &writes,
                    &evictions,
                    &index,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_write_block(
    root: &Path,
    max_bytes: u64,
    key: &str,
    idx: u64,
    total: Option<u64>,
    data: &[u8],
    used_bytes: &AtomicU64,
    writes: &AtomicU64,
    evictions: &AtomicU64,
    index: &Mutex<CacheIndex>,
) {
    let title_dir = root.join(key);
    if std::fs::create_dir_all(&title_dir).is_err() {
        return;
    }

    let new_len = data.len() as u64;
    let already_exact = {
        let g = index.lock().unwrap();
        g.entries
            .get(key)
            .is_some_and(|e| e.block_sizes.get(&idx) == Some(&new_len))
    };

    if !already_exact {
        let blk_path = title_dir.join(format!("b_{idx}.blk"));
        if write_atomic(&blk_path, data).is_err() {
            return;
        }
        writes.fetch_add(1, Ordering::Relaxed);
    }

    let now = now_ms();
    let meta_to_write: Option<TitleMeta> = {
        let mut g = index.lock().unwrap();
        let seq = g.next_seq();
        let entry = g.entries.entry(key.to_string()).or_default();
        let old_len = if already_exact {
            new_len
        } else {
            entry.block_sizes.insert(idx, new_len).unwrap_or(0)
        };
        if new_len != old_len {
            entry.bytes = entry.bytes.saturating_sub(old_len).saturating_add(new_len);
            if new_len > old_len {
                used_bytes.fetch_add(new_len - old_len, Ordering::Relaxed);
            } else {
                used_bytes.fetch_sub(old_len - new_len, Ordering::Relaxed);
            }
        }
        entry.last_used = now;
        entry.seq = seq;

        let total_updated = if entry.total.is_none() && total.is_some() {
            entry.total = total;
            true
        } else {
            false
        };

        if entry.last_meta_flush_ms == 0
            || total_updated
            || now - entry.last_meta_flush_ms >= META_FLUSH_INTERVAL_MS
        {
            entry.last_meta_flush_ms = now;
            Some(TitleMeta {
                total: entry.total,
                last_used: entry.last_used,
            })
        } else {
            None
        }
    };

    if let Some(meta) = meta_to_write {
        if let Ok(bytes) = serde_json::to_vec(&meta) {
            let _ = write_atomic(&title_dir.join("meta.json"), &bytes);
        }
    }

    if used_bytes.load(Ordering::Relaxed) > max_bytes {
        evict_lru(root, max_bytes, key, used_bytes, evictions, index);
    }
}

fn evict_lru(
    root: &Path,
    max_bytes: u64,
    active_key: &str,
    used_bytes: &AtomicU64,
    evictions: &AtomicU64,
    index: &Mutex<CacheIndex>,
) {
    let target = max_bytes * 90 / 100;
    let mut victims: Vec<(i64, bool, u64, String)> = {
        let g = index.lock().unwrap();
        g.entries
            .iter()
            .map(|(k, e)| (e.last_used, k == active_key, e.seq, k.clone()))
            .collect()
    };
    victims.sort_by_key(|(last_used, is_active, seq, _)| (*last_used, *is_active, *seq));

    for (_, is_active, _, victim_key) in victims {
        if used_bytes.load(Ordering::Relaxed) <= target {
            break;
        }
        // Never wipe the actively playing title's directory mid-stream.
        if is_active {
            continue;
        }
        let victim_dir = root.join(&victim_key);
        let removed_bytes = {
            let mut g = index.lock().unwrap();
            g.entries.remove(&victim_key).map(|e| e.bytes).unwrap_or(0)
        };
        if std::fs::remove_dir_all(&victim_dir).is_ok() || !victim_dir.exists() {
            if removed_bytes > 0 {
                used_bytes.fetch_sub(
                    removed_bytes.min(used_bytes.load(Ordering::Relaxed)),
                    Ordering::Relaxed,
                );
            }
            evictions.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Initialize the global disk spool cache. Selects `custom_dir`, `PHOSPHOR_SPOOL_DIR`,
/// `E:\PhosphorSpoolCache` (>= 25 GiB free), `D:\PhosphorSpoolCache` (>= 12 GiB free),
/// or disables cleanly without touching `C:`.
pub fn init(custom_dir: Option<&Path>) {
    let next = select_root(custom_dir).and_then(|dir| {
        match DiskCacheStore::open(dir.clone(), DEFAULT_MAX_DISK_BYTES) {
            Ok(store) => {
                println!("[disk_spool] enabled at {}", dir.display());
                Some(Arc::new(store))
            }
            Err(e) => {
                eprintln!("[disk_spool] disabled ({}): {e}", dir.display());
                None
            }
        }
    });
    let mut g = STORE.write().unwrap();
    *g = next;
}

pub fn is_enabled() -> bool {
    STORE.read().unwrap().is_some()
}

pub fn known_total(key: &str) -> Option<u64> {
    let store = STORE.read().unwrap().clone()?;
    store.known_total(key)
}

pub fn read_block(key: &str, idx: u64) -> Option<Bytes> {
    let store = STORE.read().unwrap().clone()?;
    store.read_block(key, idx)
}

pub fn write_block(key: String, idx: u64, total: Option<u64>, data: Bytes) {
    let Some(store) = STORE.read().unwrap().clone() else {
        return;
    };
    store.write_block(key, idx, total, data);
}

pub fn stats() -> serde_json::Value {
    let Some(store) = STORE.read().unwrap().clone() else {
        return serde_json::json!({
            "enabled": false,
            "dir": "",
            "usedMB": 0,
            "capMB": 0,
            "hits": 0,
            "writes": 0,
            "evictions": 0,
        });
    };
    store.stats()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "phosphor_disk_spool_test_{label}_{}_{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn key_for_url_strips_credentials_and_hostnames() {
        let u1 = "http://alice_user:s3cr3t_pass@edge-one.example.test:8080/movie/999.mkv?token=abc#pos=12";
        let u2 = "https://bob_user:other_pw@cdn-two.example.net/vod/movie/999.mkv";
        let u3 = "http://mirror.example.org:8080/movie/alice_user/s3cr3t_pass/999.mkv";
        let u4 = "http://backup.example.org:9000/movie/bob_user/other_pw/999.mkv";

        let k1 = key_for_url(u1);
        let k2 = key_for_url(u2);
        let k3 = key_for_url(u3);
        let k4 = key_for_url(u4);

        assert_eq!(k1.len(), 32);
        assert!(k1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(k1, k2);
        assert_eq!(k1, k3);
        assert_eq!(k1, k4);

        for secret in [
            "alice_user",
            "s3cr3t_pass",
            "bob_user",
            "other_pw",
            "edge-one",
            "cdn-two",
            "mirror",
            "backup",
            "token",
        ] {
            assert!(!k1.contains(secret), "key leaked substring {secret}");
        }

        let other_movie = key_for_url("http://edge-one.example.test:8080/movie/1000.mkv");
        assert_ne!(k1, other_movie);
    }

    #[test]
    fn disk_cache_store_roundtrip_and_lru_eviction() {
        let dir = TempDir::new("lru");
        // 1000-byte cap: 90% target = 900 bytes.
        let store = DiskCacheStore::open(dir.0.clone(), 1000).unwrap();

        let k_a = key_for_url("http://host1.test/movie/101.mkv");
        let k_b = key_for_url("http://host1.test/movie/102.mkv");
        let k_c = key_for_url("http://host1.test/movie/103.mkv");

        let blk_a = Bytes::from(vec![0xAAu8; 400]);
        let blk_b = Bytes::from(vec![0xBBu8; 400]);
        let blk_c = Bytes::from(vec![0xCCu8; 400]);

        store.write_block(k_a.clone(), 0, Some(12_345_678), blk_a.clone());
        store.flush();
        store.write_block(k_b.clone(), 0, Some(23_456_789), blk_b.clone());
        store.flush();

        assert_eq!(store.known_total(&k_a), Some(12_345_678));
        assert_eq!(store.known_total(&k_b), Some(23_456_789));
        // Reading A refreshes A's recency so B becomes the oldest LRU entry.
        assert_eq!(store.read_block(&k_a, 0), Some(blk_a.clone()));
        assert_eq!(store.hits.load(Ordering::Relaxed), 1);
        assert_eq!(store.writes.load(Ordering::Relaxed), 2);
        assert_eq!(store.used_bytes.load(Ordering::Relaxed), 800);

        // Writing C pushes used_bytes to 1200 > 1000 -> evicts B (400B), leaving A + C = 800 <= 900.
        store.write_block(k_c.clone(), 0, Some(34_567_890), blk_c.clone());
        store.flush();

        assert_eq!(store.evictions.load(Ordering::Relaxed), 1);
        assert_eq!(store.used_bytes.load(Ordering::Relaxed), 800);
        assert_eq!(store.read_block(&k_a, 0), Some(blk_a.clone()));
        assert_eq!(store.read_block(&k_b, 0), None);
        assert_eq!(store.read_block(&k_c, 0), Some(blk_c.clone()));
        assert_eq!(store.known_total(&k_b), None);

        // Re-opening from the same directory preserves persisted blocks & metadata.
        drop(store);
        let reopened = DiskCacheStore::open(dir.0.clone(), 1000).unwrap();
        assert_eq!(reopened.known_total(&k_a), Some(12_345_678));
        assert_eq!(reopened.known_total(&k_c), Some(34_567_890));
        assert_eq!(reopened.read_block(&k_a, 0), Some(blk_a));
        assert_eq!(reopened.read_block(&k_c, 0), Some(blk_c));
        assert_eq!(reopened.used_bytes.load(Ordering::Relaxed), 800);
    }

    #[test]
    fn global_init_and_stats_smoke() {
        let dir = TempDir::new("global");
        init(Some(&dir.0));
        assert!(is_enabled());

        let key = key_for_url("http://edge.example.test/series/42.mkv");
        write_block(key.clone(), 0, Some(1024), Bytes::from_static(b"hello-world"));
        if let Some(s) = STORE.read().unwrap().clone() {
            s.flush();
        }
        assert_eq!(known_total(&key), Some(1024));
        assert_eq!(read_block(&key, 0), Some(Bytes::from_static(b"hello-world")));

        let st = stats();
        assert_eq!(st["enabled"], true);
        assert_eq!(st["hits"], 1);
        assert_eq!(st["writes"], 1);
        assert_eq!(st["evictions"], 0);

        init(Some(Path::new("")));
        assert!(!is_enabled());
        assert_eq!(stats()["enabled"], false);
    }
}
