// TMDB client with a persistent response cache (same file format as before),
// bounded TTL/size eviction, retry/Retry-After handling, and race-free in-flight de-duplication.
use crate::store::Config;
use crate::util::now_ms;
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const API: &str = "https://api.themoviedb.org/3";
const MAX_CACHE_ENTRIES: usize = 10_000;
const MAX_CACHE_AGE_MS: i64 = 30 * TTL_D;
const FLUSH_ERR_COOLDOWN_MS: i64 = 5 * 60_000;
pub const HOT_CACHE_CAP: usize = 512;

#[derive(Debug)]
pub enum FetchRes {
    Ok(Value),
    NotFound,
    Transient,
}

/// `(fetched_at_ms, last_used_ms, payload)`
type CacheEntry = (i64, i64, Arc<Value>);

pub struct Tmdb {
    cfg: Arc<Config>,
    http: reqwest::Client,
    file: PathBuf,
    db: Option<Arc<crate::cache_db::CacheDb>>,
    cache: Mutex<HashMap<String, CacheEntry>>,
    dirty_gen: AtomicU64,
    flushed_gen: AtomicU64,
    last_flush_err_at: AtomicI64,
    pub last_error: Mutex<Option<String>>,
    inflight: tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::OnceCell<Option<Arc<Value>>>>>>,
}

fn redact_api_key(msg: &str) -> String {
    crate::re!(r"(?i)(api_key)=[^&\s\)\]]+").replace_all(msg, "$1=***").into_owned()
}

fn parse_retry_after(r: &reqwest::Response) -> Option<Duration> {
    let raw = r.headers().get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    let secs = raw.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs.clamp(1, 30)))
}

fn prune_cache(map: &mut HashMap<String, CacheEntry>, now: i64) -> bool {
    let before = map.len();
    let cutoff = now - MAX_CACHE_AGE_MS;
    map.retain(|_, (t, _, _)| *t >= cutoff);
    if map.len() > MAX_CACHE_ENTRIES {
        let mut by_lru: Vec<(i64, String)> = map
            .iter()
            .map(|(k, (_, lru, _))| (*lru, k.clone()))
            .collect();
        by_lru.sort_unstable_by_key(|x| x.0);
        let drop_n = map.len() - MAX_CACHE_ENTRIES;
        for (_, k) in by_lru.into_iter().take(drop_n) {
            map.remove(&k);
        }
    }
    map.len() != before
}

fn prune_hot_cache(map: &mut HashMap<String, CacheEntry>, cap: usize) {
    if map.len() <= cap {
        return;
    }
    let mut by_lru: Vec<(i64, String)> = map
        .iter()
        .map(|(k, (_, lru, _))| (*lru, k.clone()))
        .collect();
    by_lru.sort_unstable_by_key(|x| x.0);
    let drop_n = map.len() - cap;
    for (_, k) in by_lru.into_iter().take(drop_n) {
        map.remove(&k);
    }
}

fn load_legacy_cache(file: &Path) -> Option<HashMap<String, CacheEntry>> {
    let bytes = std::fs::read(file).ok()?;
    let Value::Object(m) = serde_json::from_slice::<Value>(&bytes).ok()? else {
        return None;
    };
    let mut map = HashMap::with_capacity(m.len());
    for (k, v) in m {
        if let (Some(t), Some(d)) = (v["t"].as_i64(), v.get("d")) {
            map.insert(k, (t, t, Arc::new(d.clone())));
        }
    }
    Some(map)
}

struct CacheEntryRef<'a> {
    t: i64,
    d: &'a Value,
}
impl Serialize for CacheEntryRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut m = serializer.serialize_map(Some(2))?;
        m.serialize_entry("t", &self.t)?;
        m.serialize_entry("d", self.d)?;
        m.end()
    }
}

struct CacheSnapRef<'a>(&'a [(String, i64, Arc<Value>)]);
impl Serialize for CacheSnapRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut m = serializer.serialize_map(Some(self.0.len()))?;
        for (k, t, d) in self.0 {
            m.serialize_entry(k, &CacheEntryRef { t: *t, d: &**d })?;
        }
        m.end()
    }
}

