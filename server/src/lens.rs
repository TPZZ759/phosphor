// Pillar 4: Mind Lens Critical Media Literacy, Subtext, Bias & Human-Nature Study Engine,
// plus persistent AniList GraphQL enrichment cache shared with Pillar 5.
use crate::app::App;
use crate::meta::genre_name;
use crate::util::{enc, norm, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OnceCell;

const LENS_TTL_MS: i64 = 30 * 86_400_000;
const ANILIST_TTL_MS: i64 = 30 * 86_400_000;
const MAX_LENS_ENTRIES: usize = 1500;
const MAX_ANILIST_ENTRIES: usize = 2500;
const UA: &str = "tv-rs/1.0 (media-lens; critical-literacy)";

/// Curated list of prestige anime studios recognized for auteur craft and thematic depth.
pub const PRESTIGE_ANIME_STUDIOS: &[&str] = &[
    "Madhouse",
    "Studio Ghibli",
    "Kyoto Animation",
    "MAPPA",
    "ufotable",
    "Wit Studio",
    "Bones",
    "Production I.G",
    "Science SARU",
    "Shaft",
    "Trigger",
    "Studio Trigger",
    "Gainax",
    "Sunrise",
    "Manglobe",
    "CoMix Wave",
    "Studio Bind",
    "CloverWorks",
    "David Production",
    "White Fox",
    "Kinema Citrus",
    "Orange",
    "P.A. Works",
    "Khara",
    "Studio Chizu",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CacheEntry {
    t: i64,
    #[serde(default)]
    lru: i64,
    d: Value,
}

/// Persistent thread-safe cache for Mind Lens briefings (`data/lens-cache.json`) and
/// AniList GraphQL enrichment (`data/anilist-cache.json`) with 30-day TTL, LRU cap,
/// and race-free in-flight request deduplication.
pub struct LensCache {
    lens_file: PathBuf,
    al_file: PathBuf,
    lens: Mutex<HashMap<String, CacheEntry>>,
    al: Mutex<HashMap<String, CacheEntry>>,
    lens_inflight: tokio::sync::Mutex<HashMap<String, Arc<OnceCell<Result<Value, String>>>>>,
    al_inflight: tokio::sync::Mutex<HashMap<String, Arc<OnceCell<Option<Value>>>>>,
}

fn load_cache_map(path: &Path, ttl_ms: i64, max_entries: usize) -> HashMap<String, CacheEntry> {
    let mut map: HashMap<String, CacheEntry> = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let now = now_ms();
    for entry in map.values_mut() {
        if entry.lru == 0 {
            entry.lru = entry.t;
        }
    }
    prune_map(&mut map, now, ttl_ms, max_entries);
    map
}

fn prune_map(map: &mut HashMap<String, CacheEntry>, now: i64, ttl_ms: i64, max_entries: usize) {
    let cutoff = now - ttl_ms;
    map.retain(|_, e| e.t >= cutoff);
    if map.len() > max_entries {
        let mut by_lru: Vec<(i64, String)> = map
            .iter()
            .map(|(k, e)| (e.lru, k.clone()))
            .collect();
        by_lru.sort_unstable_by_key(|x| x.0);
        let drop_n = map.len() - max_entries;
        for (_, k) in by_lru.into_iter().take(drop_n) {
            map.remove(&k);
        }
    }
}

fn clean_search_title(raw: &str) -> String {
    let stripped = crate::re!(r"\s*[\(\[]\s*(?:19|20)\d{2}\s*[\)\]]\s*$").replace(raw.trim(), "");
    let stripped = crate::re!(r"\s*\[[^\]]{1,24}\]\s*$").replace(&stripped, "");
    stripped.trim().to_string()
}

fn anilist_key(title: &str) -> String {
    let cleaned = clean_search_title(title);
    let n = norm(&cleaned);
    if n.is_empty() {
        cleaned.to_lowercase()
    } else {
        n
    }
}

impl LensCache {
    /// Load `data/lens-cache.json` and `data/anilist-cache.json` with 30-day TTL pruning.
    pub fn new(data_dir: &Path) -> Self {
        let lens_file = data_dir.join("lens-cache.json");
        let al_file = data_dir.join("anilist-cache.json");
        let lens = load_cache_map(&lens_file, LENS_TTL_MS, MAX_LENS_ENTRIES);
        let al = load_cache_map(&al_file, ANILIST_TTL_MS, MAX_ANILIST_ENTRIES);
        Self {
            lens_file,
            al_file,
            lens: Mutex::new(lens),
            al: Mutex::new(al),
            lens_inflight: tokio::sync::Mutex::new(HashMap::new()),
            al_inflight: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Return a fresh cached Mind Lens briefing for `key` (e.g. `"m:123"` or `"s:456"`).
    pub fn cached_lens(&self, key: &str) -> Option<Value> {
        let now = now_ms();
        let mut g = self.lens.lock().unwrap();
        let entry = g.get_mut(key)?;
        if now - entry.t >= LENS_TTL_MS {
            g.remove(key);
            return None;
        }
        entry.lru = now;
        Some(entry.d.clone())
    }

    /// Persist a Mind Lens briefing for `key` to `data/lens-cache.json`.
    pub fn put_lens(&self, key: &str, data: Value) {
        let now = now_ms();
        let bytes = {
            let mut g = self.lens.lock().unwrap();
            g.insert(key.to_string(), CacheEntry { t: now, lru: now, d: data });
            prune_map(&mut g, now, LENS_TTL_MS, MAX_LENS_ENTRIES);
            serde_json::to_vec(&*g).ok()
        };
        if let Some(body) = bytes {
            let _ = crate::store::atomic_write(&self.lens_file, &body);
        }
    }

    fn cached_anilist_raw(&self, title: &str) -> Option<Value> {
        let key = anilist_key(title);
        if key.is_empty() {
            return None;
        }
        let now = now_ms();
        let mut g = self.al.lock().unwrap();
        let entry = g.get_mut(&key)?;
        if now - entry.t >= ANILIST_TTL_MS {
            g.remove(&key);
            return None;
        }
        entry.lru = now;
        Some(entry.d.clone())
    }

    /// Return fresh AniList enrichment metadata for `title` (returns `None` on miss or negative-cached null).
    pub fn cached_anilist(&self, title: &str) -> Option<Value> {
        self.cached_anilist_raw(title).filter(|v| !v.is_null())
    }

    /// Persist an AniList enrichment record (or `Value::Null` negative-cache marker) to `data/anilist-cache.json`.
    pub fn put_anilist(&self, title: &str, data: Value) {
        let key = anilist_key(title);
        if key.is_empty() {
            return;
        }
        let now = now_ms();
        let bytes = {
            let mut g = self.al.lock().unwrap();
            g.insert(key, CacheEntry { t: now, lru: now, d: data });
            prune_map(&mut g, now, ANILIST_TTL_MS, MAX_ANILIST_ENTRIES);
            serde_json::to_vec(&*g).ok()
        };
        if let Some(body) = bytes {
            let _ = crate::store::atomic_write(&self.al_file, &body);
        }
    }

    /// Return aggregate cache coverage statistics:
    /// `{ analyzedCount, highSubstanceCount, anilistEnrichedCount }`.
    pub fn stats(&self) -> Value {
        let now = now_ms();
        let (analyzed_count, high_substance_count) = {
            let g = self.lens.lock().unwrap();
            let mut total = 0usize;
            let mut high = 0usize;
            for entry in g.values() {
                if now - entry.t >= LENS_TTL_MS || entry.d.is_null() {
                    continue;
                }
                total += 1;
                if entry.d["substanceScore"].as_i64().unwrap_or(0) >= 70 {
                    high += 1;
                }
            }
            (total, high)
        };
        let anilist_enriched_count = {
            let g = self.al.lock().unwrap();
            g.values()
                .filter(|entry| now - entry.t < ANILIST_TTL_MS && !entry.d.is_null())
                .count()
        };
        json!({
            "analyzedCount": analyzed_count,
            "highSubstanceCount": high_substance_count,
            "anilistEnrichedCount": anilist_enriched_count,
        })
    }
}

fn is_prestige_studio(name: &str) -> bool {
    let low = name.trim().to_lowercase();
    if low.is_empty() {
        return false;
    }
    PRESTIGE_ANIME_STUDIOS.iter().any(|&p| {
        let pl = p.to_lowercase();
        low == pl || low.contains(&pl) || (pl.len() >= 5 && pl.contains(&low))
    })
}

fn strip_html(raw: &str) -> String {
    let with_nl = crate::re!(r"(?i)<br\s*/?>").replace_all(raw, "\n");
    let no_tags = crate::re!(r"<[^>]+>").replace_all(&with_nl, "");
    let decoded = no_tags
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#039;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&hellip;", "...")
        .replace("&nbsp;", " ");
    crate::re!(r"[ \t]{2,}")
        .replace_all(&decoded, " ")
        .trim()
        .to_string()
}

fn map_anilist_source(raw: &str) -> String {
    match raw.trim().to_ascii_uppercase().as_str() {
        "MANGA" => "Manga",
        "ORIGINAL" => "Original Anime",
        "LIGHT_NOVEL" => "Light Novel",
        "VISUAL_NOVEL" => "Visual Novel",
        "VIDEO_GAME" => "Video Game",
        "NOVEL" => "Novel",
        "WEB_NOVEL" => "Web Novel",
        "DOUJINSHI" => "Doujinshi",
        "ANIME" => "Anime",
        "OTHER" => "Other",
        "MULTIMEDIA_PROJECT" => "Multimedia Project",
        "PICTURE_BOOK" => "Picture Book",
        "COMIC" => "Comic",
        "GAME" => "Game",
        "" => "",
        other => return crate::util::title_case(&other.replace('_', " ").to_lowercase()),
    }
    .to_string()
}

fn detect_demographic(tags: &[Value], genres: &[String]) -> Option<&'static str> {
    let check = |s: &str| -> Option<&'static str> {
        let low = s.to_ascii_lowercase();
        if low == "seinen" {
            Some("Seinen")
        } else if low == "josei" {
            Some("Josei")
        } else if low == "shounen" || low == "shonen" {
            Some("Shounen")
        } else if low == "shoujo" || low == "shojo" {
            Some("Shoujo")
        } else {
            None
        }
    };
    for t in tags {
        if let Some(name) = t["name"].as_str() {
            if let Some(d) = check(name) {
                return Some(d);
            }
        }
    }
    for g in genres {
        if let Some(d) = check(g) {
            return Some(d);
        }
    }
    None
}

fn score_anilist_candidate(media: &Value, search_norm: &str, year: Option<i64>) -> i64 {
    let eng = norm(media["title"]["english"].as_str().unwrap_or(""));
    let rom = norm(media["title"]["romaji"].as_str().unwrap_or(""));
    let nat = media["title"]["native"].as_str().unwrap_or("").trim().to_lowercase();
    let mut score = 0i64;
    let mut title_matched = false;

    for cand in [&eng, &rom] {
        if cand.is_empty() {
            continue;
        }
        if cand.as_str() == search_norm {
            score = score.max(120);
            title_matched = true;
        } else if cand.starts_with(search_norm) || search_norm.starts_with(cand.as_str()) {
            score = score.max(70);
            title_matched = true;
        } else if cand.contains(search_norm) || search_norm.contains(cand.as_str()) {
            score = score.max(45);
            title_matched = true;
        }
    }
    if !title_matched && !nat.is_empty() && nat.as_str() == search_norm {
        score = 100;
        title_matched = true;
    }
    if !title_matched {
        let search_words: Vec<&str> = search_norm.split_whitespace().filter(|w| w.len() >= 2).collect();
        let best_overlap = [&eng, &rom]
            .iter()
            .map(|cand| {
                search_words
                    .iter()
                    .filter(|w| cand.split_whitespace().any(|cw| cw == **w))
                    .count()
            })
            .max()
            .unwrap_or(0);
        if search_words.is_empty() || best_overlap * 2 < search_words.len() {
            return -100;
        }
        score += (best_overlap as i64) * 18;
    }

    let cand_year = media["seasonYear"]
        .as_i64()
        .or_else(|| media["startDate"]["year"].as_i64());
    if let (Some(y), Some(cy)) = (year.filter(|&y| y > 1900), cand_year) {
        let diff = (y - cy).abs();
        if diff == 0 {
            score += 60;
        } else if diff == 1 {
            score += 25;
        } else if diff > 3 {
            score -= 40;
        }
    }

    let pop = media["popularity"].as_i64().unwrap_or(0);
    score += (pop / 50_000).min(15);
    score
}

fn normalize_anilist_media(media: &Value) -> Value {
    let mut main_studio: Option<String> = None;
    let mut studios: Vec<String> = Vec::new();
    let mut seen_studios: HashSet<String> = HashSet::new();

    if let Some(edges) = media["studios"]["edges"].as_array() {
        for edge in edges {
            let is_main = edge["isMain"].as_bool().unwrap_or(false);
            let is_anim = edge["node"]["isAnimationStudio"].as_bool().unwrap_or(false);
            let name = edge["node"]["name"].as_str().unwrap_or("").trim();
            if name.is_empty() {
                continue;
            }
            if is_main && is_anim && main_studio.is_none() {
                main_studio = Some(name.to_string());
            }
            if seen_studios.insert(name.to_lowercase()) {
                studios.push(name.to_string());
            }
        }
        if main_studio.is_none() {
            for edge in edges {
                if edge["isMain"].as_bool().unwrap_or(false) {
                    if let Some(name) = edge["node"]["name"].as_str().map(str::trim).filter(|n| !n.is_empty()) {
                        main_studio = Some(name.to_string());
                        break;
                    }
                }
            }
        }
    } else if let Some(nodes) = media["studios"]["nodes"].as_array() {
        for node in nodes {
            let is_anim = node["isAnimationStudio"].as_bool().unwrap_or(false);
            let name = node["name"].as_str().unwrap_or("").trim();
            if name.is_empty() {
                continue;
            }
            if is_anim && main_studio.is_none() {
                main_studio = Some(name.to_string());
            }
            if seen_studios.insert(name.to_lowercase()) {
                studios.push(name.to_string());
            }
        }
    }

    let studio = main_studio.unwrap_or_else(|| studios.first().cloned().unwrap_or_default());
    let prestige_studio = studios.iter().any(|st| is_prestige_studio(st));

    let genres: Vec<String> = media["genres"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|g| g.as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string))
        .collect();

    let mut raw_tags: Vec<(i64, Value)> = Vec::new();
    for t in media["tags"].as_array().into_iter().flatten() {
        if t["isMediaSpoiler"].as_bool().unwrap_or(false)
            || t["isGeneralSpoiler"].as_bool().unwrap_or(false)
        {
            continue;
        }
        let rank = t["rank"].as_i64().unwrap_or(0);
        if rank < 40 {
            continue;
        }
        let name = t["name"].as_str().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let category = t["category"].as_str().unwrap_or("").trim();
        raw_tags.push((
            rank,
            json!({
                "name": name,
                "rank": rank,
                "category": category,
            }),
        ));
    }
    raw_tags.sort_by(|a, b| b.0.cmp(&a.0));
    let tags: Vec<Value> = raw_tags.into_iter().map(|(_, v)| v).collect();

    let demographic = detect_demographic(&tags, &genres);
    let source_mat = map_anilist_source(media["source"].as_str().unwrap_or(""));
    let season_year = media["seasonYear"]
        .as_i64()
        .or_else(|| media["startDate"]["year"].as_i64());
    let description = strip_html(media["description"].as_str().unwrap_or(""));

    json!({
        "id": media["id"],
        "title": {
            "romaji": media["title"]["romaji"].as_str().unwrap_or(""),
            "english": media["title"]["english"].as_str().unwrap_or(""),
            "native": media["title"]["native"].as_str().unwrap_or(""),
        },
        "studio": studio,
        "studios": studios,
        "prestigeStudio": prestige_studio,
        "demographic": demographic,
        "sourceMat": source_mat,
        "format": media["format"].as_str().unwrap_or(""),
        "episodes": media["episodes"],
        "duration": media["duration"],
        "seasonYear": season_year,
        "meanScore": media["meanScore"],
        "popularity": media["popularity"].as_i64().unwrap_or(0),
        "isAdult": media["isAdult"].as_bool().unwrap_or(false),
        "genres": genres,
        "description": description,
        "tags": tags,
    })
}

/// Fetch and persistently cache anime metadata from AniList GraphQL API (or return cached value).
/// Negative-caches `Value::Null` when AniList returns 200 OK with no matching media.
pub async fn ensure_anilist(app: &Arc<App>, title: &str, year: Option<i64>) -> Option<Value> {
    let cleaned = clean_search_title(title);
    if cleaned.len() < 2 {
        return None;
    }
    if let Some(cached) = app.lens.cached_anilist_raw(&cleaned) {
        return if cached.is_null() { None } else { Some(cached) };
    }

    let ck = format!("{}:{}", anilist_key(&cleaned), year.unwrap_or(0));
    let cell = {
        let mut g = app.lens.al_inflight.lock().await;
        g.entry(ck.clone()).or_insert_with(|| Arc::new(OnceCell::new())).clone()
    };

    let res = cell
        .get_or_init(|| async {
            const QUERY: &str = r#"
query ($search: String) {
  Page(page: 1, perPage: 5) {
    media(search: $search, type: ANIME, sort: [SEARCH_MATCH, POPULARITY_DESC]) {
      id
      title { romaji english native }
      format
      episodes
      duration
      seasonYear
      startDate { year }
      source
      meanScore
      popularity
      isAdult
      genres
      description(asHtml: false)
      studios {
        edges {
          isMain
          node { name isAnimationStudio }
        }
      }
      tags {
        name
        rank
        isMediaSpoiler
        isGeneralSpoiler
        category
      }
    }
  }
}
"#;
            let body = json!({
                "query": QUERY,
                "variables": { "search": cleaned }
            });
            let resp = app
                .http
                .post("https://graphql.anilist.co")
                .header("User-Agent", UA)
                .header("Accept", "application/json")
                .timeout(Duration::from_secs(10))
                .json(&body)
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let json: Value = resp.json().await.ok()?;
            let list = json["data"]["Page"]["media"].as_array()?;
            let search_norm = norm(&cleaned);
            let best = list
                .iter()
                .map(|m| (score_anilist_candidate(m, &search_norm, year), m))
                .filter(|(sc, _)| *sc > 0)
                .max_by_key(|(sc, _)| *sc)
                .map(|(_, m)| normalize_anilist_media(m));

            match best {
                Some(normed) => {
                    app.lens.put_anilist(&cleaned, normed.clone());
                    Some(normed)
                }
                None => {
                    // Valid GraphQL response with no confident match -> negative-cache null
                    app.lens.put_anilist(&cleaned, Value::Null);
                    None
                }
            }
        })
        .await
        .clone();

    {
        let mut g = app.lens.al_inflight.lock().await;
        if g.get(&ck).map_or(false, |cur| Arc::ptr_eq(cur, &cell)) {
            g.remove(&ck);
        }
    }
    res
}

fn score_wiki_search_hit(hit: &Value, title_norm: &str, year: Option<i64>, is_series: bool, is_anime: bool) -> i64 {
    let page_title = hit["title"].as_str().unwrap_or("");
    let pt_low = page_title.to_lowercase();
    if pt_low.contains("(disambiguation)") || pt_low.contains("soundtrack") || pt_low.contains("video game") {
        return -100;
    }
    let pt_norm = norm(page_title);
    let snippet = hit["snippet"].as_str().unwrap_or("").to_lowercase();
    let mut score = 0i64;

    if pt_norm == title_norm {
        score += 90;
    } else if pt_norm.starts_with(title_norm) {
        score += 55;
    } else if pt_norm.contains(title_norm) {
        score += 30;
    } else {
        let words: Vec<&str> = title_norm.split_whitespace().filter(|w| w.len() >= 3).collect();
        let hits = words.iter().filter(|w| pt_norm.contains(**w)).count();
        if words.is_empty() || hits * 2 < words.len() {
            return -50;
        }
        score += (hits as i64) * 15;
    }

    if is_anime && (pt_low.contains("anime") || snippet.contains("anime") || snippet.contains("manga")) {
        score += 30;
    }
    if is_series && (pt_low.contains("tv series") || pt_low.contains("television series") || snippet.contains("television series")) {
        score += 28;
    }
    if !is_series && (pt_low.contains("film)") || snippet.contains("directed by") || snippet.contains("film")) {
        score += 26;
    }
    if let Some(y) = year.filter(|&y| y > 1900) {
        let ys = y.to_string();
        if pt_low.contains(&ys) || snippet.contains(&ys) {
            score += 25;
        }
    }
    score
}

async fn wiki_search_one(http: &reqwest::Client, query: &str) -> Vec<Value> {
    let url = format!(
        "https://en.wikipedia.org/w/api.php?action=query&list=search&srsearch={}&srlimit=5&format=json&utf8=1",
        enc(query)
    );
    let Ok(resp) = http
        .get(&url)
        .header("User-Agent", UA)
        .timeout(Duration::from_secs(8))
        .send()
        .await
    else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(val) = resp.json::<Value>().await else {
        return Vec::new();
    };
    val["query"]["search"].as_array().cloned().unwrap_or_default()
}

/// Fetch up to 14,000 characters of plain-text Wikipedia context (`(resolved_title, extract)`)
/// for a movie, series, or anime.
pub async fn fetch_wikipedia_context(
    http: &reqwest::Client,
    title: &str,
    year: Option<i64>,
    is_series: bool,
    is_anime: bool,
) -> Option<(String, String)> {
    let cleaned = clean_search_title(title);
    if cleaned.len() < 2 {
        return None;
    }
    let title_norm = norm(&cleaned);
    let kind_hint = if is_anime {
        if is_series { "anime television series" } else { "anime film" }
    } else if is_series {
        "television series"
    } else {
        "film"
    };
    let primary_query = match year.filter(|&y| y > 1900) {
        Some(y) => format!("{cleaned} {y} {kind_hint}"),
        None => format!("{cleaned} {kind_hint}"),
    };

    let mut hits = wiki_search_one(http, &primary_query).await;
    if hits.is_empty() {
        hits = wiki_search_one(http, &cleaned).await;
    }
    let best_title = hits
        .iter()
        .map(|h| (score_wiki_search_hit(h, &title_norm, year, is_series, is_anime), h))
        .filter(|(sc, _)| *sc > 15)
        .max_by_key(|(sc, _)| *sc)
        .and_then(|(_, h)| h["title"].as_str().map(str::to_string))?;

    let extract_url = format!(
        "https://en.wikipedia.org/w/api.php?action=query&prop=extracts&explaintext=1&exchars=14000&redirects=1&titles={}&format=json&utf8=1",
        enc(&best_title)
    );
    let resp = http
        .get(&extract_url)
        .header("User-Agent", UA)
        .timeout(Duration::from_secs(9))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: Value = resp.json().await.ok()?;
    let pages = val["query"]["pages"].as_object()?;
    for page in pages.values() {
        let resolved_title = page["title"].as_str().unwrap_or(&best_title).trim().to_string();
        let extract = page["extract"].as_str().unwrap_or("").trim().to_string();
        if extract.is_empty() || extract.contains("may refer to:\n") {
            continue;
        }
        return Some((resolved_title, extract));
    }
    None
}

/// Normalized evidence inputs consumed by [`synthesize_briefing`].
#[derive(Clone, Debug, Default)]
pub struct LensInput {
    pub kind: String,
    pub title: String,
    #[cfg_attr(not(test), allow(dead_code))]
    pub original_title: String,
    pub year: Option<i64>,
    pub overview: String,
    pub genres: Vec<String>,
    pub keywords: Vec<String>,
    pub countries: Vec<String>,
    pub companies: Vec<String>,
    pub networks: Vec<String>,
    pub runtime_mins: Option<i64>,
    pub episode_count: Option<i64>,
    pub vote_average: Option<f64>,
    pub vote_count: Option<i64>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub is_anime: bool,
    pub anilist: Option<Value>,
    pub filler_pct: Option<f64>,
    pub filler_count: Option<i64>,
    pub wiki_title: Option<String>,
    pub wiki_extract: Option<String>,
}

fn contains_any(haystack: &str, needles: &[&'static str]) -> Option<&'static str> {
    needles.iter().copied().find(|&n| haystack.contains(n))
}

fn contains_word_any(haystack: &str, needles: &[&'static str]) -> Option<&'static str> {
    for &n in needles {
        if n.contains(' ') {
            if haystack.contains(n) {
                return Some(n);
            }
            continue;
        }
        let bytes = haystack.as_bytes();
        let nb = n.as_bytes();
        let mut start = 0usize;
        while let Some(pos) = haystack[start..].find(n) {
            let abs = start + pos;
            let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
            let right_idx = abs + nb.len();
            let right_ok = right_idx >= bytes.len() || !bytes[right_idx].is_ascii_alphanumeric();
            if left_ok && right_ok {
                return Some(n);
            }
            start = abs + 1;
        }
    }
    None
}

fn extract_evidence_sentence(text: &str, terms: &[&str]) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    for para in text.split('\n') {
        let p = para.trim();
        if p.len() < 20 {
            continue;
        }
        for sent in p.split(". ") {
            let sl = sent.to_lowercase();
            if terms.iter().any(|t| sl.contains(t)) {
                let clean = sent.trim().trim_end_matches('.');
                if clean.len() > 220 {
                    let cut = clean
                        .char_indices()
                        .take_while(|(idx, _)| *idx <= 217)
                        .last()
                        .map(|(idx, ch)| idx + ch.len_utf8())
                        .unwrap_or(217);
                    return format!("{}...", &clean[..cut]);
                }
                return format!("{clean}.");
            }
        }
    }
    String::new()
}

fn push_signal(
    signals: &mut Vec<Value>,
    label: &str,
    category: &str,
    stance: &str,
    severity: &str,
    what: &str,
    why: &str,
    evidence: String,
) {
    if signals.iter().any(|s| s["label"].as_str() == Some(label)) {
        return;
    }
    signals.push(json!({
        "label": label,
        "category": category,
        "stance": stance,
        "severity": severity,
        "what": what,
        "why": why,
        "evidence": evidence,
    }));
}

/// Tier 1 deterministic, non-partisan media-literacy analyzer.
/// Evaluates 7 evidence vectors while rigorously distinguishing critique/satire/deconstruction
/// (`"critical_examination"`) from uncritical persuasion/liaison/commercial conditioning.
pub fn synthesize_briefing(inp: &LensInput) -> Value {
    let al = inp.anilist.as_ref().filter(|v| !v.is_null());
    let al_desc = al.and_then(|v| v["description"].as_str()).unwrap_or("");
    let al_studio = al.and_then(|v| v["studio"].as_str()).unwrap_or("");
    let al_studios: Vec<String> = al
        .and_then(|v| v["studios"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(str::to_string))
        .collect();
    let prestige_studio = al
        .and_then(|v| v["prestigeStudio"].as_bool())
        .unwrap_or_else(|| al_studios.iter().any(|s| is_prestige_studio(s)));
    let demographic = al.and_then(|v| v["demographic"].as_str()).unwrap_or("");
    let source_mat = al.and_then(|v| v["sourceMat"].as_str()).unwrap_or("");
    let is_adult = al.and_then(|v| v["isAdult"].as_bool()).unwrap_or(false);
    let al_score = al.and_then(|v| v["meanScore"].as_i64()).unwrap_or(0);
    let al_genres: Vec<String> = al
        .and_then(|v| v["genres"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(str::to_string))
        .collect();
    let al_tags: Vec<(String, i64)> = al
        .and_then(|v| v["tags"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|x| {
            let name = x["name"].as_str()?.trim().to_string();
            let rank = x["rank"].as_i64().unwrap_or(50);
            Some((name, rank))
        })
        .collect();

    let mut all_genres: Vec<String> = inp.genres.clone();
    for g in &al_genres {
        if !all_genres.iter().any(|x| x.eq_ignore_ascii_case(g)) {
            all_genres.push(g.clone());
        }
    }
    let genres_low: Vec<String> = all_genres.iter().map(|g| g.to_lowercase()).collect();
    let keywords_low: Vec<String> = inp.keywords.iter().map(|k| k.to_lowercase()).collect();
    let tag_names_low: Vec<String> = al_tags.iter().map(|(t, _)| t.to_lowercase()).collect();

    let wiki_raw = inp.wiki_extract.as_deref().unwrap_or("");
    let wiki_low = wiki_raw.to_lowercase();
    let overview_low = inp.overview.to_lowercase();
    let al_desc_low = al_desc.to_lowercase();
    let title_low = inp.title.to_lowercase();
    let combined_text = format!(
        "{title_low}\n{overview_low}\n{al_desc_low}\n{wiki_low}\n{}\n{}",
        keywords_low.join(" "),
        tag_names_low.join(" ")
    );

    // Detect explicit critical/satirical/deconstructive framing across overview, Wikipedia, keywords, and AniList tags.
    let satire_critique_terms = [
        "satire",
        "satirical",
        "parody",
        "deconstruction",
        "deconstructs",
        "anti-war",
        "antiwar",
        "cautionary",
        "critique of",
        "critiques",
        "indictment of",
        "subverts",
        "subversion",
        "futility of war",
        "war crime",
        "war crimes",
        "dark comedy",
        "black comedy",
        "tragicomedy",
        "authoritarianism",
        "totalitarianism",
        "fascism",
        "militarism",
        "imperialism",
        "allegory",
        "existential",
        "philosophical",
        "tragedy",
        "bleak",
    ];
    let has_satire_keyword = keywords_low.iter().any(|k| {
        matches!(
            k.as_str(),
            "satire" | "anti war" | "anti-war" | "dystopia" | "propaganda" | "dark comedy" | "parody" | "deconstruction"
        )
    });
    let has_critical_tag = tag_names_low.iter().any(|t| {
        matches!(
            t.as_str(),
            "satire" | "philosophy" | "philosophical" | "psychological" | "tragedy" | "anti-hero" | "denpa" | "politics" | "conspiracy"
        )
    });
    let critical_phrase_hit = contains_any(&combined_text, &satire_critique_terms);
    let is_satire_or_critique = has_satire_keyword || has_critical_tag || critical_phrase_hit.is_some();

    let mut substance: i64 = 52;
    let mut brainrot: i64 = 12;
    let mut manipulation: i64 = 8;
    let mut signals: Vec<Value> = Vec::new();
    let mut insights: Vec<String> = Vec::new();
    let mut questions: Vec<String> = Vec::new();

    // --- Vector 1: Institutional / DoD / Pentagon / CIA / Military liaison & authority framing ---
    let liaison_terms = [
        "department of defense",
        "pentagon",
        "entertainment liaison",
        "military cooperation",
        "script approval",
        "loaned aircraft",
        "loaned equipment",
        "assisted by the u.s.",
        "cooperation with the u.s.",
        "ministry of defense",
        "military advisor",
        "recruitment",
        "cia cooperation",
        "central intelligence agency",
    ];
    let liaison_hit = contains_any(&wiki_low, &liaison_terms)
        .or_else(|| contains_any(&overview_low, &["department of defense", "pentagon", "cia"]));
    let has_liaison_context = liaison_hit.is_some()
        || (wiki_low.contains("u.s. navy") || wiki_low.contains("u.s. air force") || wiki_low.contains("u.s. army") || wiki_low.contains("marine corps"))
            && contains_any(&wiki_low, &["liaison", "cooperation", "provided", "loaned", "approval", "recruitment", "access"]).is_some();

    let authority_theme = genres_low.iter().any(|g| g.contains("war"))
        || contains_word_any(
            &combined_text,
            &["military", "special forces", "police", "espionage", "intelligence agency", "swat", "navy", "air force"],
        )
        .is_some();

    if has_liaison_context {
        let ev = extract_evidence_sentence(
            wiki_raw,
            &["department of defense", "pentagon", "liaison", "cooperation", "script", "loaned", "navy", "air force", "cia", "recruitment"],
        );
        if is_satire_or_critique {
            push_signal(
                &mut signals,
                "Military & Institutional Satire / Critique",
                "institutional_framing",
                "critical_examination",
                "low",
                "Depicts military institutions and state propaganda critically rather than as uncritical recruitment.",
                "Separates depiction of martial spectacle from endorsement by foregrounding irony, hubris, or human cost.",
                ev,
            );
            substance += 10;
            insights.push("Uses state and martial spectacle as an object of critique, inviting scrutiny of institutional conformity.".into());
            questions.push("How does the framing expose gaps between official institutional rhetoric and on-the-ground reality?".into());
        } else {
            push_signal(
                &mut signals,
                "Institutional / Defense Liaison Framing",
                "institutional_framing",
                "persuasion_risk",
                "high",
                "Evidence of military, defense, or intelligence liaison and production cooperation without satirical framing.",
                "Access to defense hardware or script consultation commonly trades critical scrutiny for heroic, recruitment-friendly portrayal.",
                if ev.is_empty() {
                    "Production context indicates defense/intelligence institutional alignment.".into()
                } else {
                    ev
                },
            );
            manipulation += 32;
            substance -= 6;
            insights.push("Illustrates how institutional cooperation shapes visual prestige, competence myths, and moral clarity.".into());
            questions.push("Which operational failures, civilian costs, or policy debates are omitted in exchange for institutional realism?".into());
        }
    } else if authority_theme {
        if is_satire_or_critique {
            push_signal(
                &mut signals,
                "Critical Examination of Armed Power",
                "institutional_framing",
                "critical_examination",
                "low",
                "Engages military, policing, or state-security themes through critique, tragedy, or deconstruction.",
                "Resists simple hero/villain binaries by examining institutional incentives and moral injury.",
                extract_evidence_sentence(wiki_raw, &["anti-war", "satire", "critique", "war", "militarism"]),
            );
            substance += 8;
        } else if genres_low.iter().any(|g| g == "action" || g.contains("war") || g == "crime") {
            push_signal(
                &mut signals,
                "Heroic Authority Framing",
                "authority_framing",
                "implicit_framing",
                "medium",
                "Centers tactical competence or state/police authority with limited structural counter-perspective.",
                "Procedural and action grammar naturally aligns viewer empathy with authorized force.",
                String::new(),
            );
            manipulation += 12;
            questions.push("Whose perspective is treated as the default moral baseline when force is exercised?".into());
        }
    }

    // --- Vector 2: Escapist wish-fulfillment / Ecchi / Harem / Overpowered Isekai brainrot conditioning ---
    let has_ecchi = genres_low.iter().any(|g| g == "ecchi")
        || tag_names_low.iter().any(|t| t == "ecchi" || t == "fanservice" || t == "nudity")
        || keywords_low.iter().any(|k| k == "ecchi" || k == "fanservice");
    let has_harem = tag_names_low.iter().any(|t| t.contains("harem"))
        || keywords_low.iter().any(|k| k.contains("harem"))
        || contains_word_any(&combined_text, &["harem", "reverse harem"]).is_some();
    let has_isekai = tag_names_low.iter().any(|t| t == "isekai" || t == "reincarnation")
        || keywords_low.iter().any(|k| k == "isekai")
        || contains_any(&combined_text, &["isekai", "reincarnated in another world", "transported to another world", "another world"]).is_some();
    let has_op_wish = contains_any(
        &combined_text,
        &["overpowered", "cheat skill", "cheat ability", "demon lord", "level up", "status window", "power fantasy"],
    )
    .is_some();

    let brainrot_hits = [is_adult, has_ecchi, has_harem, has_isekai, has_op_wish]
        .into_iter()
        .filter(|&x| x)
        .count();

    if brainrot_hits > 0 {
        let mut tropes: Vec<&str> = Vec::new();
        if is_adult { tropes.push("adult/explicit"); }
        if has_ecchi { tropes.push("ecchi/fanservice"); }
        if has_harem { tropes.push("harem"); }
        if has_isekai { tropes.push("isekai/reincarnation"); }
        if has_op_wish { tropes.push("overpowered wish-fulfillment"); }
        let ev = format!("Matched escapist markers: {}.", tropes.join(", "));

        let straight_pandering = (has_ecchi && has_harem) || is_adult || brainrot_hits >= 3;
        if is_satire_or_critique && !straight_pandering {
            push_signal(
                &mut signals,
                "Genre Trope Deconstruction",
                "genre_deconstruction",
                "critical_examination",
                "low",
                "Uses escapist or isekai conventions only to subvert or psychologically examine them.",
                "Undermines effortless wish-fulfillment by exposing trauma, consequence, or social alienation.",
                ev,
            );
            substance += 10;
            brainrot += 6;
            insights.push("Subverts power-fantasy expectations to probe vulnerability, consequence, and escapist denial.".into());
        } else {
            let sev = if brainrot_hits >= 2 || is_adult { "high" } else { "medium" };
            push_signal(
                &mut signals,
                "Escapist Wish-Fulfillment Conditioning",
                "dopamine_conditioning",
                "commercial_incentive",
                sev,
                "Built around frictionless status elevation, fanservice, or harem/isekai fantasy loops.",
                "Optimizes short-term dopamine reward and parasocial validation over dramatic friction or character growth.",
                ev,
            );
            brainrot += ((brainrot_hits as i64) * 16).min(45) + if is_adult { 12 } else { 0 };
            substance -= ((brainrot_hits as i64) * 11).min(30);
            if source_mat == "Light Novel" {
                brainrot += 8;
                substance -= 5;
            }
            insights.push("Demonstrates how modern serialized escapism substitutes stat-sheet progression and instant admiration for real conflict.".into());
            questions.push("Do obstacles genuinely test the protagonist's worldview, or only exist to showcase effortless superiority?".into());
        }
    }

    // --- Vector 3: Commercial franchise prolongation / game-pipeline / heavy non-canon filler (>= 25%) ---
    if let Some(pct) = inp.filler_pct.filter(|&p| p >= 25.0) {
        let sev = if pct >= 40.0 { "high" } else { "medium" };
        let ev = match inp.filler_count {
            Some(cnt) if cnt > 0 => format!("{pct:.1}% non-canon filler ({cnt} filler episodes)."),
            _ => format!("{pct:.1}% non-canon filler."),
        };
        push_signal(
            &mut signals,
            "Heavy Non-Canon Filler Prolongation",
            "franchise_pacing",
            "commercial_incentive",
            sev,
            "Substantial share of episodes are non-canon padding inserted to preserve broadcast continuity.",
            "Broadcast-slot retention dilutes narrative tension and encourages repetitive low-stakes arcs.",
            ev,
        );
        brainrot += if pct >= 40.0 { 24 } else { 15 };
        manipulation += 5;
        substance -= 8;
        questions.push("Which arcs advance the core thematic thesis versus merely stalling for broadcast runway?".into());
    }

    let is_game_or_merch_pipeline = matches!(source_mat, "Video Game" | "Card Game" | "Multimedia Project" | "Game")
        || keywords_low.iter().any(|k| k.contains("video game") || k.contains("toy line") || k.contains("merchandise"))
        || contains_any(&wiki_low, &["toy line", "merchandising", "promotional anime", "tie-in"]).is_some();
    if is_game_or_merch_pipeline && inp.vote_average.unwrap_or(0.0) < 7.4 && al_score < 76 {
        push_signal(
            &mut signals,
            "Commercial Merchandise / IP Pipeline",
            "commercial_pipeline",
            "commercial_incentive",
            "medium",
            "Originates from a game, toy, or cross-media commercial IP pipeline.",
            "Story beats may be constrained by character-collectibility, brand safety, or release-window marketing.",
            if !source_mat.is_empty() {
                format!("Source material: {source_mat}.")
            } else {
                "Production linked to merchandising or cross-media tie-in cues.".into()
            },
        );
        brainrot += 12;
        substance -= 6;
    }

    // --- Vector 4: Psychological manipulation / cults / surveillance / social control case studies ---
    let psych_study_terms = [
        "cult",
        "brainwashing",
        "indoctrination",
        "surveillance",
        "panopticon",
        "gaslighting",
        "coercive control",
        "social engineering",
        "misinformation",
        "disinformation",
        "mass hysteria",
        "groupthink",
        "conspiracy",
        "class warfare",
        "oligarchy",
        "psychological manipulation",
        "narcissism",
        "power dynamics",
        "totalitarian",
        "authoritarian",
        "propaganda",
    ];
    if let Some(hit) = contains_any(&combined_text, &psych_study_terms) {
        let ev = extract_evidence_sentence(wiki_raw, &psych_study_terms);
        push_signal(
            &mut signals,
            "Human Nature & Social Control Case Study",
            "human_nature_study",
            "critical_examination",
            "low",
            "Examines mechanisms of psychological coercion, surveillance, propaganda, or institutional power.",
            "Studying manipulation on screen builds literacy around conformity, status anxiety, and manufactured consent.",
            if ev.is_empty() {
                format!("Thematic focus includes '{hit}'.")
            } else {
                ev
            },
        );
        substance += 14;
        insights.push("Foregrounds how status incentives, fear, and information asymmetry bend individual judgment inside groups.".into());
        questions.push("What psychological vulnerabilities or institutional rewards make characters complicit in the system shown?".into());
    }

    // --- Vector 5: Documented Wikipedia criticism, controversy, or historical debate ---
    let wiki_debate_terms = [
        "criticism",
        "controversy",
        "controversial",
        "criticized",
        "criticised",
        "historical accuracy",
        "historically inaccurate",
        "inaccuracies",
        "whitewashing",
        "revisionism",
        "backlash",
        "boycott",
        "censorship",
        "banned",
        "stereotypes",
        "stereotype",
        "orientalism",
    ];
    if !wiki_raw.is_empty() && contains_any(&wiki_low, &wiki_debate_terms).is_some() {
        let ev = extract_evidence_sentence(wiki_raw, &wiki_debate_terms);
        let censorship_against_critique = is_satire_or_critique
            && contains_any(&wiki_low, &["banned", "censored", "censorship"]).is_some()
            && contains_any(&wiki_low, &["whitewashing", "inaccuracies", "historically inaccurate", "stereotypes"]).is_none();

        if censorship_against_critique {
            push_signal(
                &mut signals,
                "Provocation & Censorship History",
                "reception_context",
                "critical_examination",
                "low",
                "Documented reception history includes backlash or censorship triggered by provocative themes.",
                "Indicates the work challenged prevailing taboos or orthodoxies rather than flattering them.",
                ev,
            );
            substance += 5;
        } else {
            let is_accuracy_or_prop = contains_any(
                &wiki_low,
                &["historical accuracy", "historically inaccurate", "inaccuracies", "revisionism", "whitewashing", "propaganda"],
            )
            .is_some();
            push_signal(
                &mut signals,
                "Documented Critical Controversy",
                "reception_context",
                if is_accuracy_or_prop { "persuasion_risk" } else { "implicit_framing" },
                "medium",
                "Wikipedia documentation notes notable controversy regarding representation, accuracy, or ideological framing.",
                "Public reception disputes often reveal whose experience was simplified or omitted in the narrative.",
                ev,
            );
            manipulation += if is_accuracy_or_prop { 16 } else { 11 };
            questions.push("Which real-world controversies or historical counter-accounts challenge the film's primary framing?".into());
        }
    }

    // --- Vector 6: Reality TV / tabloid / outrage-engineering formats ---
    let is_reality_tabloid = genres_low.iter().any(|g| g == "reality" || g == "talk")
        || keywords_low.iter().any(|k| k.contains("reality tv") || k.contains("dating show") || k.contains("tabloid"))
        || contains_any(
            &wiki_low,
            &["reality television", "scripted reality", "manufactured drama", "dating show", "tabloid"],
        )
        .is_some();
    if is_reality_tabloid {
        push_signal(
            &mut signals,
            "Attention & Outrage Engineering",
            "attention_engineering",
            "commercial_incentive",
            "high",
            "Structured around unscripted/semi-scripted interpersonal conflict, elimination, or tabloid spectacle.",
            "Selective editing, confessional framing, and status humiliation manufacture emotional arousal for retention.",
            "Format relies on reality/talk conflict mechanics.".into(),
        );
        brainrot += 32;
        manipulation += 18;
        substance -= 18;
        insights.push("Exposes how selective editing and artificial scarcity turn ordinary social insecurity into high-arousal spectacle.".into());
        questions.push("How might reaction shots, confessional timing, and producer prompts be constructing conflict that wasn't there?".into());
    }

    // --- Vector 7: Documentary / biopic epistemic hygiene reminders ---
    let is_doc_or_biopic = genres_low.iter().any(|g| g == "documentary" || g == "history")
        || keywords_low.iter().any(|k| matches!(k.as_str(), "biography" | "biopic" | "based on true story" | "true crime" | "docudrama"))
        || contains_any(&combined_text, &["documentary", "based on a true story", "docudrama", "biopic", "true crime"]).is_some();
    if is_doc_or_biopic {
        let is_true_crime_or_docudrama = contains_any(&combined_text, &["true crime", "docudrama"]).is_some();
        push_signal(
            &mut signals,
            "Non-Fiction / Biopic Epistemic Hygiene",
            "epistemic_hygiene",
            "implicit_framing",
            if is_true_crime_or_docudrama { "medium" } else { "low" },
            "Draws on real events or historical figures where selection, omission, and timeline compression shape conclusions.",
            "Even conscientious documentaries and biopics curate evidence into a dramatic arc rather than presenting raw primary records.",
            String::new(),
        );
        manipulation += if is_true_crime_or_docudrama { 12 } else { 6 };
        if genres_low.iter().any(|g| g == "documentary" || g == "history") && !is_true_crime_or_docudrama {
            substance += 10;
        }
        questions.push("What primary sources, dissenting witnesses, or timelines were compressed or left out of the narrative arc?".into());
    }

    // --- Craft, Prestige Studio, Demographic & Reception Signals ---
    if prestige_studio {
        substance += 12;
        brainrot -= 6;
        if !al_studio.is_empty() {
            insights.push(format!("Produced by {al_studio}, a studio noted for deliberate direction and visual storytelling."));
        }
    }
    if matches!(demographic, "Seinen" | "Josei") {
        substance += 10;
        brainrot -= 6;
        insights.push(format!("Targets a {demographic} readership/audience, typically allowing greater moral ambiguity and psychological nuance."));
    }
    if source_mat == "Original Anime" {
        substance += 6;
    }

    let va = inp.vote_average.unwrap_or(0.0);
    let vc = inp.vote_count.unwrap_or(0);
    if (va >= 7.8 && vc >= 500) || al_score >= 80 {
        substance += 14;
        brainrot -= 8;
    } else if (va >= 7.0 && vc >= 100) || al_score >= 73 {
        substance += 8;
        brainrot -= 4;
    } else if (va > 0.0 && va < 5.6 && vc >= 50) || (al_score > 0 && al_score < 60) {
        substance -= 10;
        brainrot += 12;
    }

    if genres_low.iter().any(|g| matches!(g.as_str(), "drama" | "history" | "mystery" | "crime" | "war" | "war & politics" | "sci-fi" | "sci-fi & fantasy")) {
        substance += 6;
    }
    if wiki_raw.len() >= 3000
        && contains_any(&wiki_low, &["themes", "acclaimed", "critically acclaimed", "academy award", "pulitzer", "palme d'or", "emmy"]).is_some()
    {
        substance += 8;
    }

    let substance = substance.clamp(0, 100);
    let brainrot = brainrot.clamp(0, 100);
    let manipulation = manipulation.clamp(0, 100);

    let manipulation_level = if manipulation >= 60 {
        "elevated"
    } else if manipulation >= 30 {
        "moderate"
    } else {
        "low"
    };

    let verdict = if brainrot >= 65 && substance < 45 {
        "High-Stimulus Escapism / Low Substance"
    } else if manipulation >= 40 && !is_satire_or_critique {
        "Watch With Framing Awareness"
    } else if substance >= 75 && is_satire_or_critique {
        "High-Substance Critique & Study"
    } else if substance >= 72 {
        "High-Substance Craft & Themes"
    } else if brainrot >= 48 {
        "Light Entertainment / Escapist Bias"
    } else if manipulation >= 28 {
        "Moderate Framing & Subtext"
    } else {
        "Balanced Narrative Watch"
    };

    // Ensure 2-4 sharp humanNatureValue insights
    if insights.len() < 2 {
        if genres_low.iter().any(|g| g == "drama" || g == "crime" || g == "mystery") {
            insights.push("Explores how private motives, loyalty, and self-deception collide under social or moral pressure.".into());
        }
        if genres_low.iter().any(|g| g.contains("sci-fi") || g.contains("fantasy")) {
            insights.push("Uses speculative distance to test how people rationalize power, scarcity, or belonging.".into());
        }
    }
    if insights.len() < 2 {
        insights.push("Reveals the gap between what characters claim drives their choices and the incentives they actually respond to.".into());
    }
    if insights.len() < 2 {
        insights.push("Invites tracking whose emotional perspective the camera privileges and whose remains off-screen.".into());
    }
    insights.truncate(4);

    // Ensure exactly 3 tailored analytical criticalQuestions
    let fallback_questions = [
        "Which characters' flaws are treated with sympathy versus framed as irredeemable, and why?".to_string(),
        "What commercial or genre expectations visibly shape the pacing, resolution, or tone?".to_string(),
        "If the story were retold from an antagonist or bystander's point of view, what hidden incentives would surface?".to_string(),
    ];
    for q in fallback_questions {
        if questions.len() >= 3 {
            break;
        }
        if !questions.contains(&q) {
            questions.push(q);
        }
    }
    questions.truncate(3);

    let summary = build_summary(inp, verdict, substance, brainrot, manipulation, &signals, al_studio, demographic);

    let wiki_url = inp
        .wiki_title
        .as_ref()
        .map(|t| format!("https://en.wikipedia.org/wiki/{}", t.replace(' ', "_")));

    json!({
        "title": inp.title,
        "kind": inp.kind,
        "year": inp.year,
        "verdict": verdict,
        "summary": summary,
        "substanceScore": substance,
        "brainrotRisk": brainrot,
        "manipulationRisk": manipulation,
        "manipulationLevel": manipulation_level,
        "humanNatureValue": insights,
        "framingSignals": signals,
        "criticalQuestions": questions,
        "productionContext": {
            "studio": al_studio,
            "studios": al_studios,
            "prestigeStudio": prestige_studio,
            "demographic": if demographic.is_empty() { Value::Null } else { json!(demographic) },
            "sourceMaterial": if source_mat.is_empty() { Value::Null } else { json!(source_mat) },
            "companies": inp.companies,
            "networks": inp.networks,
            "countries": inp.countries,
            "fillerPct": inp.filler_pct,
            "voteAverage": inp.vote_average,
            "anilistScore": if al_score > 0 { json!(al_score) } else { Value::Null },
            "runtimeMins": inp.runtime_mins,
            "episodeCount": inp.episode_count,
        },
        "sources": {
            "tmdb": !inp.overview.is_empty() || !inp.keywords.is_empty() || !inp.companies.is_empty(),
            "anilist": al.is_some(),
            "wikipediaTitle": inp.wiki_title,
            "wikipediaUrl": wiki_url,
            "filler": inp.filler_pct.is_some(),
        },
        "tier": "rust-evidence-v1",
        "analyzedAt": now_ms(),
    })
}

fn build_summary(
    inp: &LensInput,
    verdict: &str,
    substance: i64,
    brainrot: i64,
    manipulation: i64,
    signals: &[Value],
    al_studio: &str,
    demographic: &str,
) -> String {
    let mut parts = vec![format!(
        "{} scores {}/100 for thematic substance, {}/100 for dopamine/brainrot risk, and {}/100 for framing/manipulation risk ({}).",
        inp.title, substance, brainrot, manipulation, verdict
    )];
    if !al_studio.is_empty() || !demographic.is_empty() {
        let mut meta_bits = Vec::new();
        if !al_studio.is_empty() {
            meta_bits.push(format!("studio {al_studio}"));
        }
        if !demographic.is_empty() {
            meta_bits.push(format!("{demographic} demographic"));
        }
        parts.push(format!("Anime metadata notes {}.", meta_bits.join(", ")));
    }
    if let Some(first) = signals.first() {
        if let (Some(lbl), Some(what)) = (first["label"].as_str(), first["what"].as_str()) {
            parts.push(format!("Primary signal — {lbl}: {what}"));
        }
    }
    parts.join(" ")
}

fn strip_code_fences(raw: &str) -> &str {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix("```json").or_else(|| t.strip_prefix("```")) {
        if let Some(inner) = rest.strip_suffix("```") {
            return inner.trim();
        }
        return rest.trim();
    }
    t
}

fn merge_llm_enrichment(baseline: &Value, llm_json: &Value) -> Option<Value> {
    if !llm_json.is_object() {
        return None;
    }
    let mut out = baseline.clone();
    let mut changed = false;

    if let Some(v) = llm_json["verdict"].as_str().map(str::trim).filter(|s| !s.is_empty() && s.len() <= 90) {
        out["verdict"] = json!(v);
        changed = true;
    }
    if let Some(s) = llm_json["summary"].as_str().map(str::trim).filter(|s| s.len() >= 20 && s.len() <= 1000) {
        out["summary"] = json!(s);
        changed = true;
    }
    if let Some(arr) = llm_json["humanNatureValue"].as_array() {
        let clean: Vec<String> = arr
            .iter()
            .filter_map(|x| x.as_str().map(str::trim).filter(|s| s.len() >= 10).map(str::to_string))
            .take(4)
            .collect();
        if clean.len() >= 2 {
            out["humanNatureValue"] = json!(clean);
            changed = true;
        }
    }
    if let Some(arr) = llm_json["criticalQuestions"].as_array() {
        let clean: Vec<String> = arr
            .iter()
            .filter_map(|x| x.as_str().map(str::trim).filter(|s| s.len() >= 10).map(str::to_string))
            .take(3)
            .collect();
        if clean.len() == 3 {
            out["criticalQuestions"] = json!(clean);
            changed = true;
        }
    }
    if let Some(arr) = llm_json["framingSignals"].as_array() {
        let mut merged = out["framingSignals"].as_array().cloned().unwrap_or_default();
        for item in arr {
            let Some(label) = item["label"].as_str().map(str::trim).filter(|s| !s.is_empty()) else { continue };
            let Some(stance) = item["stance"].as_str().filter(|s| {
                matches!(*s, "critical_examination" | "persuasion_risk" | "implicit_framing" | "commercial_incentive")
            }) else { continue };
            let severity = item["severity"].as_str().filter(|s| matches!(*s, "low" | "medium" | "high")).unwrap_or("medium");
            let what = item["what"].as_str().map(str::trim).unwrap_or("");
            let why = item["why"].as_str().map(str::trim).unwrap_or("");
            if what.is_empty() || why.is_empty() {
                continue;
            }
            if merged.len() < 8 && !merged.iter().any(|m| m["label"].as_str() == Some(label)) {
                merged.push(json!({
                    "label": label,
                    "category": item["category"].as_str().unwrap_or("subtext"),
                    "stance": stance,
                    "severity": severity,
                    "what": what,
                    "why": why,
                    "evidence": item["evidence"].as_str().unwrap_or(""),
                }));
                changed = true;
            }
        }
        out["framingSignals"] = Value::Array(merged);
    }

    let apply_delta = |base_key: &str, delta_key: &str, target: &mut Value| {
        if let Some(d) = llm_json[delta_key].as_i64() {
            let clamped_d = d.clamp(-12, 12);
            let cur = target[base_key].as_i64().unwrap_or(50);
            target[base_key] = json!((cur + clamped_d).clamp(0, 100));
        }
    };
    apply_delta("substanceScore", "substanceDelta", &mut out);
    apply_delta("brainrotRisk", "brainrotDelta", &mut out);
    apply_delta("manipulationRisk", "manipulationDelta", &mut out);
    let manip = out["manipulationRisk"].as_i64().unwrap_or(0);
    out["manipulationLevel"] = json!(if manip >= 60 { "elevated" } else if manip >= 30 { "moderate" } else { "low" });

    if !changed {
        return None;
    }
    out["tier"] = json!("rust-evidence-v1+llm");
    Some(out)
}

/// Optional Tier 2 LLM enrichment using OpenAI/Ollama (`llmEndpoint` + `llmModel`) or
/// Gemini Flash (`geminiKey`). Gracefully falls back to `None` on any error or invalid JSON.
async fn try_llm_enrich(app: &Arc<App>, inp: &LensInput, baseline: &Value) -> Option<Value> {
    let endpoint = app.cfg.str("llmEndpoint");
    let endpoint = endpoint.trim();
    let gemini_key = app.cfg.str("geminiKey");
    let gemini_key = gemini_key.trim();
    if endpoint.is_empty() && gemini_key.is_empty() {
        return None;
    }

    let model_cfg = app.cfg.str("llmModel");
    let model = if model_cfg.trim().is_empty() {
        "llama3.1:8b"
    } else {
        model_cfg.trim()
    };

    let wiki_excerpt: String = inp.wiki_extract.as_deref().unwrap_or("").chars().take(3500).collect();
    let prompt = format!(
        concat!(
            "You are a non-partisan critical media literacy analyst. ",
            "Distinguish satire/critique/deconstruction ('critical_examination') from uncritical persuasion ('persuasion_risk', 'implicit_framing', 'commercial_incentive'). ",
            "Return ONLY valid JSON with optional keys: ",
            "verdict (string), summary (string), humanNatureValue (2-4 strings), criticalQuestions (3 strings), ",
            "framingSignals (array of {{label, category, stance, severity, what, why, evidence}}), ",
            "substanceDelta (-12..12), brainrotDelta (-12..12), manipulationDelta (-12..12).\n\n",
            "Title: {} ({:?})\nGenres: {:?}\nKeywords: {:?}\nOverview: {}\nWikipedia excerpt: {}\nBaseline JSON: {}"
        ),
        inp.title, inp.year, inp.genres, inp.keywords, inp.overview, wiki_excerpt, baseline
    );

    let raw_text = if !endpoint.is_empty() {
        let url = if endpoint.ends_with("/chat/completions") {
            endpoint.to_string()
        } else if endpoint.ends_with("/v1") || endpoint.ends_with("/v1/") {
            format!("{}/chat/completions", endpoint.trim_end_matches('/'))
        } else {
            format!("{}/v1/chat/completions", endpoint.trim_end_matches('/'))
        };
        let body = json!({
            "model": model,
            "temperature": 0.2,
            "response_format": { "type": "json_object" },
            "messages": [
                { "role": "system", "content": "Output valid JSON only." },
                { "role": "user", "content": prompt }
            ]
        });
        let mut req = app
            .http
            .post(&url)
            .header("User-Agent", UA)
            .timeout(Duration::from_secs(20))
            .json(&body);
        let api_key = app.cfg.str("llmApiKey");
        if !api_key.trim().is_empty() {
            req = req.bearer_auth(api_key.trim());
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let val: Value = resp.json().await.ok()?;
        val["choices"][0]["message"]["content"].as_str()?.to_string()
    } else {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent?key={}",
            enc(gemini_key)
        );
        let body = json!({
            "contents": [{ "parts": [{ "text": prompt }] }],
            "generationConfig": {
                "responseMimeType": "application/json",
                "temperature": 0.2
            }
        });
        let resp = app
            .http
            .post(&url)
            .header("User-Agent", UA)
            .timeout(Duration::from_secs(20))
            .json(&body)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let val: Value = resp.json().await.ok()?;
        val["candidates"][0]["content"]["parts"][0]["text"].as_str()?.to_string()
    };

    let parsed: Value = serde_json::from_str(strip_code_fences(&raw_text)).ok()?;
    merge_llm_enrichment(baseline, &parsed)
}

fn parse_tmdb_keywords(tmdb_doc: &Value, is_series: bool) -> Vec<String> {
    let arr = if is_series {
        tmdb_doc["keywords"]["results"].as_array()
    } else {
        tmdb_doc["keywords"]["keywords"].as_array()
    };
    arr.into_iter()
        .flatten()
        .filter_map(|k| k["name"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string))
        .collect()
}

/// Full Mind Lens orchestrator: resolves catalog/meta item, fetches TMDB + AniList + Wikipedia + Filler
/// in parallel, synthesizes Tier 1 briefing, optionally enriches via Tier 2 LLM, and persists to `LensCache`.
pub async fn analyze(app: &Arc<App>, kind: &str, id: &str, force: bool) -> Result<Value, String> {
    let (is_series, cat_kind, tmdb_mt) = match kind.trim().to_ascii_lowercase().as_str() {
        "m" | "movie" | "movies" => (false, "m", "movie"),
        "s" | "tv" | "series" => (true, "s", "tv"),
        other => return Err(format!("invalid media kind: {other}")),
    };

    let cat = app.catalog();
    let (item, tmdb_override) = if let Some(tid) = id.strip_prefix("tmdb:") {
        (cat.by_tmdb(tmdb_mt, tid).cloned(), Some(tid.to_string()))
    } else if let Ok(num_id) = id.parse::<i64>() {
        let found = if is_series {
            cat.series_item(num_id).cloned()
        } else {
            cat.movie(num_id).cloned()
        };
        if found.is_some() {
            (found, None)
        } else if let Some(by_t) = cat.by_tmdb(tmdb_mt, id).cloned() {
            (Some(by_t), None)
        } else {
            return Err(format!("item not found: {kind}:{id}"));
        }
    } else {
        return Err(format!("invalid id: {id}"));
    };

    let cache_key = item
        .as_ref()
        .map(|it| format!("{cat_kind}:{}", it.id))
        .unwrap_or_else(|| format!("{cat_kind}:{id}"));

    if !force {
        if let Some(cached) = app.lens.cached_lens(&cache_key) {
            return Ok(cached);
        }
    }

    if force {
        return run_analysis_inner(app, &cat, item, tmdb_override, cat_kind, tmdb_mt, id, &cache_key).await;
    }

    let cell = {
        let mut g = app.lens.lens_inflight.lock().await;
        g.entry(cache_key.clone())
            .or_insert_with(|| Arc::new(OnceCell::new()))
            .clone()
    };
    let res = cell
        .get_or_init(|| run_analysis_inner(app, &cat, item, tmdb_override, cat_kind, tmdb_mt, id, &cache_key))
        .await
        .clone();
    {
        let mut g = app.lens.lens_inflight.lock().await;
        if g.get(&cache_key).map_or(false, |cur| Arc::ptr_eq(cur, &cell)) {
            g.remove(&cache_key);
        }
    }
    res
}

async fn run_analysis_inner(
    app: &Arc<App>,
    cat: &Arc<crate::catalog::Catalog>,
    item: Option<crate::catalog::Item>,
    tmdb_override: Option<String>,
    cat_kind: &str,
    tmdb_mt: &str,
    id: &str,
    cache_key: &str,
) -> Result<Value, String> {
    let (is_anime, meta_opt) = {
        let db = app.meta.read().unwrap();
        let ia = item
            .as_ref()
            .is_some_and(|it| crate::anime::is_anime_item_with(cat, &db, it));
        let tmdb_lookup = item
            .as_ref()
            .and_then(|it| it.tmdb.as_deref())
            .or(tmdb_override.as_deref());
        let m = tmdb_lookup
            .and_then(|t| db.get(&format!("{tmdb_mt}:{t}")))
            .filter(|m| !m.missing)
            .cloned();
        (ia, m)
    };

    let tmdb_id = item
        .as_ref()
        .and_then(|it| it.tmdb.clone())
        .or(tmdb_override)
        .or_else(|| meta_opt.as_ref().filter(|m| m.t > 0).map(|m| m.t.to_string()));

    let base_title = item
        .as_ref()
        .map(|it| it.title.clone())
        .unwrap_or_else(|| format!("TMDB {}", tmdb_id.as_deref().unwrap_or(id)));
    let base_year = item
        .as_ref()
        .and_then(|it| it.year.map(|y| y as i64))
        .or_else(|| meta_opt.as_ref().map(|m| m.year() as i64).filter(|&y| y > 0));

    let is_anime_meta = is_anime
        || meta_opt
            .as_ref()
            .is_some_and(|m| m.g.contains(&16) && (m.l == "ja" || m.oc.iter().any(|c| c == "JP")));

    let is_series = cat_kind == "s";
    let tmdb_fut = async {
        match tmdb_id.as_deref().filter(|_| app.tmdb.enabled()) {
            Some(tid) => {
                app.tmdb
                    .get(
                        format!("/{tmdb_mt}/{tid}"),
                        [("append_to_response", "keywords".to_string())],
                        crate::tmdb::TTL_D,
                    )
                    .await
            }
            None => None,
        }
    };
    let al_fut = async {
        if is_anime_meta {
            ensure_anilist(app, &base_title, base_year).await
        } else {
            None
        }
    };
    let wiki_fut = fetch_wikipedia_context(&app.http, &base_title, base_year, is_series, is_anime_meta);
    let filler_fut = async {
        if is_series && is_anime_meta {
            match crate::filler::cached_lookup(app, &base_title) {
                Some(f) => Some(f),
                None => crate::filler::lookup_show(app, &base_title).await,
            }
        } else {
            None
        }
    };

    let (tmdb_doc, anilist_doc, wiki_ctx, filler_doc) =
        tokio::join!(tmdb_fut, al_fut, wiki_fut, filler_fut);

    let td = tmdb_doc.as_deref();
    let title = td
        .and_then(|d| {
            let k = if is_series { "name" } else { "title" };
            d[k].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string)
        })
        .unwrap_or(base_title);

    let year = base_year.or_else(|| {
        td.and_then(|d| {
            let k = if is_series { "first_air_date" } else { "release_date" };
            d[k].as_str()?.get(0..4)?.parse::<i64>().ok()
        })
    });

    let overview = td
        .and_then(|d| d["overview"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string))
        .or_else(|| meta_opt.as_ref().map(|m| m.ov.clone()).filter(|x| !x.is_empty()))
        .or_else(|| item.as_ref().map(|it| it.plot.clone()).filter(|x| !x.is_empty()))
        .unwrap_or_default();

    let mut genres: Vec<String> = td
        .and_then(|d| d["genres"].as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|g| g["name"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if genres.is_empty() {
        if let Some(m) = &meta_opt {
            for &gid in &m.g {
                if let Some(gn) = genre_name(is_series, gid) {
                    genres.push(gn.to_string());
                }
            }
        }
    }
    if genres.is_empty() {
        if let Some(it) = &item {
            for g in it.genre.split([',', '/']).map(str::trim).filter(|x| !x.is_empty()) {
                genres.push(g.to_string());
            }
        }
    }

    let keywords = td.map(|d| parse_tmdb_keywords(d, is_series)).unwrap_or_default();
    let countries: Vec<String> = td
        .and_then(|d| d["origin_country"].as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .filter(|v: &Vec<String>| !v.is_empty())
        .or_else(|| meta_opt.as_ref().map(|m| m.oc.clone()).filter(|v| !v.is_empty()))
        .unwrap_or_default();

    let companies: Vec<String> = td
        .and_then(|d| d["production_companies"].as_array())
        .map(|a| a.iter().filter_map(|c| c["name"].as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let networks: Vec<String> = td
        .and_then(|d| d["networks"].as_array())
        .map(|a| a.iter().filter_map(|n| n["name"].as_str().map(str::to_string)).collect())
        .unwrap_or_default();

    let runtime_mins = td
        .and_then(|d| {
            if is_series {
                d["episode_run_time"].as_array()?.first()?.as_i64()
            } else {
                d["runtime"].as_i64()
            }
        })
        .filter(|&r| r > 0)
        .or_else(|| meta_opt.as_ref().map(|m| m.rt).filter(|&r| r > 0));
    let episode_count = td
        .and_then(|d| d["number_of_episodes"].as_i64())
        .or_else(|| anilist_doc.as_ref().and_then(|a| a["episodes"].as_i64()))
        .or_else(|| filler_doc.as_ref().map(|f| f.total).filter(|&t| t > 0));

    let vote_average = td
        .and_then(|d| d["vote_average"].as_f64())
        .filter(|&v| v > 0.0)
        .or_else(|| meta_opt.as_ref().map(|m| m.va).filter(|&v| v > 0.0))
        .or_else(|| item.as_ref().map(|it| it.rating).filter(|&v| v > 0.0));
    let vote_count = td
        .and_then(|d| d["vote_count"].as_i64())
        .filter(|&v| v > 0)
        .or_else(|| meta_opt.as_ref().map(|m| m.vc).filter(|&v| v > 0));

    let inp = LensInput {
        kind: cat_kind.to_string(),
        title,
        original_title: meta_opt.as_ref().map(|m| m.ot.clone()).unwrap_or_default(),
        year,
        overview,
        genres,
        keywords,
        countries,
        companies,
        networks,
        runtime_mins,
        episode_count,
        vote_average,
        vote_count,
        is_anime: is_anime_meta,
        anilist: anilist_doc,
        filler_pct: filler_doc.as_ref().map(|f| f.filler_pct()).filter(|&p| p > 0.0),
        filler_count: filler_doc.as_ref().map(|f| f.filler_count()).filter(|&c| c > 0),
        wiki_title: wiki_ctx.as_ref().map(|(t, _)| t.clone()),
        wiki_extract: wiki_ctx.map(|(_, e)| e),
    };

    let mut briefing = synthesize_briefing(&inp);
    if let Some(enriched) = try_llm_enrich(app, &inp, &briefing).await {
        briefing = enriched;
    }
    app.lens.put_lens(cache_key, briefing.clone());
    Ok(briefing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_high_substance_critique_from_shallow_brainrot_and_dod_ties() {
        // 1. High-substance military/propaganda satire & anime critique
        let satire_inp = LensInput {
            kind: "m".into(),
            title: "Starship Satire".into(),
            year: Some(1997),
            overview: "A futuristic war satire and critique of militarism, authoritarianism, and state propaganda.".into(),
            genres: vec!["Sci-Fi".into(), "War".into(), "Action".into()],
            keywords: vec!["satire".into(), "anti-war".into(), "propaganda".into(), "dystopia".into()],
            vote_average: Some(7.9),
            vote_count: Some(4200),
            wiki_title: Some("Starship Satire (film)".into()),
            wiki_extract: Some(
                "Critics initially misread the film before recognizing it as a biting satire of fascism, \
                 authoritarianism, and U.S. military recruitment propaganda. The film deconstructs war \
                 enthusiasm and was critically acclaimed for its dark comedy and allegorical themes."
                    .into(),
            ),
            ..Default::default()
        };
        let satire_out = synthesize_briefing(&satire_inp);
        let satire_sub = satire_out["substanceScore"].as_i64().unwrap();
        let satire_rot = satire_out["brainrotRisk"].as_i64().unwrap();
        let satire_man = satire_out["manipulationRisk"].as_i64().unwrap();
        let satire_sigs = satire_out["framingSignals"].as_array().unwrap();
        assert!(satire_sub >= 78, "satire should have high substance, got {satire_sub}");
        assert!(satire_rot <= 20, "satire should have low brainrot, got {satire_rot}");
        assert!(satire_man <= 20, "satire should not trigger persuasion penalty, got {satire_man}");
        assert_eq!(satire_out["manipulationLevel"].as_str(), Some("low"));
        assert!(satire_sigs.iter().any(|s| s["stance"] == "critical_examination"));
        assert!(!satire_sigs.iter().any(|s| s["stance"] == "persuasion_risk"));

        // 2. Shallow escapist brainrot anime (Ecchi + Harem + OP Isekai Light Novel)
        let brainrot_inp = LensInput {
            kind: "s".into(),
            title: "Reincarnated With My Overpowered Cheat Skill Harem".into(),
            year: Some(2024),
            overview: "A boy is transported to another world with an overpowered cheat ability and builds a harem.".into(),
            genres: vec!["Animation".into(), "Fantasy".into(), "Comedy".into()],
            is_anime: true,
            vote_average: Some(5.3),
            vote_count: Some(120),
            anilist: Some(json!({
                "studio": "Generic Studio",
                "studios": ["Generic Studio"],
                "prestigeStudio": false,
                "demographic": "Shounen",
                "sourceMat": "Light Novel",
                "meanScore": 56,
                "isAdult": false,
                "genres": ["Ecchi", "Fantasy"],
                "tags": [
                    { "name": "Isekai", "rank": 92, "category": "Theme" },
                    { "name": "Harem", "rank": 88, "category": "Theme" },
                    { "name": "Ecchi", "rank": 85, "category": "Theme" }
                ]
            })),
            ..Default::default()
        };
        let rot_out = synthesize_briefing(&brainrot_inp);
        let rot_sub = rot_out["substanceScore"].as_i64().unwrap();
        let rot_risk = rot_out["brainrotRisk"].as_i64().unwrap();
        let rot_sigs = rot_out["framingSignals"].as_array().unwrap();
        assert!(rot_sub <= 25, "shallow OP harem isekai should score low substance, got {rot_sub}");
        assert!(rot_risk >= 65, "shallow OP harem isekai should score high brainrot, got {rot_risk}");
        assert!(rot_sigs.iter().any(|s| s["stance"] == "commercial_incentive"));

        // 3. DoD-tied military action film without critical/satirical framing
        let dod_inp = LensInput {
            kind: "m".into(),
            title: "Sky Valor".into(),
            year: Some(2022),
            overview: "Elite fighter pilots train for a daring mission in hostile airspace.".into(),
            genres: vec!["Action".into(), "Drama".into()],
            vote_average: Some(7.4),
            vote_count: Some(3000),
            wiki_title: Some("Sky Valor (film)".into()),
            wiki_extract: Some(
                "The production received extensive cooperation from the Department of Defense and \
                 the U.S. Navy entertainment liaison office, which provided script approval and \
                 loaned aircraft carriers in exchange for heroic portrayal. Some reviewers noted \
                 historical inaccuracies and recruitment framing."
                    .into(),
            ),
            ..Default::default()
        };
        let dod_out = synthesize_briefing(&dod_inp);
        let dod_man = dod_out["manipulationRisk"].as_i64().unwrap();
        let dod_sigs = dod_out["framingSignals"].as_array().unwrap();
        assert!(dod_man >= 40, "DoD liaison film should flag elevated/moderate manipulationRisk, got {dod_man}");
        assert_ne!(dod_out["manipulationLevel"].as_str(), Some("low"));
        assert!(
            dod_sigs.iter().any(|s| s["stance"] == "persuasion_risk" && s["category"] == "institutional_framing"),
            "expected institutional_framing persuasion_risk signal"
        );
        assert_eq!(dod_out["criticalQuestions"].as_array().map(|a| a.len()), Some(3));
        assert!(dod_out["humanNatureValue"].as_array().is_some_and(|a| (2..=4).contains(&a.len())));
    }

    #[test]
    fn lens_cache_persists_stats_and_negative_anilist_markers() {
        let dir = std::env::temp_dir().join(format!("tv_rs_lens_test_{}", now_ms()));
        let cache = LensCache::new(&dir);
        cache.put_lens("m:1", json!({ "substanceScore": 82, "brainrotRisk": 10, "manipulationRisk": 12, "verdict": "High" }));
        cache.put_lens("m:2", json!({ "substanceScore": 45, "brainrotRisk": 55, "manipulationRisk": 18, "verdict": "Light" }));
        cache.put_anilist("Vinland Saga", json!({ "studio": "Wit Studio", "prestigeStudio": true }));
        cache.put_anilist("Nonexistent Anime", Value::Null);

        assert!(cache.cached_anilist("Vinland Saga").is_some());
        assert!(cache.cached_anilist("Nonexistent Anime").is_none());
        assert_eq!(cache.cached_anilist_raw("Nonexistent Anime"), Some(Value::Null));

        let stats = cache.stats();
        assert_eq!(stats["analyzedCount"], 2);
        assert_eq!(stats["highSubstanceCount"], 1);
        assert_eq!(stats["anilistEnrichedCount"], 1);

        let reloaded = LensCache::new(&dir);
        assert_eq!(reloaded.stats(), stats);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
