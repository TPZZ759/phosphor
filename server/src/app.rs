// Shared application state + the stale-while-revalidate memo that makes pages instant.
use crate::catalog::{Catalog, Item};
use crate::meta::Meta;
use crate::store::{Config, State};
use crate::tmdb::Tmdb;
use crate::util::{now_ms, tmdb_img};
use crate::xc::{Account, Xc};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

pub type TrigramIndex = Vec<(bool, usize, HashSet<[u8; 3]>)>;
type XinfoInflight = tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::OnceCell<Option<Arc<Value>>>>>>;

const XINFO_MAX_ENTRIES: usize = 3000;
const XINFO_EVICT_TARGET: usize = 2400;

pub fn prune_xinfo(map: &mut HashMap<String, (i64, Arc<Value>)>, cap: usize, target: usize) {
    if map.len() <= cap {
        return;
    }
    let keep = target.min(cap);
    let drop_n = map.len().saturating_sub(keep);
    if drop_n == 0 {
        return;
    }
    let mut by_age: Vec<(i64, String)> = map.iter().map(|(k, (t, _))| (*t, k.clone())).collect();
    by_age.sort_unstable_by_key(|x| x.0);
    for (_, k) in by_age.into_iter().take(drop_n) {
        map.remove(&k);
    }
}

#[derive(Clone, Debug)]
pub struct Prog { pub s: i64, pub e: i64, pub title: String, pub desc: String }

pub struct App {
    pub data: PathBuf,
    pub public: PathBuf,
    pub cfg: Arc<Config>,
    pub state: State,
    pub http: reqwest::Client,
    pub xc: Xc,
    pub tmdb: Tmdb,
    pub cat: RwLock<Arc<Catalog>>,
    pub meta: RwLock<HashMap<String, Meta>>,
    pub meta_running: AtomicBool,
    pub meta_progress: Mutex<(usize, usize)>,
    pub memo: Memo,
    pub prewarm_running: AtomicBool,
    pub prewarm_pending: AtomicBool,
    pub epg: RwLock<Arc<HashMap<String, Vec<Prog>>>>,
    pub syncing: AtomicBool,
    pub sync_error: Mutex<Option<String>>,
    pub stream: crate::stream::Streamer,
    pub fixtures: crate::fixtures::Fixtures,
    pub omdb: crate::extras::Omdb,
    pub kw_cache: Mutex<HashMap<String, Option<i64>>>,
    pub acct: Mutex<Option<(i64, Account)>>,
    pub events_raw: Mutex<Option<(i64, Arc<Vec<crate::sports::Event>>)>>,
    pub net_idx: Mutex<HashMap<String, Vec<i64>>>,
    pub xinfo: Mutex<HashMap<String, (i64, Arc<Value>)>>,
    pub xinfo_neg: Mutex<HashMap<String, i64>>,
    pub xinfo_dirty: AtomicBool,
    pub xinfo_inflight: XinfoInflight,
    pub tri: RwLock<Option<Arc<TrigramIndex>>>,
    pub skips: crate::intro::Skips,
    pub skipdb: crate::skipdb::SkipDb,
    pub remote: crate::remote::Remote,
    pub jobs: crate::sync::Jobs,
    pub cast: crate::cast::Cast,
    pub display: crate::display::DisplayCtl,
    pub mpv: crate::mpv::Mpv,
    pub dubs: crate::anime::DubCache,
    pub scene: crate::scene::SceneEngine,
    pub lens: crate::lens::LensCache,
    /// stream request generation (newest wins)
    pub stream_gen: std::sync::atomic::AtomicU64,
    /// Unified native desktop shell active playback deadline (epoch ms).
    pub shell_playing_until: std::sync::atomic::AtomicI64,
}

