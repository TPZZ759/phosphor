// Import / sync your viewing history from elsewhere.
// - Letterboxd: reads data export (.zip or CSVs: watched.csv, diary.csv, ratings.csv, watchlist.csv):
//   watched films, ratings (3.5+ = like, 2 or less = dislike) and watchlist (-> Wanted only if not already in catalog).
// - Trakt: OAuth device flow with serialized single-use token refresh, generation-cancelled polling,
//   error reporting on pull, retryable scrobble push, and catalog-aware watchlist import.
use crate::app::App;
use crate::rec::sp;
use crate::util::{norm, now_ms, s};
use axum::{body::Bytes, extract::State, http::StatusCode, response::{IntoResponse, Response}, Json};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

type A = State<Arc<App>>;
const TTL_W: i64 = 7 * 86_400_000;

static REFRESH_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static CONNECT_GEN: AtomicU64 = AtomicU64::new(0);
static PULLING: AtomicBool = AtomicBool::new(false);
static PUSHING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

struct PullGuard;
impl Drop for PullGuard {
    fn drop(&mut self) {
        PULLING.store(false, Ordering::SeqCst);
    }
}

fn pushing_set() -> &'static Mutex<HashSet<String>> {
    PUSHING.get_or_init(|| Mutex::new(HashSet::new()))
}

#[derive(Default)]
pub struct Jobs { pub import: Mutex<Value>, pub trakt: Mutex<Value> }

fn err(code: StatusCode, m: &str) -> Response { (code, Json(json!({ "error": m }))).into_response() }

// ---------------------------------------------------------------- CSV
fn csv(text: &str) -> Vec<HashMap<String, String>> {
    let mut rows: Vec<Vec<String>> = vec![]; let mut row = vec![]; let mut f = String::new(); let mut q = false;
    let mut it = text.trim_start_matches('\u{feff}').chars().peekable();
    while let Some(c) = it.next() {
        match (c, q) {
            ('"', true) if it.peek() == Some(&'"') => { f.push('"'); it.next(); }
            ('"', _) => q = !q,
            (',', false) => { row.push(std::mem::take(&mut f)); }
            ('\n', false) => { row.push(std::mem::take(&mut f)); rows.push(std::mem::take(&mut row)); }
            ('\r', false) => {}
            _ => f.push(c),
        }
    }
    if !f.is_empty() || !row.is_empty() { row.push(f); rows.push(row); }
    let Some(head) = rows.first().cloned() else { return vec![] };
    rows.into_iter().skip(1).filter(|r| r.len() > 1).map(|r| head.iter().cloned().zip(r).collect()).collect()
}

fn files_from(body: &[u8]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if body.starts_with(b"PK") {
        if let Ok(mut z) = zip::ZipArchive::new(std::io::Cursor::new(body)) {
            for i in 0..z.len() {
                if let Ok(mut f) = z.by_index(i) {
                    let name = f.name().rsplit('/').next().unwrap_or("").to_lowercase();
                    if !name.ends_with(".csv") || f.name().contains("deleted/") || f.name().contains("orphaned/") { continue; }
                    let mut t = String::new(); use std::io::Read;
                    if f.read_to_string(&mut t).is_ok() { out.insert(name, t); }
                }
            }
        }
    } else if let Ok(v) = serde_json::from_slice::<Value>(body) {
        // {"files": {"watched.csv": "..."}}
        for (k, t) in v["files"].as_object().into_iter().flatten() { out.insert(k.to_lowercase(), s(t)); }
    }
    out
}

fn pick_best_movie_hit(results: &[Value], title: &str, target_year: Option<i32>) -> Option<(String, String)> {
    let want = norm(title);
    let mut best: Option<(i32, f64, String, String)> = None;
    for hit in results {
        let Some(id) = hit["id"].as_i64() else { continue };
        let rd_year = s(&hit["release_date"]).get(0..4).and_then(|y| y.parse::<i32>().ok());
        if let Some(ty) = target_year {
            match rd_year {
                Some(ry) if (ry - ty).abs() <= 1 => {}
                _ => continue,
            }
        }
        let h_title = norm(&s(&hit["title"]));
        let h_orig = norm(&s(&hit["original_title"]));
        let exact_title = (!want.is_empty() && (h_title == want || h_orig == want)) as i32;
        let exact_year = match (target_year, rd_year) { (Some(a), Some(b)) if a == b => 1, _ => 0 };
        let score = exact_title * 4 + exact_year * 2;
        let pop = hit["popularity"].as_f64().unwrap_or(0.0);
        let replace = match &best {
            None => true,
            Some((bs, bp, _, _)) => score > *bs || (score == *bs && pop > *bp),
        };
        if replace {
            best = Some((score, pop, id.to_string(), s(&hit["poster_path"])));
        }
    }
    best.map(|(_, _, id, pp)| (id, pp))
}