impl Tmdb {
    pub fn new(cfg: Arc<Config>, http: reqwest::Client, file: PathBuf) -> Self {
        let parent_dir = file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let db = crate::cache_db::CacheDb::open(parent_dir)
            .map(Arc::new)
            .map_err(|e| eprintln!("[tmdb] warning: failed to open cache.db ({e}), falling back to JSON cache"))
            .ok();

        let mut cache = HashMap::new();
        let mut initial_dirty = false;

        if let Some(ref db) = db {
            if file.exists() && db.count_ns("tmdb") == 0 {
                if let Some(mut legacy) = load_legacy_cache(&file) {
                    prune_cache(&mut legacy, now_ms());
                    let mut batch: Vec<(String, i64, Vec<u8>)> = Vec::with_capacity(legacy.len().min(1000));
                    let mut migrate_ok = true;
                    for (k, (t, _, d)) in &legacy {
                        if let Ok(bytes) = serde_json::to_vec(&**d) {
                            batch.push((k.clone(), *t, bytes));
                            if batch.len() >= 1000 {
                                if let Err(e) = db.put_batch("tmdb", &batch) {
                                    eprintln!("[tmdb] legacy cache migration batch error: {e}");
                                    migrate_ok = false;
                                    break;
                                }
                                batch.clear();
                            }
                        }
                    }
                    if migrate_ok && !batch.is_empty() {
                        if let Err(e) = db.put_batch("tmdb", &batch) {
                            eprintln!("[tmdb] legacy cache migration batch error: {e}");
                            migrate_ok = false;
                        }
                    }
                    if migrate_ok {
                        db.checkpoint_truncate();
                        let mut recent: Vec<(i64, String, CacheEntry)> = legacy
                            .into_iter()
                            .map(|(k, entry)| (entry.1, k, entry))
                            .collect();
                        recent.sort_unstable_by(|a, b| b.0.cmp(&a.0));
                        for (_, k, entry) in recent.into_iter().take(HOT_CACHE_CAP) {
                            cache.insert(k, entry);
                        }
                        let _ = std::fs::remove_file(&file);
                    } else {
                        cache = legacy;
                        prune_hot_cache(&mut cache, HOT_CACHE_CAP);
                    }
                }
            }
        } else {
            if let Some(legacy) = load_legacy_cache(&file) {
                cache = legacy;
            }
            initial_dirty = prune_cache(&mut cache, now_ms());
        }

        Tmdb {
            cfg,
            http,
            file,
            db,
            cache: Mutex::new(cache),
            dirty_gen: AtomicU64::new(if initial_dirty { 1 } else { 0 }),
            flushed_gen: AtomicU64::new(0),
            last_flush_err_at: AtomicI64::new(0),
            last_error: Mutex::new(None),
            inflight: Default::default(),
        }
    }
    pub fn key(&self) -> String { self.cfg.str("tmdbKey").trim().to_string() }
    pub fn enabled(&self) -> bool { !self.key().is_empty() }

    fn url(&self, endpoint: &str, params: &[(&str, String)]) -> (String, String, bool) {
        let key = self.key(); let bearer = key.len() > 40;
        let mut q: Vec<(String, String)> = vec![("language".into(), "en-US".into())];
        for (k, v) in params { q.push((k.to_string(), v.clone())); }
        let qs = |q: &Vec<(String, String)>| q.iter().map(|(k, v)| format!("{}={}", crate::util::enc(k), crate::util::enc(v))).collect::<Vec<_>>().join("&");
        let cache_key = format!("{endpoint}?{}", qs(&q));
        if !bearer { q.push(("api_key".into(), key)); }
        (format!("{API}{endpoint}?{}", qs(&q)), cache_key, bearer)
    }