impl App {
    pub fn catalog(&self) -> Arc<Catalog> { self.cat.read().unwrap().clone() }
    pub fn ready(&self) -> bool { self.catalog().loaded_at > 0 }
    pub fn is_shell_playing(&self) -> bool {
        self.shell_playing_until.load(Ordering::Relaxed) > now_ms()
    }
    pub fn set_shell_playing(&self, playing: bool) {
        let deadline = if playing { now_ms() + 45_000 } else { 0 };
        self.shell_playing_until.store(deadline, Ordering::Relaxed);
    }
    pub fn port(&self) -> u16 {
        crate::util::env_any(&["PHOSPHOR_PORT", "TV_PORT"])
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or_else(|| self.cfg.get("port").as_u64().unwrap_or(7878) as u16)
    }
    pub fn clear_sports_cache(&self) {
        crate::sports::clear_events_cache(self);
        self.net_idx.lock().unwrap().clear();
    }
    pub fn meta_get(&self, mt: &str, id: &str) -> Option<Meta> { self.meta.read().unwrap().get(&format!("{mt}:{id}")).cloned() }
    pub fn meta_of(&self, it: &Item) -> Option<Meta> { it.tmdb.as_ref().and_then(|t| self.meta_get(if it.k == "s" { "tv" } else { "movie" }, t)).filter(|m| !m.missing) }
    pub fn save_meta_blocking(&self) {
        let snap: HashMap<String, Meta> = {
            let guard = self.meta.read().unwrap();
            guard.clone()
        };
        let body = serde_json::to_vec(&snap).unwrap();
        let f = self.data.join("meta.json");
        if let Err(e) = crate::store::atomic_write(&f, &body) {
            eprintln!("[meta] failed to save {}: {e}", f.display());
        }
    }
    pub fn save_meta(&self) {
        self.save_meta_blocking();
    }