/// Match a Letterboxd film to TMDB using `primary_release_year` first, then `year ± 1` fallback.
async fn tmdb_movie(app: &App, title: &str, year: &str) -> Option<(String, String)> {
    let title = title.trim();
    let year = year.trim();
    if title.is_empty() { return None; }
    let target_yr = year.parse::<i32>().ok();

    if !year.is_empty() {
        if let Some(r) = app.tmdb.get("/search/movie", [sp("query", title), sp("primary_release_year", year)], TTL_W).await {
            if let Some(arr) = r["results"].as_array() {
                if let Some(found) = pick_best_movie_hit(arr, title, target_yr).or_else(|| {
                    arr.first().and_then(|h| Some((h["id"].as_i64()?.to_string(), s(&h["poster_path"]))))
                }) {
                    return Some(found);
                }
            }
        }
    }

    // Fallback: search without year filter and accept release year within target_year ± 1
    let r = app.tmdb.get("/search/movie", [sp("query", title)], TTL_W).await?;
    let arr = r["results"].as_array()?;
    pick_best_movie_hit(arr, title, target_yr).or_else(|| {
        if target_yr.is_none() {
            arr.first().and_then(|h| Some((h["id"].as_i64()?.to_string(), s(&h["poster_path"]))))
        } else {
            None
        }
    })
}

pub async fn letterboxd(State(app): A, body: Bytes) -> Response {
    if !app.tmdb.enabled() { return err(StatusCode::BAD_REQUEST, "Add a TMDB key first (needed to match films)."); }
    let files = files_from(&body);
    let watched = files.get("watched.csv").map(|t| csv(t)).unwrap_or_default();
    let diary = files.get("diary.csv").map(|t| csv(t)).unwrap_or_default();
    let ratings = files.get("ratings.csv").map(|t| csv(t)).unwrap_or_default();
    let watchlist = files.get("watchlist.csv").map(|t| csv(t)).unwrap_or_default();
    if watched.is_empty() && diary.is_empty() && ratings.is_empty() && watchlist.is_empty() {
        return err(StatusCode::BAD_REQUEST, "That doesn't look like a Letterboxd export. Use the .zip from letterboxd.com/settings/data (Export your data).");
    }
    if app.jobs.import.lock().unwrap()["running"].as_bool() == Some(true) {
        return err(StatusCode::CONFLICT, "An import is already running.");
    }

    let mut diary = diary;
    // Process newest diary entries first so rewatches use the latest rating when absent from ratings.csv.
    diary.sort_by(|a, b| {
        let da = a.get("Watched Date").filter(|x| !x.trim().is_empty()).or_else(|| a.get("Date")).map(|s| s.as_str()).unwrap_or("");
        let db = b.get("Watched Date").filter(|x| !x.trim().is_empty()).or_else(|| b.get("Date")).map(|s| s.as_str()).unwrap_or("");
        db.cmp(da)
    });

    let mut todo: Vec<(u8, HashMap<String, String>)> = vec![];
    // Process ratings.csv BEFORE diary.csv so authoritative current Letterboxd ratings win without overwriting/double-counting.
    for r in watched { todo.push((b'w', r)); }
    for r in ratings { todo.push((b'r', r)); }
    for r in diary { todo.push((b'd', r)); }
    for r in watchlist { todo.push((b'l', r)); }

    // Deduplicate TMDB lookups across watched/diary/ratings/watchlist by (norm(Name), Year)
    let mut unique: Vec<((String, String), String, String)> = vec![];
    let mut seen_q: HashSet<(String, String)> = HashSet::new();
    for (_, r) in &todo {
        let name = r.get("Name").cloned().unwrap_or_default();
        let year = r.get("Year").cloned().unwrap_or_default();
        let qk = (norm(&name), year.trim().to_string());
        if !qk.0.is_empty() && seen_q.insert(qk.clone()) {
            unique.push((qk, name, year));
        }
    }

    let total = unique.len().max(1);
    *app.jobs.import.lock().unwrap() = json!({ "running": true, "source": "Letterboxd", "done": 0, "total": total });
    let a = app.clone();
    tokio::spawn(async move {
        let mut resolved: HashMap<(String, String), Option<(String, String)>> = HashMap::new();
        for chunk in unique.chunks(6) {
            let found = futures_util::future::join_all(chunk.iter().map(|(_, n, y)| {
                let a = a.clone();
                let (n, y) = (n.clone(), y.clone());
                async move { tmdb_movie(&a, &n, &y).await }
            })).await;
            for ((qk, _, _), m) in chunk.iter().zip(found) {
                resolved.insert(qk.clone(), m);
            }
            { let mut j = a.jobs.import.lock().unwrap(); j["done"] = json!(resolved.len()); }
        }

        let cat = a.catalog();
        let (nw, nl, nd, nq, miss) = a.state.with(|st| {
            apply_letterboxd_import(st, &todo, &resolved, now_ms(), |id| {
                // Allow missing OR CAM-only catalog items into `wanted` so clean HD/4K upgrade alerts fire!
                cat.by_tmdb("movie", id).map_or(true, |it| crate::showcase::is_cam_only(&a, it))
            })
        });
        a.state.save(); a.memo.clear(); tokio::spawn(crate::prewarm_pub(a.clone()));
        *a.jobs.import.lock().unwrap() = json!({
            "running": false, "source": "Letterboxd", "done": total, "total": total,
            "result": { "watched": nw, "liked": nl, "disliked": nd, "watchlist": nq, "unmatched": miss }
        });
        println!("[import] letterboxd: {nw} watched, {nl} liked, {nd} disliked, {nq} watchlist ({} unique looked up)", unique.len());
    });
    Json(json!({ "ok": true, "total": total })).into_response()
}
pub async fn import_status(State(app): A) -> Response { Json(app.jobs.import.lock().unwrap().clone()).into_response() }