    async fn fetch_status(&self, url: &str, bearer: bool) -> FetchRes {
        for attempt in 0..3u64 {
            let mut rq = self.http.get(url).timeout(Duration::from_secs(15));
            if bearer { rq = rq.bearer_auth(self.key()); }
            match rq.send().await {
                Ok(r) if r.status().as_u16() == 429 => {
                    let wait = parse_retry_after(&r).unwrap_or_else(|| Duration::from_millis(1500 * (1u64 << attempt)));
                    if attempt < 2 {
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    *self.last_error.lock().unwrap() = Some("TMDB HTTP 429 Too Many Requests".into());
                    return FetchRes::Transient;
                }
                Ok(r) if r.status().is_success() => match r.json::<Value>().await {
                    Ok(v) => {
                        *self.last_error.lock().unwrap() = None;
                        return FetchRes::Ok(v);
                    }
                    Err(e) => {
                        *self.last_error.lock().unwrap() = Some(redact_api_key(&e.to_string()));
                        if attempt < 2 {
                            tokio::time::sleep(Duration::from_millis(500 * (1u64 << attempt))).await;
                            continue;
                        }
                        return FetchRes::Transient;
                    }
                },
                Ok(r) if r.status().as_u16() == 404 => {
                    return FetchRes::NotFound;
                }
                Ok(r) if r.status().is_server_error() => {
                    *self.last_error.lock().unwrap() = Some(format!("TMDB HTTP {}", r.status()));
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(600 * (1u64 << attempt))).await;
                        continue;
                    }
                    return FetchRes::Transient;
                }
                Ok(r) => {
                    *self.last_error.lock().unwrap() = Some(format!("TMDB HTTP {}", r.status()));
                    return FetchRes::Transient;
                }
                Err(e) => {
                    *self.last_error.lock().unwrap() = Some(redact_api_key(&e.to_string()));
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(600 * (1u64 << attempt))).await;
                        continue;
                    }
                    return FetchRes::Transient;
                }
            }
        }
        FetchRes::Transient
    }

    async fn fetch(&self, url: &str, bearer: bool) -> Option<Value> {
        match self.fetch_status(url, bearer).await {
            FetchRes::Ok(v) => Some(v),
            FetchRes::NotFound | FetchRes::Transient => None,
        }
    }

    /// Cached GET; serves stale data if TMDB is unreachable.
    pub async fn get<E: AsRef<str>, P: AsRef<[(&'static str, String)]>>(&self, endpoint: E, params: P, ttl_ms: i64) -> Option<Arc<Value>> {
        if !self.enabled() { return None; }
        let (url, ck, bearer) = self.url(endpoint.as_ref(), params.as_ref());
        let now = now_ms();
        let mut hit = {
            let mut g = self.cache.lock().unwrap();
            if let Some((t, lru, d)) = g.get_mut(&ck) {
                *lru = now;
                Some((*t, d.clone()))
            } else {
                None
            }
        };
        if let Some((t, d)) = &hit { if now - t < ttl_ms { return Some(d.clone()); } }
        if hit.as_ref().map_or(true, |(t, _)| now - *t >= ttl_ms) {
            if let Some(ref db) = self.db {
                if let Some((t, bytes)) = db.get("tmdb", &ck, now) {
                    if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                        let arc_val = Arc::new(val);
                        {
                            let mut g = self.cache.lock().unwrap();
                            g.insert(ck.clone(), (t, now, arc_val.clone()));
                            if g.len() > HOT_CACHE_CAP {
                                prune_hot_cache(&mut g, HOT_CACHE_CAP);
                            }
                        }
                        if now - t < ttl_ms {
                            return Some(arc_val);
                        }
                        hit = Some((t, arc_val));
                    }
                }
            }
        }
        let cell = {
            let mut m = self.inflight.lock().await;
            m.entry(ck.clone()).or_insert_with(|| Arc::new(tokio::sync::OnceCell::new())).clone()
        };
        let res = cell.get_or_init(|| async {
            match self.fetch(&url, bearer).await {
                Some(v) => {
                    let ts = now_ms();
                    if let Some(ref db) = self.db {
                        if let Ok(bytes) = serde_json::to_vec(&v) {
                            if let Err(e) = db.put("tmdb", &ck, ts, &bytes) {
                                eprintln!("[tmdb] cache.db put error: {e}");
                            }
                        }
                    }
                    let v = Arc::new(v);
                    {
                        let mut g = self.cache.lock().unwrap();
                        g.insert(ck.clone(), (ts, ts, v.clone()));
                        if self.db.is_some() {
                            if g.len() > HOT_CACHE_CAP {
                                prune_hot_cache(&mut g, HOT_CACHE_CAP);
                            }
                        } else if g.len() > MAX_CACHE_ENTRIES + 256 {
                            prune_cache(&mut g, ts);
                        }
                    }
                    self.dirty_gen.fetch_add(1, Ordering::SeqCst);
                    Some(v)
                }
                None => None,
            }
        }).await.clone();
        // Race-free cleanup: only remove `ck` if it still points to our exact `OnceCell`.
        {
            let mut m = self.inflight.lock().await;
            if m.get(&ck).map_or(false, |cur| Arc::ptr_eq(cur, &cell)) {
                m.remove(&ck);
            }
        }
        res.or(hit.map(|h| h.1))
    }
    /// Several pages of a list endpoint, concatenated `results`.
    pub async fn pages<E: AsRef<str>, P: AsRef<[(&'static str, String)]>>(&self, endpoint: E, n: usize, params: P, ttl_ms: i64) -> Vec<Value> {
        let endpoint = endpoint.as_ref().to_string(); let params = params.as_ref().to_vec();
        let futs = (1..=n).map(|p| { let mut ps: Vec<(&'static str, String)> = params.clone(); ps.push(("page", p.to_string())); let ep = endpoint.clone(); async move { self.get(ep, ps, ttl_ms).await } });
        let res = futures_util::future::join_all(futs).await;
        res.into_iter().flatten().flat_map(|v| v["results"].as_array().cloned().unwrap_or_default()).collect()
    }
    /// Uncached with explicit 404 vs transient-error distinction (used by bulk metadata indexer).
    pub async fn raw_status<E: AsRef<str>, P: AsRef<[(&'static str, String)]>>(&self, endpoint: E, params: P) -> FetchRes {
        if !self.enabled() { return FetchRes::Transient; }
        let (url, _, bearer) = self.url(endpoint.as_ref(), params.as_ref());
        self.fetch_status(&url, bearer).await
    }
    /// Uncached (bulk indexing keeps its own store).
    pub async fn raw<E: AsRef<str>, P: AsRef<[(&'static str, String)]>>(&self, endpoint: E, params: P) -> Option<Value> {
        match self.raw_status(endpoint, params).await {
            FetchRes::Ok(v) => Some(v),
            FetchRes::NotFound | FetchRes::Transient => None,
        }
    }
    /// Validate a candidate TMDB API key (v3 key or v4 bearer token) without mutating `config.json`.
    pub async fn test_key(&self, key: &str) -> bool {
        let k = key.trim();
        if k.is_empty() {
            return false;
        }
        let bearer = k.len() > 40;
        let url = if bearer {
            format!("{API}/configuration?language=en-US")
        } else {
            format!("{API}/configuration?language=en-US&api_key={}", crate::util::enc(k))
        };
        let mut rq = self.http.get(&url).timeout(Duration::from_secs(12));
        if bearer {
            rq = rq.bearer_auth(k);
        }
        match rq.send().await {
            Ok(r) if r.status().is_success() => r.json::<Value>().await.is_ok(),
            _ => false,
        }
    }

    pub fn flush(&self) {
        self.flush_if_ready(false);
    }

    pub fn flush_force(&self) {
        self.flush_if_ready(true);
    }

    pub fn checkpoint_db(&self) {
        if let Some(ref db) = self.db {
            db.checkpoint_truncate();
        }
    }

    pub fn flush_if_ready(&self, force: bool) {
        let gen = self.dirty_gen.load(Ordering::SeqCst);
        if let Some(ref db) = self.db {
            if !force && gen == self.flushed_gen.load(Ordering::SeqCst) {
                return;
            }
            let cutoff = now_ms() - MAX_CACHE_AGE_MS;
            db.prune_ns("tmdb", MAX_CACHE_ENTRIES, cutoff);
            if force {
                db.checkpoint_truncate();
            }
            {
                let mut g = self.cache.lock().unwrap();
                g.retain(|_, (t, _, _)| *t >= cutoff);
                prune_hot_cache(&mut g, HOT_CACHE_CAP);
            }
            self.flushed_gen.fetch_max(gen, Ordering::SeqCst);
            return;
        }
        if gen == self.flushed_gen.load(Ordering::SeqCst) {
            return;
        }
        if !force {
            let err_at = self.last_flush_err_at.load(Ordering::Relaxed);
            if err_at > 0 && now_ms() - err_at < FLUSH_ERR_COOLDOWN_MS {
                return;
            }
        }
        // Snapshot only Arc handles under lock (zero Value deep clones!) and enforce TTL + LRU 10,000-entry cap.
        let snap: Vec<(String, i64, Arc<Value>)> = {
            let mut g = self.cache.lock().unwrap();
            prune_cache(&mut g, now_ms());
            g.iter().map(|(k, (t, _, d))| (k.clone(), *t, d.clone())).collect()
        };
        let bytes = match serde_json::to_vec(&CacheSnapRef(&snap)) {
            Ok(b) => b,
            Err(e) => {
                self.last_flush_err_at.store(now_ms(), Ordering::Relaxed);
                eprintln!("[tmdb] ERROR: failed to serialize cache: {e}");
                return;
            }
        };
        match crate::store::atomic_write(&self.file, &bytes) {
            Ok(()) => {
                self.last_flush_err_at.store(0, Ordering::Relaxed);
                self.flushed_gen.fetch_max(gen, Ordering::SeqCst);
            }
            Err(e) => {
                self.last_flush_err_at.store(now_ms(), Ordering::Relaxed);
                eprintln!("[tmdb] ERROR: failed to save {} (backing off 5m): {e}", self.file.display());
            }
        }
    }
}

pub const NO: [(&str, String); 0] = [];
pub const TTL_H: i64 = 3600 * 1000;
pub const TTL_D: i64 = 24 * TTL_H;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_cache_enforces_ttl_and_max_entries() {
        let now = now_ms();
        let mut m: HashMap<String, CacheEntry> = HashMap::new();
        // Expired entry
        m.insert("old".into(), (now - MAX_CACHE_AGE_MS - 10_000, now, Arc::new(Value::Null)));
        // 10,005 fresh entries with increasing LRU timestamps, except k0 is recently accessed (hot!)
        for idx in 0..(MAX_CACHE_ENTRIES + 5) {
            let t = now - (MAX_CACHE_ENTRIES as i64) + idx as i64;
            let lru = if idx == 0 { now + 100 } else { t };
            m.insert(format!("k{idx}"), (t, lru, Arc::new(Value::Null)));
        }
        assert!(prune_cache(&mut m, now));
        assert!(!m.contains_key("old"));
        assert_eq!(m.len(), MAX_CACHE_ENTRIES);
        assert!(m.contains_key("k0"), "hot recently-used entry should be retained by LRU");
        assert!(!m.contains_key("k1"), "coldest entry should be evicted");
        assert!(m.contains_key(&format!("k{}", MAX_CACHE_ENTRIES + 4)));
    }

    #[tokio::test]
    async fn tmdb_migrates_legacy_json_to_sqlite_and_reads_cold_entries_from_db() {
        let dir = std::env::temp_dir().join(format!(
            "tv_tmdb_sqlite_test_{}_{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cfg = Arc::new(Config::load(dir.join("config.json")));
        cfg.set("tmdbKey", serde_json::json!("unit-test-key"));
        let cache_file = dir.join("tmdb-cache.json");
        let now = now_ms();

        let mut legacy = serde_json::Map::new();
        legacy.insert(
            format!("expired?language={}", crate::util::enc("en-US")),
            serde_json::json!({ "t": now - MAX_CACHE_AGE_MS - 5_000, "d": { "stale": true } }),
        );
        legacy.insert(
            format!("/movie/1?language={}", crate::util::enc("en-US")),
            serde_json::json!({ "t": now - 10_000, "d": { "id": 1, "title": "Cold Hit" } }),
        );
        for idx in 0..(HOT_CACHE_CAP + 10) {
            legacy.insert(
                format!("/movie/{}?language={}", idx + 100, crate::util::enc("en-US")),
                serde_json::json!({ "t": now - 1_000 + idx as i64, "d": { "id": idx + 100 } }),
            );
        }
        std::fs::write(&cache_file, serde_json::to_vec(&Value::Object(legacy)).unwrap()).unwrap();

        let tmdb = Tmdb::new(cfg, reqwest::Client::new(), cache_file.clone());
        assert!(!cache_file.exists(), "legacy tmdb-cache.json should be removed after migration");
        assert!(dir.join("cache.db").exists());
        assert_eq!(tmdb.db.as_ref().unwrap().count_ns("tmdb"), HOT_CACHE_CAP + 11);
        assert_eq!(tmdb.cache.lock().unwrap().len(), HOT_CACHE_CAP);

        // Cold entry was evicted from hot RAM cap, so `get` must fetch it from cache.db cleanly
        let hit = tmdb.get("/movie/1", NO, TTL_D).await.expect("cold SQLite hit");
        assert_eq!(hit["title"], "Cold Hit");
        assert!(tmdb.cache.lock().unwrap().len() <= HOT_CACHE_CAP);

        tmdb.flush_force();
        assert!(!cache_file.exists(), "flush_force must not rewrite legacy JSON file when SQLite is active");

        drop(tmdb);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