    /// Card JSON for a catalogue item, optionally enriched with a TMDB result object.
    pub fn card(&self, it: &Item, tm: Option<&Value>) -> Value {
        let cam_only = it.cam && it.variants.iter().all(|v| v.cam);
        let has_uhd = (!it.cam && it.uhd) || it.variants.iter().any(|v| !v.cam && v.uhd);
        let has_dv = (!it.cam && it.dv) || it.variants.iter().any(|v| !v.cam && v.dv);
        let has_bluray = (!it.cam && it.bluray) || it.variants.iter().any(|v| !v.cam && v.bluray);
        let mut c = json!({ "k": it.k, "id": it.id, "tmdb": it.tmdb, "title": it.title, "year": it.year,
            "poster": it.poster.replace("/t/p/w600_and_h900_bestv2/", "/t/p/w342/"), "backdrop": it.backdrop, "rating": it.rating,
            "uhd": has_uhd });
        if has_dv { c["dv"] = json!(true); }
        if has_bluray { c["bluray"] = json!(true); }
        if cam_only { c["cam"] = json!(true); }
        if let Some(tm) = tm {
            if let Some(b) = tm["backdrop_path"].as_str() { if !b.is_empty() { c["backdrop"] = json!(tmdb_img(b, "w1280")); } }
            if let Some(p) = tm["poster_path"].as_str() { if !p.is_empty() { c["poster"] = json!(tmdb_img(p, "w342")); } }
            c["overview"] = json!(tm["overview"].as_str().unwrap_or(""));
            if let Some(v) = tm["vote_average"].as_f64() { if v > 0.0 { c["rating"] = json!((v * 10.0).round() / 10.0); } }
            if let Some(t) = tm["title"].as_str().or(tm["name"].as_str()) { if !t.is_empty() { c["title"] = json!(t); } }
            let d = tm["release_date"].as_str().filter(|x| !x.is_empty()).or(tm["first_air_date"].as_str()).unwrap_or("");
            if let Some(y) = d.get(0..4).and_then(|y| y.parse::<i32>().ok()) { c["year"] = json!(y); }
        }
        c
    }
    /// Card enriched from a pre-acquired catalog & local metadata reference (zero Meta clone).
    pub fn card_meta_with(&self, cat: &Catalog, m: Option<&Meta>, it: &Item) -> Value {
        let cam_only = it.cam && it.variants.iter().all(|v| v.cam);
        let has_uhd = (!it.cam && it.uhd) || it.variants.iter().any(|v| !v.cam && v.uhd);
        let has_dv = (!it.cam && it.dv) || it.variants.iter().any(|v| !v.cam && v.dv);
        let has_bluray = (!it.cam && it.bluray) || it.variants.iter().any(|v| !v.cam && v.bluray);
        let poster_fast = it.poster.replace("/t/p/w600_and_h900_bestv2/", "/t/p/w342/");
        let mut c = json!({
            "k": it.k,
            "id": it.id,
            "tmdb": it.tmdb,
            "title": it.title,
            "year": it.year,
            "poster": poster_fast,
            "backdrop": it.backdrop,
            "rating": it.rating,
            "uhd": has_uhd,
        });
        if has_dv { c["dv"] = json!(true); }
        if has_bluray { c["bluray"] = json!(true); }
        if cam_only { c["cam"] = json!(true); }
        let mut has_ov = false;
        let fallback_genres = || -> Vec<String> {
            it.genre.split([',', '/', '|'])
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .take(6)
                .collect()
        };
        if let Some(m) = m {
            if !m.bd.is_empty() { c["backdrop"] = json!(tmdb_img(&m.bd, "w1280")); }
            if !m.pp.is_empty() { c["poster"] = json!(tmdb_img(&m.pp, "w342")); }
            if !m.ov.is_empty() {
                c["overview"] = json!(m.ov);
                has_ov = true;
            } else {
                c["overview"] = json!("");
            }
            if m.va > 0.0 { c["rating"] = json!((m.va * 10.0).round() / 10.0); }
            if let Some(y) = m.d.get(0..4).and_then(|y| y.parse::<i32>().ok()) { c["year"] = json!(y); }
            let g: Vec<&str> = m.g.iter().filter_map(|g| crate::meta::genre_name(it.k == "s", *g)).take(6).collect();
            if !g.is_empty() {
                c["genres"] = json!(g);
            } else if !it.genre.is_empty() {
                c["genres"] = json!(fallback_genres());
            } else {
                c["genres"] = json!([]);
            }
            if m.rt > 0 { c["runtime"] = json!(m.rt); }
            if m.vc > 0 { c["votes"] = json!(m.vc); }
            if let Some(co) = m.oc.first().filter(|x| !x.is_empty()) { c["country"] = json!(co); }
            if !m.l.is_empty() { c["lang"] = json!(m.l); }
            if it.k == "s" {
                if m.ns > 0 { c["seasons"] = json!(m.ns); }
                if !m.st.is_empty() { c["status"] = json!(m.st); }
            }
            if !m.im.is_empty() {
                c["imdb"] = json!(m.im);
                if let Some(sc) = self.omdb.get(&m.im) { c["scores"] = sc; }
            }
            if m.g.contains(&99) { c["isDoc"] = json!(true); }
        } else if !it.genre.is_empty() {
            c["genres"] = json!(fallback_genres());
        }
        if !has_ov && !it.plot.is_empty() {
            c["overview"] = json!(it.plot);
        }
        let plats = cat.item_platforms(it);
        if !plats.is_empty() { c["platforms"] = json!(plats); }
        let versions = 1 + it.variants.len();
        if versions > 1 { c["versions"] = json!(versions); }
        c
    }
    /// Card enriched from the local metadata index (zero network calls).
    pub fn card_meta(&self, it: &Item) -> Value {
        let cat = self.catalog();
        let meta_guard = self.meta.read().unwrap();
        let m = it.tmdb.as_ref().and_then(|t| {
            let mt = if it.k == "s" { "tv" } else { "movie" };
            meta_guard.get(&format!("{mt}:{t}")).filter(|m| !m.missing)
        });
        self.card_meta_with(&cat, m, it)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct XinfoDiskEntry {
    t: i64,
    v: Value,
}

impl App {
    pub fn load_xinfo(&self) {
        let p = self.data.join("xc-info-cache.json");
        let Ok(raw) = std::fs::read(&p) else { return };
        let Ok(entries) = serde_json::from_slice::<HashMap<String, XinfoDiskEntry>>(&raw) else { return };
        let mut m = self.xinfo.lock().unwrap();
        for (k, e) in entries {
            m.insert(k, (e.t, Arc::new(e.v)));
        }
        prune_xinfo(&mut m, XINFO_MAX_ENTRIES, XINFO_EVICT_TARGET);
    }

    pub fn flush_xinfo(&self) {
        if !self.xinfo_dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        let snap: HashMap<String, XinfoDiskEntry> = {
            let m = self.xinfo.lock().unwrap();
            m.iter()
                .map(|(k, (t, v))| (k.clone(), XinfoDiskEntry { t: *t, v: (**v).clone() }))
                .collect()
        };
        let p = self.data.join("xc-info-cache.json");
        if let Ok(bytes) = serde_json::to_vec(&snap) {
            if let Err(e) = crate::store::atomic_write(&p, &bytes) {
                self.xinfo_dirty.store(true, Ordering::SeqCst);
                eprintln!("[xinfo] failed to save {}: {e}", p.display());
            }
        }
    }

    /// Provider title info (get_vod_info / get_series_info), disk-persisted and stale-while-revalidate
    /// with single-flight in-flight deduplication and oldest eviction.
    pub async fn xc_info(self: &Arc<Self>, action: &str, param: &str, id: i64, ttl_ms: i64) -> Value {
        let key = format!("{action}:{id}");
        let hit = self.xinfo.lock().unwrap().get(&key).cloned();
        if let Some((t, v)) = &hit {
            if now_ms() - t < ttl_ms {
                return (**v).clone();
            }
            // Stale hit: return immediately and revalidate once in the background!
            let app = self.clone();
            let action_s = action.to_string();
            let param_s = param.to_string();
            let key_bg = key.clone();
            tokio::spawn(async move {
                let cell = {
                    let mut m = app.xinfo_inflight.lock().await;
                    m.entry(key_bg.clone())
                        .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
                        .clone()
                };
                let _ = cell
                    .get_or_init(|| async {
                        if let Some((t2, v2)) = app.xinfo.lock().unwrap().get(&key_bg).cloned() {
                            if now_ms() - t2 < ttl_ms {
                                return Some(v2);
                            }
                        }
                        match app.xc.api(&action_s, format!("&{param_s}={id}"), 30000).await {
                            Ok(fresh) => {
                                let fresh = Arc::new(fresh);
                                {
                                    let mut m = app.xinfo.lock().unwrap();
                                    m.insert(key_bg.clone(), (now_ms(), fresh.clone()));
                                    prune_xinfo(&mut m, XINFO_MAX_ENTRIES, XINFO_EVICT_TARGET);
                                }
                                app.xinfo_neg.lock().unwrap().remove(&key_bg);
                                app.xinfo_dirty.store(true, Ordering::SeqCst);
                                Some(fresh)
                            }
                            Err(_) => {
                                app.xinfo_neg.lock().unwrap().insert(key_bg.clone(), now_ms());
                                None
                            }
                        }
                    })
                    .await;
                let mut m = app.xinfo_inflight.lock().await;
                if m.get(&key_bg).is_some_and(|cur| Arc::ptr_eq(cur, &cell)) {
                    m.remove(&key_bg);
                }
            });
            return (**v).clone();
        }
        if let Some(&failed_at) = self.xinfo_neg.lock().unwrap().get(&key) {
            if now_ms() - failed_at < 30_000 {
                return Value::Null;
            }
        }
        let cell = {
            let mut m = self.xinfo_inflight.lock().await;
            m.entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
                .clone()
        };
        let res = cell
            .get_or_init(|| async {
                if let Some((t, v)) = self.xinfo.lock().unwrap().get(&key).cloned() {
                    if now_ms() - t < ttl_ms {
                        return Some(v);
                    }
                }
                match self.xc.api(action, format!("&{param}={id}"), 30000).await {
                    Ok(v) => {
                        let v = Arc::new(v);
                        {
                            let mut m = self.xinfo.lock().unwrap();
                            m.insert(key.clone(), (now_ms(), v.clone()));
                            prune_xinfo(&mut m, XINFO_MAX_ENTRIES, XINFO_EVICT_TARGET);
                        }
                        self.xinfo_neg.lock().unwrap().remove(&key);
                        self.xinfo_dirty.store(true, Ordering::SeqCst);
                        Some(v)
                    }
                    Err(_) => {
                        self.xinfo_neg.lock().unwrap().insert(key.clone(), now_ms());
                        None
                    }
                }
            })
            .await
            .clone();
        // Race-free cleanup: only remove `key` if it still points to our exact `OnceCell`.
        {
            let mut m = self.xinfo_inflight.lock().await;
            if m.get(&key).is_some_and(|cur| Arc::ptr_eq(cur, &cell)) {
                m.remove(&key);
            }
        }
        res.map(|v| (*v).clone())
            .or_else(|| hit.map(|h| (*h.1).clone()))
            .unwrap_or(Value::Null)
    }
    pub async fn account(&self, fresh: bool) -> Result<Account, String> {
        if !fresh { if let Some((t, a)) = self.acct.lock().unwrap().clone() { if now_ms() - t < 60_000 { return Ok(a); } } }
        let a = self.xc.account().await?;
        if !a.tz.is_empty() && self.cfg.str("serverTimezone") != a.tz { self.cfg.set("serverTimezone", serde_json::json!(a.tz)); }
        *self.acct.lock().unwrap() = Some((now_ms(), a.clone()));
        Ok(a)
    }
}

pub fn fnv1a_etag(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("\"{h:016x}-{}\"", bytes.len())
}

pub fn gzip_fast(bytes: &[u8]) -> bytes::Bytes {
    if bytes.len() < 1024 {
        return bytes::Bytes::new();
    }
    let mut enc = flate2::write::GzEncoder::new(
        Vec::with_capacity(bytes.len() / 3),
        flate2::Compression::fast(),
    );
    if enc.write_all(bytes).is_ok() {
        if let Ok(out) = enc.finish() {
            if out.len() + 64 < bytes.len() {
                return out.into();
            }
        }
    }
    bytes::Bytes::new()
}

#[derive(Clone)]
pub struct MemoEntry {
    pub val: Arc<Value>,
    pub bytes: bytes::Bytes,
    pub gzip: bytes::Bytes,
    pub etag: String,
}

impl MemoEntry {
    pub fn from_arc(val: Arc<Value>) -> Arc<Self> {
        let bytes: bytes::Bytes = serde_json::to_vec(&*val).unwrap_or_default().into();
        let etag = fnv1a_etag(&bytes);
        let gzip = gzip_fast(&bytes);
        Arc::new(Self {
            val,
            bytes,
            gzip,
            etag,
        })
    }

    pub fn new(v: Value) -> Arc<Self> {
        Self::from_arc(Arc::new(v))
    }
}

#[derive(Default)]
struct MemoState {
    map: HashMap<String, (i64, Arc<MemoEntry>)>,
    refreshing: HashSet<String>,
    gen: u64,
    prefix_gens: HashMap<String, u64>,
}

impl MemoState {
    fn version(&self, key: &str) -> u64 {
        let mut v = self.gen;
        for (p, &g) in &self.prefix_gens {
            if key.starts_with(p.as_str()) {
                v = v.wrapping_add(g);
            }
        }
        v
    }
}

/// Stale-while-revalidate cache: fresh -> return; stale -> return now + refresh in background; missing -> compute.
/// Protected by generation counters so `clear()` / `remove_prefix()` cannot be overwritten by stale in-flight refreshes.
#[derive(Default)]
pub struct Memo {
    state: Mutex<MemoState>,
    lock: tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}
impl Memo {
    pub fn clear(&self) {
        let mut st = self.state.lock().unwrap();
        st.gen = st.gen.wrapping_add(1);
        st.map.clear();
    }
    pub fn expire(&self) {
        let mut st = self.state.lock().unwrap();
        for v in st.map.values_mut() {
            v.0 = 0;
        }
    }
    /// Marks all entries matching prefix `p` as stale without deleting them,
    /// so the next request serves cached data immediately while revalidating in background.
    pub fn expire_prefix(&self, p: &str) {
        let mut st = self.state.lock().unwrap();
        for (k, v) in st.map.iter_mut() {
            if k.starts_with(p) {
                v.0 = 0;
            }
        }
        let entry = st.prefix_gens.entry(p.to_string()).or_default();
        *entry = entry.wrapping_add(1);
    }
    pub fn remove_prefix(&self, p: &str) {
        let mut st = self.state.lock().unwrap();
        st.map.retain(|k, _| !k.starts_with(p));
        let entry = st.prefix_gens.entry(p.to_string()).or_default();
        *entry = entry.wrapping_add(1);
    }
    pub fn get_fresh(&self, key: &str, ttl_ms: i64) -> Option<Arc<Value>> {
        let st = self.state.lock().unwrap();
        st.map.get(key).and_then(|(t, e)| (now_ms() - t < ttl_ms).then(|| e.val.clone()))
    }
    /// Export the current values for the named memo keys so front pages can be persisted across restarts.
    pub fn export_snapshot(&self, keys: &[&str]) -> HashMap<String, Value> {
        let st = self.state.lock().unwrap();
        let mut out = HashMap::new();
        for &k in keys {
            if let Some((_, entry)) = st.map.get(k) {
                out.insert(k.to_string(), (*entry.val).clone());
            }
        }
        out
    }
    /// Load persisted values with timestamp 0 (stale) so first requests answer instantaneously
    /// and trigger a single background refresh.
    pub fn import_stale_snapshot(&self, entries: HashMap<String, Value>) {
        if entries.is_empty() {
            return;
        }
        let mut st = self.state.lock().unwrap();
        for (k, v) in entries {
            st.map.entry(k).or_insert_with(|| (0, MemoEntry::new(v)));
        }
    }
    #[cfg(test)]
    fn insert_if_version(&self, key: &str, ver0: u64, v: Arc<Value>) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.version(key) == ver0 {
            st.map.insert(key.to_string(), (now_ms(), MemoEntry::from_arc(v)));
            true
        } else {
            false
        }
    }
    #[cfg(test)]
    fn version_of(&self, key: &str) -> u64 {
        self.state.lock().unwrap().version(key)
    }
}

impl App {
    pub async fn memo_entry<F, Fut>(self: &Arc<Self>, key: &str, ttl_ms: i64, f: F) -> Arc<MemoEntry>
    where F: Fn(Arc<App>) -> Fut + Send + Sync + 'static, Fut: Future<Output = Value> + Send + 'static {
        let (hit, start_bg, ver0) = {
            let mut st = self.memo.state.lock().unwrap();
            let hit = st.map.get(key).cloned();
            if let Some((t, entry)) = hit {
                if now_ms() - t < ttl_ms {
                    return entry;
                }
                let ver = st.version(key);
                let bg = st.refreshing.insert(key.to_string());
                (Some(entry), bg, ver)
            } else {
                (None, false, 0)
            }
        };
        if let Some(entry) = hit {
            // stale: serve now, refresh once in the background (guarded by generation counter)
            if start_bg {
                let (app, key) = (self.clone(), key.to_string());
                tokio::spawn(async move {
                    let fresh = f(app.clone()).await;
                    let built = MemoEntry::new(fresh);
                    let mut st = app.memo.state.lock().unwrap();
                    if st.version(&key) == ver0 {
                        st.map.insert(key.clone(), (now_ms(), built));
                    }
                    st.refreshing.remove(&key);
                });
            }
            return entry;
        }
        // missing: compute (one at a time per key)
        let l = { let mut m = self.memo.lock.lock().await; m.entry(key.to_string()).or_default().clone() };
        let _g = l.lock().await;
        let ver0 = {
            let st = self.memo.state.lock().unwrap();
            if let Some((_, entry)) = st.map.get(key) {
                return entry.clone();
            }
            st.version(key)
        };
        let built = MemoEntry::new(f(self.clone()).await);
        {
            let mut st = self.memo.state.lock().unwrap();
            if st.version(key) == ver0 {
                st.map.insert(key.to_string(), (now_ms(), built.clone()));
            }
        }
        built
    }
    pub async fn memo<F, Fut>(self: &Arc<Self>, key: &str, ttl_ms: i64, f: F) -> Arc<Value>
    where F: Fn(Arc<App>) -> Fut + Send + Sync + 'static, Fut: Future<Output = Value> + Send + 'static {
        self.memo_entry(key, ttl_ms, f).await.val.clone()
    }
    pub async fn memo_bytes<F, Fut>(self: &Arc<Self>, key: &str, ttl_ms: i64, f: F) -> bytes::Bytes
    where F: Fn(Arc<App>) -> Fut + Send + Sync + 'static, Fut: Future<Output = Value> + Send + 'static {
        self.memo_entry(key, ttl_ms, f).await.bytes.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memo_clear_and_remove_prefix_reject_stale_inflight_writes() {
        let memo = Memo::default();
        let ver_movies = memo.version_of("movies");
        let ver_sports = memo.version_of("sports");

        // Removing "sports" prefix invalidates in-flight sports write but NOT movies
        memo.remove_prefix("sports");
        assert!(!memo.insert_if_version("sports", ver_sports, Arc::new(json!("stale-sports"))));
        assert!(memo.insert_if_version("movies", ver_movies, Arc::new(json!("fresh-movies"))));
        assert!(memo.get_fresh("sports", 60_000).is_none());
        assert_eq!(memo.get_fresh("movies", 60_000).as_deref(), Some(&json!("fresh-movies")));

        // Full clear() invalidates any prior in-flight write
        let ver_before_clear = memo.version_of("hero");
        memo.clear();
        assert!(!memo.insert_if_version("hero", ver_before_clear, Arc::new(json!("stale-hero"))));
        assert!(memo.get_fresh("hero", 60_000).is_none());

        // New version after clear succeeds
        let ver_after_clear = memo.version_of("hero");
        assert!(memo.insert_if_version("hero", ver_after_clear, Arc::new(json!("new-hero"))));
        assert_eq!(memo.get_fresh("hero", 60_000).as_deref(), Some(&json!("new-hero")));
    }

    #[test]
    fn prune_xinfo_evicts_only_oldest_entries_preserving_recent() {
        let mut map: HashMap<String, (i64, Arc<Value>)> = HashMap::new();
        for i in 1..=10i64 {
            map.insert(format!("k:{i}"), (i * 100, Arc::new(json!(i))));
        }
        prune_xinfo(&mut map, 8, 6);
        assert_eq!(map.len(), 6);
        for old in 1..=4 {
            assert!(!map.contains_key(&format!("k:{old}")), "old k:{old} should be evicted");
        }
        for recent in 5..=10 {
            assert!(map.contains_key(&format!("k:{recent}")), "recent k:{recent} should stay");
        }
    }

    #[test]
    fn memo_expire_prefix_keeps_stale_entry_and_marks_expired() {
        let memo = Memo::default();
        let ver_home = memo.version_of("home-shared");
        let ver_movies = memo.version_of("movies");
        assert!(memo.insert_if_version("home-shared", ver_home, Arc::new(json!({ "ok": true }))));
        assert!(memo.insert_if_version("movies", ver_movies, Arc::new(json!({ "ok": 2 }))));

        memo.expire_prefix("home");
        assert!(memo.get_fresh("home-shared", 60_000).is_none());
        assert_eq!(memo.get_fresh("movies", 60_000).as_deref(), Some(&json!({ "ok": 2 })));
        {
            let st = memo.state.lock().unwrap();
            let stale_home = st.map.get("home-shared").expect("stale entry retained for SWR");
            assert_eq!(stale_home.0, 0);
            assert!(!stale_home.1.bytes.is_empty());
        }
        assert!(!memo.insert_if_version("home-shared", ver_home, Arc::new(json!("stale-write"))));
    }

    #[test]
    fn memo_snapshot_import_serves_stale_immediately() {
        let memo = Memo::default();
        let mut snap = HashMap::new();
        snap.insert("hero".to_string(), json!([{ "id": 42, "title": "Cached Hero" }]));
        snap.insert("home-shared".to_string(), json!([{ "id": "row-1", "items": [] }]));
        memo.import_stale_snapshot(snap);

        assert!(memo.get_fresh("hero", 60_000).is_none());
        let st = memo.state.lock().unwrap();
        let hero_entry = st.map.get("hero").expect("imported hero entry exists");
        assert_eq!(hero_entry.0, 0);
        assert!(!hero_entry.1.bytes.is_empty());
        assert_eq!(*hero_entry.1.val, json!([{ "id": 42, "title": "Cached Hero" }]));
        assert!(st.map.contains_key("home-shared"));
    }

    #[test]
    fn memo_entry_precomputes_etag_and_gzip() {
        let small = MemoEntry::new(json!({ "ok": true }));
        assert!(small.etag.starts_with('"') && small.etag.ends_with('"'));
        assert!(small.gzip.is_empty(), "tiny payloads stay uncompressed");

        let large_items: Vec<Value> = (0..120)
            .map(|i| json!({ "id": i, "title": format!("Cinema Title Number {i}"), "overview": "Repeated metadata text for gzip compression test." }))
            .collect();
        let large = MemoEntry::new(json!(large_items));
        assert!(!large.gzip.is_empty(), "large payloads pre-compress with gzip");
        assert!(large.gzip.len() < large.bytes.len(), "gzip smaller than raw JSON");
        assert_eq!(large.etag, fnv1a_etag(&large.bytes));
    }
}