fn apply_letterboxd_import(
    st: &mut Value,
    todo: &[(u8, HashMap<String, String>)],
    resolved: &HashMap<(String, String), Option<(String, String)>>,
    now: i64,
    should_add_wanted: impl Fn(&str) -> bool,
) -> (usize, usize, usize, usize, Vec<String>) {
    let (mut nw, mut nl, mut nd, mut nq, mut miss) = (0, 0, 0, 0, vec![]);
    let mut miss_seen: HashSet<String> = HashSet::new();
    let date_ms = |d: &str| {
        chrono::NaiveDate::parse_from_str(d.trim(), "%Y-%m-%d")
            .ok()
            .and_then(|d| d.and_hms_opt(12, 0, 0))
            .map(|t| t.and_utc().timestamp_millis())
            .unwrap_or(now)
    };

    for (k, r) in todo {
        let title = r.get("Name").cloned().unwrap_or_default();
        let year = r.get("Year").cloned().unwrap_or_default();
        let qk = (norm(&title), year.trim().to_string());
        let Some(Some((id, poster))) = resolved.get(&qk) else {
            if !title.is_empty() && miss.len() < 40 && miss_seen.insert(title.clone()) {
                miss.push(title);
            }
            continue;
        };
        let key = format!("movie:{id}");
        match *k {
            b'w' => {
                let ts = date_ms(r.get("Date").map(|x| x.as_str()).unwrap_or(""));
                if st["watched"].get(&key).is_none() {
                    st["watched"][&key] = json!({ "t": ts, "title": title, "src": "letterboxd" });
                    nw += 1;
                }
            }
            b'r' => {
                let ts = date_ms(r.get("Date").map(|x| x.as_str()).unwrap_or(""));
                let v: f64 = r.get("Rating").and_then(|x| x.trim().parse().ok()).unwrap_or(0.0);
                if (v >= 3.5 || (v > 0.0 && v <= 2.0)) && st["ratings"].get(&key).is_none() {
                    st["ratings"][&key] = json!({ "v": if v >= 3.5 { 1 } else { -1 }, "title": title, "t": ts, "src": "letterboxd" });
                    if v >= 3.5 { nl += 1 } else { nd += 1 }
                }
                if st["watched"].get(&key).is_none() {
                    st["watched"][&key] = json!({ "t": ts, "title": title, "src": "letterboxd" });
                    nw += 1;
                }
            }
            b'd' => {
                let dstr = r.get("Watched Date").filter(|x| !x.trim().is_empty())
                    .or_else(|| r.get("Date"))
                    .map(|x| x.as_str())
                    .unwrap_or("");
                let ts = date_ms(dstr);
                if st["watched"].get(&key).is_none() {
                    st["watched"][&key] = json!({ "t": ts, "title": title, "src": "letterboxd" });
                    nw += 1;
                }
                if let Some(v) = r.get("Rating").and_then(|x| x.trim().parse::<f64>().ok()) {
                    if (v >= 3.5 || (v > 0.0 && v <= 2.0)) && st["ratings"].get(&key).is_none() {
                        st["ratings"][&key] = json!({ "v": if v >= 3.5 { 1 } else { -1 }, "title": title, "t": ts, "src": "letterboxd" });
                        if v >= 3.5 { nl += 1 } else { nd += 1 }
                    }
                }
            }
            _ => {
                if should_add_wanted(id) && st["wanted"].get(&key).is_none() {
                    st["wanted"][&key] = json!({
                        "title": title,
                        "year": year.trim().parse::<i64>().ok(),
                        "poster": if poster.is_empty() { Value::Null } else { json!(format!("https://image.tmdb.org/t/p/w342{poster}")) },
                        "t": now
                    });
                    nq += 1;
                }
            }
        }
    }
    (nw, nl, nd, nq, miss)
}

// ---------------------------------------------------------------- Trakt
const API: &str = "https://api.trakt.tv";
fn tcfg(app: &App) -> (String, String) { (app.cfg.str("traktClientId"), app.cfg.str("traktClientSecret")) }
fn token(app: &App) -> Option<String> { let t = app.cfg.get("traktAuth"); t["access_token"].as_str().filter(|x| !x.is_empty()).map(String::from) }

fn needs_refresh(app: &App) -> bool {
    let a = app.cfg.get("traktAuth");
    let exp = a["created_at"].as_i64().unwrap_or(0) + a["expires_in"].as_i64().unwrap_or(0);
    !a["refresh_token"].is_null() && !s(&a["refresh_token"]).is_empty() && exp - 86_400 <= now_ms() / 1000
}

/// Serialized single-use Trakt OAuth token refresh (double-checked under async Mutex so 6
/// concurrent pull() requests never race and revoke each other's refresh token).
async fn refresh_if_needed(app: &App) -> Result<(), String> {
    if !needs_refresh(app) { return Ok(()); }
    let lock = REFRESH_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;
    if !needs_refresh(app) { return Ok(()); }

    let a = app.cfg.get("traktAuth");
    let (cid, sec) = tcfg(app);
    let r = app.http
        .post(format!("{API}/oauth/token"))
        .json(&json!({
            "refresh_token": a["refresh_token"],
            "client_id": cid,
            "client_secret": sec,
            "redirect_uri": "urn:ietf:wg:oauth:2.0:oob",
            "grant_type": "refresh_token"
        }))
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("Trakt token refresh failed: {e}"))?;
    if !r.status().is_success() {
        return Err(format!("Trakt token refresh HTTP {}", r.status()));
    }
    let v: Value = r.json().await.map_err(|e| format!("Trakt token refresh JSON: {e}"))?;
    if v["access_token"].as_str().map_or(true, |x| x.is_empty()) {
        return Err("Trakt token refresh returned no access_token".into());
    }
    app.cfg.set("traktAuth", v);
    Ok(())
}

async fn call(app: &App, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value, String> {
    refresh_if_needed(app).await?;
    let (cid, _) = tcfg(app);
    let mut rq = app.http.request(method, format!("{API}{path}"))
        .header("trakt-api-version", "2")
        .header("trakt-api-key", &cid)
        .header("Content-Type", "application/json")
        .header("User-Agent", "tv-app/1.0")
        .timeout(std::time::Duration::from_secs(30));
    if let Some(t) = token(app) { rq = rq.bearer_auth(t); }
    if let Some(b) = body { rq = rq.json(&b); }
    let r = rq.send().await.map_err(|e| e.to_string())?;
    let st = r.status(); let txt = r.text().await.unwrap_or_default();
    if !st.is_success() { return Err(format!("Trakt {st}")); }
    Ok(serde_json::from_str(&txt).unwrap_or(Value::Null))
}

pub async fn trakt_info(State(app): A) -> Response {
    let (cid, _) = tcfg(&app);
    let mut j = app.jobs.trakt.lock().unwrap().clone(); if j.is_null() { j = json!({}); }
    j["hasApp"] = json!(!cid.is_empty()); j["connected"] = json!(token(&app).is_some()); j["user"] = app.cfg.get("traktUser"); j["lastSync"] = app.cfg.get("traktLastSync");
    Json(j).into_response()
}

/// Start the device flow: the viewer opens trakt.tv/activate and types the code.
/// Superseded poll loops are cancelled cleanly via `CONNECT_GEN`.
pub async fn trakt_connect(State(app): A, Json(b): Json<Value>) -> Response {
    if let (Some(c), Some(sec)) = (b["clientId"].as_str(), b["clientSecret"].as_str()) {
        if !c.trim().is_empty() {
            app.cfg.set("traktClientId", json!(c.trim()));
            app.cfg.set("traktClientSecret", json!(sec.trim()));
        }
    }
    let (cid, sec) = tcfg(&app);
    if cid.is_empty() || sec.is_empty() {
        return err(StatusCode::BAD_REQUEST, "Paste your Trakt app's Client ID and Client Secret first.");
    }
    let r = match app.http.post(format!("{API}/oauth/device/code")).json(&json!({ "client_id": cid })).timeout(std::time::Duration::from_secs(15)).send().await {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    if !r.status().is_success() {
        return err(StatusCode::BAD_REQUEST, "Trakt didn't accept that Client ID. Check it on trakt.tv/oauth/applications.");
    }
    let d: Value = r.json().await.unwrap_or(Value::Null);
    let gen = CONNECT_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let until = now_ms() + d["expires_in"].as_i64().unwrap_or(600) * 1000;
    *app.jobs.trakt.lock().unwrap() = json!({ "pending": { "code": d["user_code"], "url": d["verification_url"], "until": until } });
    let a = app.clone(); let dc = s(&d["device_code"]); let every = d["interval"].as_u64().unwrap_or(5).max(1);
    tokio::spawn(async move {
        while now_ms() < until {
            tokio::time::sleep(std::time::Duration::from_secs(every)).await;
            if CONNECT_GEN.load(Ordering::SeqCst) != gen { return; }
            let r = a.http.post(format!("{API}/oauth/device/token"))
                .json(&json!({ "code": dc, "client_id": cid, "client_secret": sec }))
                .timeout(std::time::Duration::from_secs(15))
                .send()
                .await;
            if CONNECT_GEN.load(Ordering::SeqCst) != gen { return; }
            let Ok(r) = r else { continue };
            if r.status().as_u16() == 200 {
                if let Ok(v) = r.json::<Value>().await {
                    if CONNECT_GEN.load(Ordering::SeqCst) != gen { return; }
                    a.cfg.set("traktAuth", v);
                }
                if let Ok(me) = call(&a, reqwest::Method::GET, "/users/me", None).await {
                    a.cfg.set("traktUser", json!(s(&me["username"])));
                }
                if CONNECT_GEN.load(Ordering::SeqCst) != gen { return; }
                *a.jobs.trakt.lock().unwrap() = json!({ "connected": true });
                pull(a.clone()).await;
                return;
            }
            if [404u16, 409, 410, 418].contains(&r.status().as_u16()) { break; } // invalid / used / expired / denied
        }
        if CONNECT_GEN.load(Ordering::SeqCst) == gen {
            *a.jobs.trakt.lock().unwrap() = json!({ "error": "The code expired or was declined. Try connecting again." });
        }
    });
    Json(json!({ "code": d["user_code"], "url": d["verification_url"] })).into_response()
}

pub async fn trakt_disconnect(State(app): A) -> Response {
    CONNECT_GEN.fetch_add(1, Ordering::SeqCst);
    for k in ["traktAuth", "traktUser"] { app.cfg.set(k, Value::Null); }
    *app.jobs.trakt.lock().unwrap() = json!({});
    Json(json!({ "ok": true })).into_response()
}

pub async fn trakt_sync(State(app): A) -> Response {
    if token(&app).is_none() { return err(StatusCode::BAD_REQUEST, "Connect Trakt first."); }
    tokio::spawn(pull(app.clone()));
    Json(json!({ "ok": true })).into_response()
}

/// Pull history, ratings and watchlist from Trakt into this app, reporting errors cleanly.
/// Serialized via `PULLING` AtomicBool so manual and scheduled pulls cannot race.
pub async fn pull(app: Arc<App>) {
    if token(&app).is_none() { return; }
    if PULLING.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    let _pull_guard = PullGuard;
    {
        let mut j = app.jobs.trakt.lock().unwrap();
        if !j.is_object() { *j = json!({}); }
        j["syncing"] = json!(true);
        if let Some(m) = j.as_object_mut() { m.remove("error"); }
    }
    let get = |p: &'static str| {
        let a = app.clone();
        async move { call(&a, reqwest::Method::GET, p, None).await }
    };
    let (rwm, rws, rrm, rrs, rlm, rls) = tokio::join!(
        get("/sync/watched/movies"), get("/sync/watched/shows"),
        get("/sync/ratings/movies"), get("/sync/ratings/shows"),
        get("/sync/watchlist/movies"), get("/sync/watchlist/shows")
    );
    let mut errs: Vec<String> = vec![];
    let mut unwrap_or_err = |r: Result<Value, String>| -> Option<Value> {
        match r {
            Ok(v) => Some(v),
            Err(e) => { errs.push(e); None }
        }
    };
    let wm = unwrap_or_err(rwm);
    let ws = unwrap_or_err(rws);
    let rm = unwrap_or_err(rrm);
    let rs = unwrap_or_err(rrs);
    let lm = unwrap_or_err(rlm);
    let ls = unwrap_or_err(rls);

    if wm.is_none() && ws.is_none() && rm.is_none() && rs.is_none() && lm.is_none() && ls.is_none() {
        let msg = errs.first().cloned().unwrap_or_else(|| "Trakt sync failed".into());
        eprintln!("[trakt] pull failed: {msg}");
        *app.jobs.trakt.lock().unwrap() = json!({
            "connected": token(&app).is_some(),
            "syncing": false,
            "error": msg
        });
        return;
    }

    let ms = |t: &Value| chrono::DateTime::parse_from_rfc3339(&s(t)).map(|d| d.timestamp_millis()).unwrap_or_else(|_| now_ms());
    let cat = app.catalog();
    let (mut n_m, mut n_r, mut n_l, mut n_e) = (0, 0, 0, 0);
    app.state.with(|st| {
        for x in wm.as_ref().and_then(|v| v.as_array()).into_iter().flatten() {
            if let Some(id) = x["movie"]["ids"]["tmdb"].as_i64() {
                let k = format!("movie:{id}");
                if st["watched"].get(&k).is_none() {
                    st["watched"][&k] = json!({ "t": ms(&x["last_watched_at"]), "title": x["movie"]["title"], "src": "trakt" });
                    n_m += 1;
                }
            }
        }
        for (arr, mt, kk) in [(&rm, "movie", "movie"), (&rs, "tv", "show")] {
            for x in arr.as_ref().and_then(|v| v.as_array()).into_iter().flatten() {
                let Some(id) = x[kk]["ids"]["tmdb"].as_i64() else { continue };
                let v = x["rating"].as_i64().unwrap_or(0);
                if v >= 7 || (v > 0 && v <= 4) {
                    st["ratings"][format!("{mt}:{id}")] = json!({ "v": if v >= 7 { 1 } else { -1 }, "title": x[kk]["title"], "t": ms(&x["rated_at"]), "src": "trakt" });
                    n_r += 1;
                }
            }
        }
        for (arr, mt, kk) in [(&lm, "movie", "movie"), (&ls, "tv", "show")] {
            for x in arr.as_ref().and_then(|v| v.as_array()).into_iter().flatten() {
                let Some(id) = x[kk]["ids"]["tmdb"].as_i64() else { continue };
                let id_str = id.to_string();
                let k = format!("{mt}:{id}");
                // Skip titles already in our local catalog with a clean (non-CAM) copy so Wanted tracks missing & CAM-only titles
                let needs_wanted = cat.by_tmdb(mt, &id_str).map_or(true, |it| crate::showcase::is_cam_only(&app, it));
                if needs_wanted && st["wanted"].get(&k).is_none() {
                    st["wanted"][&k] = json!({ "title": x[kk]["title"], "year": x[kk]["year"], "t": ms(&x["listed_at"]) });
                    n_l += 1;
                }
            }
        }
    });

    // watched episodes of shows that exist here -> mark those episodes watched (Next up, progress)
    for x in ws.as_ref().and_then(|v| v.as_array()).into_iter().flatten().take(150) {
        let Some(tm) = x["show"]["ids"]["tmdb"].as_i64() else { continue };
        let Some(it) = cat.series_by_tmdb.get(&tm.to_string()).map(|&i| cat.series[i].clone()) else { continue };
        let info = app.xc_info("get_series_info", "series_id", it.id, 6 * 3_600_000).await;
        let mut marks = vec![];
        for season in x["seasons"].as_array().into_iter().flatten() {
            let sn = season["number"].as_i64().unwrap_or(-1);
            for e in season["episodes"].as_array().into_iter().flatten() {
                let en = e["number"].as_i64().unwrap_or(-1);
                if let Some(ep) = info["episodes"][sn.to_string()].as_array().and_then(|a| a.iter().find(|z| crate::util::i(&z["episode_num"]) == en)) {
                    marks.push((crate::util::i(&ep["id"]), sn, en, ms(&e["last_watched_at"])));
                }
            }
        }
        app.state.with(|st| {
            for (eid, sn, en, t) in &marks {
                let k = format!("e:{eid}");
                if st["progress"].get(&k).is_none() {
                    st["progress"][&k] = json!({
                        "key": k, "pos": 1, "dur": 1, "t": t,
                        "item": {
                            "k": "e", "id": eid, "sid": it.id, "title": it.title,
                            "season": sn, "epNum": en,
                            "sub": format!("S{sn}:E{en}"),
                            "poster": it.poster, "backdrop": it.backdrop
                        }
                    });
                    n_e += 1;
                }
            }
        });
    }
    app.state.save(); app.memo.clear(); tokio::spawn(crate::prewarm_pub(app.clone()));
    app.cfg.set("traktLastSync", json!(now_ms()));
    let mut job = json!({
        "connected": true,
        "syncing": false,
        "result": { "watched": n_m, "episodes": n_e, "ratings": n_r, "watchlist": n_l }
    });
    if !errs.is_empty() {
        job["error"] = json!(format!("Partial sync ({} failed: {})", errs.len(), errs[0]));
    }
    *app.jobs.trakt.lock().unwrap() = job;
    println!("[trakt] pulled {n_m} films, {n_e} episodes, {n_r} ratings, {n_l} watchlist{}", if errs.is_empty() { String::new() } else { format!(" ({} errors)", errs.len()) });
}

/// Push one event to Trakt (no-op unless connected). Called from progress / rate / wanted / watched.
pub fn push(app: &Arc<App>, what: &'static str, body: Value) {
    if token(app).is_none() { return; }
    let a = app.clone();
    tokio::spawn(async move {
        let path = match what {
            "history" => "/sync/history",
            "unhistory" => "/sync/history/remove",
            "rate" => "/sync/ratings",
            "unrate" => "/sync/ratings/remove",
            "watchlist" => "/sync/watchlist",
            _ => "/sync/watchlist/remove",
        };
        if let Err(e) = call(&a, reqwest::Method::POST, path, Some(body)).await {
            println!("[trakt] push {what} failed: {e}");
        }
    });
}

fn extract_season_ep(item: &Value) -> Option<(i64, i64)> {
    let sn = item["season"].as_i64()
        .or_else(|| item["season"].as_str().and_then(|x| x.trim().parse::<i64>().ok()));
    let en = item["epNum"].as_i64()
        .or_else(|| item["epNum"].as_str().and_then(|x| x.trim().parse::<i64>().ok()));
    if let (Some(s), Some(e)) = (sn, en) {
        if s >= 0 && e > 0 {
            return Some((s, e));
        }
    }
    let sub = s(&item["sub"]);
    crate::re!(r"(?i)\bS(\d+)\s*:?\s*E(\d+)\b")
        .captures(&sub)
        .and_then(|c| Some((c[1].parse::<i64>().ok()?, c[2].parse::<i64>().ok()?)))
        .filter(|&(s, e)| s >= 0 && e > 0)
}

/// Finished something here: scrobble it to Trakt once. Marks `st["traktPushed"][key]` ONLY AFTER
/// the HTTP push succeeds so transient failures cleanly retry on the next progress update!
pub fn finished(app: &Arc<App>, key: &str, item: &Value, tmdb: &Value) {
    if token(app).is_none() { return; }
    let done = app.state.read(|st| st["traktPushed"].get(key).is_some());
    if done { return; }
    let tm = tmdb.as_str().and_then(|x| x.parse::<i64>().ok()).or_else(|| tmdb.as_i64());
    let body = if key.starts_with("m:") {
        tm.map(|t| json!({ "movies": [{ "ids": { "tmdb": t } }] }))
    } else {
        match (tm, extract_season_ep(item)) {
            (Some(t), Some((sn, en))) => Some(json!({ "shows": [{ "ids": { "tmdb": t }, "seasons": [{ "number": sn, "episodes": [{ "number": en }] }] }] })),
            _ => None,
        }
    };
    let Some(b) = body else { return };
    {
        let mut inflight = pushing_set().lock().unwrap();
        if !inflight.insert(key.to_string()) { return; }
    }
    let a = app.clone();
    let k = key.to_string();
    tokio::spawn(async move {
        match call(&a, reqwest::Method::POST, "/sync/history", Some(b)).await {
            Ok(_) => {
                a.state.with(|st| {
                    if st["traktPushed"].is_null() { st["traktPushed"] = json!({}); }
                    st["traktPushed"][&k] = json!(now_ms());
                });
                a.state.save();
            }
            Err(e) => {
                println!("[trakt] scrobble {k} failed (will retry): {e}");
            }
        }
        pushing_set().lock().unwrap().remove(&k);
    });
}

pub fn ids_body(mt: &str, tmdb: &str) -> Value { let t: i64 = tmdb.parse().unwrap_or(0); if mt == "tv" { json!({ "shows": [{ "ids": { "tmdb": t } }] }) } else { json!({ "movies": [{ "ids": { "tmdb": t } }] }) } }
pub fn season_episodes_body(tmdb: &str, season: i64, episodes: &[i64]) -> Option<Value> {
    let t: i64 = tmdb.parse().ok()?;
    if t <= 0 || episodes.is_empty() { return None; }
    let eps: Vec<Value> = episodes.iter().map(|n| json!({ "number": n })).collect();
    Some(json!({ "shows": [{ "ids": { "tmdb": t }, "seasons": [{ "number": season, "episodes": eps }] }] }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn letterboxd_csv_handles_bom_crlf_quotes_and_commas() {
        let sample = "\u{feff}Date,Name,Year,Letterboxd URI,Rating\r\n\
            2025-01-10,\"Good, the Bad and the Ugly, The\",1966,https://boxd.it/1,4.5\r\n\
            2025-02-14,\"Say \"\"Anything\"\"\",1989,https://boxd.it/2,4.0\r\n\
            \r\n";
        let rows = csv(sample);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get("Name").map(String::as_str), Some("Good, the Bad and the Ugly, The"));
        assert_eq!(rows[0].get("Year").map(String::as_str), Some("1966"));
        assert_eq!(rows[0].get("Rating").map(String::as_str), Some("4.5"));
        assert_eq!(rows[1].get("Name").map(String::as_str), Some("Say \"Anything\""));
        assert_eq!(rows[1].get("Date").map(String::as_str), Some("2025-02-14"));
        assert!(csv("").is_empty());
    }

    #[test]
    fn letterboxd_files_from_extracts_zip_and_skips_deleted_and_orphaned() {
        let mut zbuf = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut zbuf);
            let opt = zip::write::SimpleFileOptions::default();
            zw.start_file("letterboxd-export/watched.csv", opt).unwrap();
            zw.write_all(b"Date,Name,Year\n2025-01-01,Dune,2021\n").unwrap();
            zw.start_file("letterboxd-export/deleted/diary.csv", opt).unwrap();
            zw.write_all(b"Date,Name,Year\n2025-01-01,Removed,2020\n").unwrap();
            zw.start_file("letterboxd-export/orphaned/ratings.csv", opt).unwrap();
            zw.write_all(b"Date,Name,Year\n2025-01-01,Orphan,2019\n").unwrap();
            zw.start_file("letterboxd-export/readme.txt", opt).unwrap();
            zw.write_all(b"ignore me").unwrap();
            zw.finish().unwrap();
        }
        let files = files_from(&zbuf.into_inner());
        assert!(files.contains_key("watched.csv"));
        assert!(!files.contains_key("diary.csv"));
        assert!(!files.contains_key("ratings.csv"));
        assert!(!files.contains_key("readme.txt"));

        // JSON payload variant lowercases filenames
        let json_body = serde_json::to_vec(&json!({
            "files": { "Watchlist.CSV": "Date,Name,Year\n2025-03-01,Arrival,2016\n" }
        })).unwrap();
        let jfiles = files_from(&json_body);
        assert!(jfiles.contains_key("watchlist.csv"));
    }

    #[test]
    fn pick_best_movie_hit_prefers_exact_title_year_and_respects_tolerance() {
        let hits = vec![
            json!({ "id": 100, "title": "Dune: Part Two", "original_title": "Dune: Part Two", "release_date": "2024-02-27", "popularity": 900.0, "poster_path": "/p2.jpg" }),
            json!({ "id": 101, "title": "Dune", "original_title": "Dune", "release_date": "1984-12-14", "popularity": 300.0, "poster_path": "/1984.jpg" }),
            json!({ "id": 102, "title": "Dune", "original_title": "Dune", "release_date": "2021-09-15", "popularity": 200.0, "poster_path": "/2021.jpg" }),
            json!({ "id": 103, "title": "Dune", "original_title": "Dune", "release_date": "2022-01-05", "popularity": 500.0, "poster_path": "/2022.jpg" }),
        ];

        // Exact title + exact year (2021) beats higher-popularity off-by-1 (2022) and rejects 1984
        assert_eq!(
            pick_best_movie_hit(&hits, "Dune", Some(2021)),
            Some(("102".to_string(), "/2021.jpg".to_string()))
        );

        // Year +/-1 tolerance accepts 2021 release when Letterboxd lists 2020 festival year
        assert_eq!(
            pick_best_movie_hit(&hits, "Dune", Some(2020)),
            Some(("102".to_string(), "/2021.jpg".to_string()))
        );

        // Year more than +/-1 away from every candidate returns None
        assert_eq!(pick_best_movie_hit(&hits, "Dune", Some(2005)), None);

        // Original title match works for non-English titles + skips entries missing numeric id
        let intl = vec![
            json!({ "title": "Broken", "release_date": "2019-05-30", "popularity": 999.0 }),
            json!({ "id": 496243, "title": "Parasite", "original_title": "Gisaengchung", "release_date": "2019-05-30", "popularity": 120.0, "poster_path": "/para.jpg" }),
            json!({ "id": 999999, "title": "Other Film", "original_title": "Other Film", "release_date": "2019-06-01", "popularity": 500.0, "poster_path": "/other.jpg" }),
        ];
        assert_eq!(
            pick_best_movie_hit(&intl, "Gisaengchung", Some(2019)),
            Some(("496243".to_string(), "/para.jpg".to_string()))
        );

        // Without target_year, ties on score break by popularity
        assert_eq!(
            pick_best_movie_hit(&hits, "Dune", None),
            Some(("103".to_string(), "/2022.jpg".to_string()))
        );
    }

    #[test]
    fn letterboxd_import_dedups_ratings_diary_preserves_manual_and_allows_cam_wanted() {
        let mut st = json!({
            "watched": {},
            "ratings": {
                "movie:999": { "v": -1, "title": "Manual Film", "t": 100, "src": "local" }
            },
            "wanted": {}
        });
        let row = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
        };
        // Authoritative ratings.csv comes before diary.csv
        let todo = vec![
            (b'r', row(&[("Name", "Dune"), ("Year", "2021"), ("Date", "2025-02-01"), ("Rating", "4.5")])),
            (b'r', row(&[("Name", "Manual Film"), ("Year", "2020"), ("Date", "2025-02-01"), ("Rating", "5.0")])),
            (b'd', row(&[("Name", "Dune"), ("Year", "2021"), ("Watched Date", "2024-01-01"), ("Rating", "2.0")])),
            (b'l', row(&[("Name", "Cam Movie"), ("Year", "2026")])),
            (b'l', row(&[("Name", "Clean Movie"), ("Year", "2025")])),
        ];
        let mut resolved = HashMap::new();
        resolved.insert((norm("Dune"), "2021".into()), Some(("438631".into(), "/dune.jpg".into())));
        resolved.insert((norm("Manual Film"), "2020".into()), Some(("999".into(), "".into())));
        resolved.insert((norm("Cam Movie"), "2026".into()), Some(("777".into(), "/cam.jpg".into())));
        resolved.insert((norm("Clean Movie"), "2025".into()), Some(("888".into(), "/clean.jpg".into())));

        // Cam Movie (777) is CAM-only so should_add_wanted returns true; Clean Movie (888) is clean HD so false
        let (nw, nl, nd, nq, miss) = apply_letterboxd_import(&mut st, &todo, &resolved, 5000, |id| id != "888");
        assert!(miss.is_empty());
        assert_eq!(nw, 2, "Dune + Manual Film watched once each");
        assert_eq!(nl, 1, "Dune liked once (no double count with diary, Manual Film not overwritten)");
        assert_eq!(nd, 0, "diary 2.0 rating must not overwrite or add dislike over ratings.csv 4.5");
        assert_eq!(st["ratings"]["movie:438631"]["v"], json!(1));
        assert_eq!(st["ratings"]["movie:999"]["v"], json!(-1), "manual rating preserved");
        assert_eq!(nq, 1, "CAM-only movie added to wanted; clean movie skipped");
        assert!(st["wanted"].get("movie:777").is_some());
        assert!(st["wanted"].get("movie:888").is_none());
    }

    #[test]
    fn extract_season_ep_reads_fields_and_sxxexx_sub_formats() {
        assert_eq!(extract_season_ep(&json!({ "season": 2, "epNum": 7 })), Some((2, 7)));
        assert_eq!(extract_season_ep(&json!({ "season": "3", "epNum": "12" })), Some((3, 12)));
        assert_eq!(extract_season_ep(&json!({ "sub": "S1:E4 · Pilot" })), Some((1, 4)));
        assert_eq!(extract_season_ep(&json!({ "sub": "S04E09" })), Some((4, 9)));
        assert_eq!(extract_season_ep(&json!({ "sub": "Episode title only" })), None);
    }
}
