//! Daily Autonomous Platform Health, Log Audit, Cleanup & Idle Enrichment Loop.
//!
//! Performs periodic log auditing (`server-rs.log`), Whisper GPU readiness checks,
//! temporary file cleanup, cache footprint accounting, and strict zero-IPTV idle
//! enrichment via AniList and Mind Lens (`app.lens`).

use crate::anime::is_anime_item_with;
use crate::app::App;
use crate::util::now_ms;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

const REPORT_FILE: &str = "daily-health.json";
const LOG_TAIL_LINES: usize = 1500;
const LOG_TAIL_MAX_BYTES: u64 = 1024 * 1024; // 1 MiB tail cap for fast log scans
const BOOT_DELAY_SECS: u64 = 120;
const CATCHUP_AGE_MS: i64 = 20 * 3_600_000;
const DAILY_INTERVAL_SECS: u64 = 24 * 3600;
const ANILIST_IDLE_BATCH: usize = 10;
const LENS_IDLE_BATCH: usize = 6;
const IDLE_PACING_MS: u64 = 1200;

static DAILY_RUNNING: AtomicBool = AtomicBool::new(false);

struct RunningGuard;

impl Drop for RunningGuard {
    fn drop(&mut self) {
        DAILY_RUNNING.store(false, SeqCst);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyReport {
    pub status: String,
    pub reason: String,
    pub last_run_at: i64,
    pub duration_ms: i64,
    pub catalog: Value,
    pub whisper: Value,
    pub enrichment: Value,
    pub log_health: Value,
    pub hygiene: Value,
    pub recommendations: Vec<Value>,
}

/// Load the latest persisted `daily-health.json` report, or return a pending placeholder.
pub fn latest_report(data_dir: &Path) -> Value {
    let path = data_dir.join(REPORT_FILE);
    if let Ok(bytes) = std::fs::read(&path) {
        if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
            if v.is_object() {
                return v;
            }
        }
    }
    json!({
        "neverRun": true,
        "status": "pending",
        "recommendations": []
    })
}

/// Audit the last ~1500 lines of log output for slot 509s, stream stalls, errors,
/// Whisper failures, scene detections, and intro matches.
pub fn parse_log_health(log_text: &str) -> Value {
    let all_lines: Vec<&str> = log_text.lines().collect();
    let start = all_lines.len().saturating_sub(LOG_TAIL_LINES);
    let mut tail = &all_lines[start..];
    if let Some(boot_idx) = tail
        .iter()
        .rposition(|l| l.contains("TV running at http://") || l.contains("Phosphor running at http://"))
    {
        tail = &tail[boot_idx..];
    }

    let mut slot_509_count: u64 = 0;
    let mut cdn_refresh_count: u64 = 0;
    let mut stall_count: u64 = 0;
    let mut error_count: u64 = 0;
    let mut whisper_errors: u64 = 0;
    let mut scene_analyzed_lines: u64 = 0;
    let mut intro_matched_lines: u64 = 0;

    for &line in tail {
        let lower = line.to_ascii_lowercase();

        let is_mid_stream_refresh = line.contains("provider said 509")
            && line.contains(" at ")
            && !line.contains(" at 0 MB");
        if is_mid_stream_refresh {
            cdn_refresh_count += 1;
        } else if line.contains("provider said 509")
            || line.contains("509 <unknown")
            || line.contains("provider said 460")
            || line.contains("460 <unknown")
            || line.contains("giving up after")
        {
            slot_509_count += 1;
        }
        if line.contains("Playback froze")
            || line.contains("TimedOut")
            || lower.contains("stalled")
            || lower.contains("stall")
        {
            stall_count += 1;
        }
        if line.contains("ERROR") || lower.contains("[error]") || lower.contains("failed") {
            error_count += 1;
        }
        if lower.contains("whisper")
            && (lower.contains("error") || lower.contains("failed") || lower.contains("stalled"))
        {
            whisper_errors += 1;
        }
        if line.contains("[scene]") {
            scene_analyzed_lines += 1;
        }
        if line.contains("[intro]") && lower.contains("intro found") {
            intro_matched_lines += 1;
        }
    }

    json!({
        "linesScanned": tail.len(),
        "slot509Count": slot_509_count,
        "cdnRefresh509Count": cdn_refresh_count,
        "stallCount": stall_count,
        "errorCount": error_count,
        "whisperErrors": whisper_errors,
        "sceneAnalyzedLines": scene_analyzed_lines,
        "introMatchedLines": intro_matched_lines
    })
}

fn build_recommendations(
    log_health: &Value,
    whisper: &Value,
    unenriched_anime: usize,
) -> Vec<Value> {
    let mut recs: Vec<Value> = Vec::new();

    let slot_509 = log_health["slot509Count"].as_u64().unwrap_or(0);
    let stalls = log_health["stallCount"].as_u64().unwrap_or(0);
    let errors = log_health["errorCount"].as_u64().unwrap_or(0);
    let whisper_errors = log_health["whisperErrors"].as_u64().unwrap_or(0);

    if slot_509 >= 5 {
        let severity = if slot_509 >= 15 { "action" } else { "warn" };
        recs.push(json!({
            "severity": severity,
            "area": "provider-slots",
            "title": "Frequent IPTV 460/509 Slot Contention",
            "detail": format!(
                "Observed {slot_509} HTTP 460/509 slot rejections in recent logs. Check concurrent provider streams or keep Pre-Spool promotion enabled so only one connection slot is held."
            )
        }));
    }

    if stalls >= 8 || errors >= 25 {
        recs.push(json!({
            "severity": "warn",
            "area": "playback-stability",
            "title": "Elevated Stream Stalls or Errors",
            "detail": format!(
                "Recent logs recorded {stalls} stall events and {errors} error lines. Review upstream link stability and RAM spool health."
            )
        }));
    }

    let whisper_ok = whisper["available"].as_bool().unwrap_or(false);
    let whisper_cuda = whisper["cuda"].as_bool().unwrap_or(false);
    if !whisper_ok {
        recs.push(json!({
            "severity": "action",
            "area": "whisper-gpu",
            "title": "Whisper Subtitle Engine Unavailable",
            "detail": "Local Whisper CLI / faster-whisper was not detected. Check Local CUDA GPU drivers, Python libraries, or place whisper-cli.exe and a GGML model in the app whisper folder."
        }));
    } else if !whisper_cuda {
        recs.push(json!({
            "severity": "warn",
            "area": "whisper-gpu",
            "title": "Whisper Running on CPU Fallback",
            "detail": "Whisper is available without CUDA acceleration. Verify Local CUDA GPU drivers and Python CUDA/ctranslate2 libraries for faster subtitle generation."
        }));
    }

    if whisper_errors > 0 {
        recs.push(json!({
            "severity": "warn",
            "area": "whisper-gpu",
            "title": "Whisper Execution Errors Logged",
            "detail": format!(
                "Detected {whisper_errors} Whisper error/stall entries in recent logs. Verify Local CUDA GPU memory availability and Python dependencies."
            )
        }));
    }

    if unenriched_anime >= 25 {
        recs.push(json!({
            "severity": "info",
            "area": "enrichment",
            "title": "Background Anime & Mind Lens Enrichment Active",
            "detail": format!(
                "{unenriched_anime} popular anime series are queued for AniList enrichment. Background Mind Lens / AniList enrichment runs automatically when playback is idle with zero IPTV connections."
            )
        }));
    }

    let has_issues = recs.iter().any(|r| {
        let sev = r["severity"].as_str().unwrap_or("info");
        sev == "warn" || sev == "action"
    });
    if !has_issues {
        recs.push(json!({
            "severity": "info",
            "area": "platform",
            "title": "Platform Healthy · Zero Critical Bottlenecks",
            "detail": "Log audit, Local CUDA GPU subtitle readiness, and cache hygiene checks passed cleanly."
        }));
    }

    recs
}

fn dir_or_file_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let Ok(rd) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in rd.flatten() {
        total = total.saturating_add(dir_or_file_bytes(&entry.path()));
    }
    total
}

fn bytes_to_mb(bytes: u64) -> f64 {
    ((bytes as f64 / (1024.0 * 1024.0)) * 100.0).round() / 100.0
}

fn find_log_path(data_dir: &Path) -> Option<PathBuf> {
    let primary = data_dir.join("server-rs.log");
    if primary.is_file() {
        return Some(primary);
    }
    let fallback = data_dir.join("tv.log");
    if fallback.is_file() {
        return Some(fallback);
    }
    if let Some(parent) = data_dir.parent() {
        let p_primary = parent.join("server-rs.log");
        if p_primary.is_file() {
            return Some(p_primary);
        }
        let p_fallback = parent.join("tv.log");
        if p_fallback.is_file() {
            return Some(p_fallback);
        }
    }
    None
}

fn read_log_tail(data_dir: &Path) -> String {
    let Some(path) = find_log_path(data_dir) else {
        return String::new();
    };
    let Ok(mut file) = std::fs::File::open(&path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut truncated = false;
    if len > LOG_TAIL_MAX_BYTES {
        if file
            .seek(SeekFrom::End(-(LOG_TAIL_MAX_BYTES as i64)))
            .is_ok()
        {
            truncated = true;
        }
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    if truncated {
        if let Some(idx) = text.find('\n') {
            return text[idx + 1..].to_string();
        }
    }
    text.into_owned()
}

fn lens_cache_key(kind: &str, id: &str) -> String {
    let prefix = if matches!(kind, "s" | "tv" | "series") { "s" } else { "m" };
    format!("{prefix}:{}", id.trim())
}

fn is_playback_idle(app: &App) -> bool {
    !app.stream.is_active()
        && !app.is_shell_playing()
        && !crate::spool::is_connected()
        && !crate::mpv::running(app)
        && !crate::livebuf::is_active()
}

fn item_popularity_score(
    meta_map: &std::collections::HashMap<String, crate::meta::Meta>,
    it: &crate::catalog::Item,
) -> f64 {
    let mt = if it.k == "s" { "tv" } else { "movie" };
    if let Some(ref tmdb_id) = it.tmdb {
        let key = format!("{mt}:{tmdb_id}");
        if let Some(m) = meta_map.get(&key).filter(|m| !m.missing) {
            return m.p + m.bayes() * 5.0;
        }
    }
    it.rating
}

fn normalize_whisper_summary(raw: &Value) -> Value {
    json!({
        "available": raw["available"].as_bool().unwrap_or(false),
        "cuda": raw["cuda"].as_bool().unwrap_or(false),
        "backend": raw["backend"].as_str().unwrap_or("none"),
        "model": raw["model"].clone(),
    })
}

/// Run a full daily platform health audit, disk/temp hygiene sweep, and strict zero-IPTV
/// idle enrichment pass. Prevents overlapping executions via `DAILY_RUNNING`.
pub async fn run_daily_pass(app: Arc<App>, reason: &str) -> Value {
    if DAILY_RUNNING
        .compare_exchange(false, true, SeqCst, SeqCst)
        .is_err()
    {
        let mut cur = latest_report(&app.data);
        if let Some(obj) = cur.as_object_mut() {
            obj.insert("alreadyRunning".to_string(), json!(true));
        }
        return cur;
    }
    let _guard = RunningGuard;
    let started = Instant::now();

    // Step A: Blocking disk, log, and Whisper hardware hygiene.
    let data_dir = app.data.clone();
    let app_root = app.data.parent().map(|p| p.to_path_buf());
    let app_for_a = app.clone();
    let step_a = tokio::task::spawn_blocking(move || {
        crate::extsubs::sweep_stale_temps(&data_dir);
        crate::store::sweep_stale_atomic_temps(&data_dir);
        app_for_a.tmdb.checkpoint_db();

        let ext_subs_mb = bytes_to_mb(dir_or_file_bytes(&data_dir.join("ext-subs")));
        let lens_bytes = dir_or_file_bytes(&data_dir.join("lens-cache.json"))
            .saturating_add(dir_or_file_bytes(&data_dir.join("anilist-cache.json")))
            .saturating_add(dir_or_file_bytes(&data_dir.join("lens")));
        let scene_bytes = dir_or_file_bytes(&data_dir.join("scene-cache.json"))
            .saturating_add(dir_or_file_bytes(&data_dir.join("fp")));
        let skipdb_bytes = dir_or_file_bytes(&data_dir.join("skipdb-cache.json"));
        let dubs_bytes = dir_or_file_bytes(&data_dir.join("dub-cache.json"));
        let cache_db_bytes = dir_or_file_bytes(&data_dir.join("cache.db"))
            .saturating_add(dir_or_file_bytes(&data_dir.join("cache.db-wal")))
            .saturating_add(dir_or_file_bytes(&data_dir.join("cache.db-shm")));
        let vibe_db_bytes = dir_or_file_bytes(&data_dir.join("vibe.db"))
            .saturating_add(dir_or_file_bytes(&data_dir.join("vibe.db-wal")))
            .saturating_add(dir_or_file_bytes(&data_dir.join("vibe.db-shm")));
        let catalog_bin_bytes = dir_or_file_bytes(&data_dir.join("catalog.bin"));
        let aidub_bytes = dir_or_file_bytes(&data_dir.join("aidub"));
        let trickplay_bytes = dir_or_file_bytes(&data_dir.join("trickplay"));

        let log_tail = read_log_tail(&data_dir);
        let log_health = parse_log_health(&log_tail);
        let whisper_raw = crate::extsubs::whisper_status(app_root.as_deref());
        let whisper = normalize_whisper_summary(&whisper_raw);

        let caches_mb = json!({
            "lens": bytes_to_mb(lens_bytes),
            "scene": bytes_to_mb(scene_bytes),
            "skipdb": bytes_to_mb(skipdb_bytes),
            "dubs": bytes_to_mb(dubs_bytes),
            "cacheDb": bytes_to_mb(cache_db_bytes),
            "vibeDb": bytes_to_mb(vibe_db_bytes),
            "catalogBin": bytes_to_mb(catalog_bin_bytes),
            "aidub": bytes_to_mb(aidub_bytes),
            "trickplay": bytes_to_mb(trickplay_bytes),
        });

        (ext_subs_mb, caches_mb, log_health, whisper)
    })
    .await;

    let (ext_subs_mb, caches_mb, log_health, whisper) = match step_a {
        Ok(v) => v,
        Err(_) => (
            0.0,
            json!({ "lens": 0.0, "scene": 0.0, "skipdb": 0.0, "dubs": 0.0, "cacheDb": 0.0, "vibeDb": 0.0, "catalogBin": 0.0, "aidub": 0.0, "trickplay": 0.0 }),
            parse_log_health(""),
            json!({ "available": false, "cuda": false, "backend": "none", "model": Value::Null }),
        ),
    };

    // Count unenriched anime + select idle candidates without holding locks across awaits.
    let (anime_candidates, total_unenriched_anime, popular_lens_candidates, cat_counts) = {
        let cat = app.catalog();
        let db = app.meta.read().unwrap();
        let counts = json!({
            "movies": cat.movies.len(),
            "series": cat.series.len(),
            "channels": cat.live.len(),
        });

        let mut anime_list: Vec<(f64, String, Option<i32>)> = Vec::new();
        let mut seen_anime_titles: HashSet<String> = HashSet::new();
        for it in cat
            .en_series_items()
            .filter(|it| is_anime_item_with(&cat, &db, it))
        {
            if it.title.trim().is_empty() {
                continue;
            }
            if app.lens.cached_anilist(&it.title).is_none() {
                let norm = it.title.trim().to_ascii_lowercase();
                if seen_anime_titles.insert(norm) {
                    let score = item_popularity_score(&db, it);
                    anime_list.push((score, it.title.clone(), it.year));
                }
            }
        }
        let unenriched_total = anime_list.len();
        anime_list.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(Ordering::Equal));
        anime_list.truncate(ANILIST_IDLE_BATCH);

        let mut pop_list: Vec<(f64, &'static str, String)> = Vec::new();
        for it in cat.en_series_items() {
            let id_str = it.id.to_string();
            let lens_key = lens_cache_key("series", &id_str);
            if app.lens.cached_lens(&lens_key).is_none() {
                pop_list.push((item_popularity_score(&db, it), "series", id_str));
            }
        }
        for it in cat.en_movie_items() {
            let id_str = it.id.to_string();
            let lens_key = lens_cache_key("movie", &id_str);
            if app.lens.cached_lens(&lens_key).is_none() {
                pop_list.push((item_popularity_score(&db, it), "movie", id_str));
            }
        }
        pop_list.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(Ordering::Equal));
        pop_list.truncate(24);

        (anime_list, unenriched_total, pop_list, counts)
    };

    // Step B: Strict Zero-IPTV Idle Enrichment.
    let mut newly_enriched_anilist: usize = 0;
    let mut newly_analyzed_lens: usize = 0;

    if is_playback_idle(&app) {
        let total_anime_targets = anime_candidates.len();
        for (idx, (_, title, year)) in anime_candidates.into_iter().enumerate() {
            if !is_playback_idle(&app) {
                break;
            }
            let _ = crate::lens::ensure_anilist(&app, &title, year.map(i64::from)).await;
            if app.lens.cached_anilist(&title).is_some() {
                newly_enriched_anilist += 1;
            }
            if idx + 1 < total_anime_targets {
                tokio::time::sleep(Duration::from_millis(IDLE_PACING_MS)).await;
                if !is_playback_idle(&app) {
                    break;
                }
            }
        }
    }

    if is_playback_idle(&app) {
        let mut lens_queue: Vec<(&'static str, String)> = Vec::with_capacity(LENS_IDLE_BATCH);
        let mut seen_lens: HashSet<(&'static str, String)> = HashSet::new();

        // Prioritize Continue-Watching titles first.
        let cw_cards = crate::rec::continue_watching(&app).await;
        for card in cw_cards {
            let k = card["k"].as_str().unwrap_or("");
            let (kind, raw_id) = match k {
                "e" | "s" => {
                    let sid = card["sid"]
                        .as_i64()
                        .or_else(|| card["id"].as_i64())
                        .unwrap_or(0);
                    ("series", sid)
                }
                "m" => ("movie", card["id"].as_i64().unwrap_or(0)),
                _ => continue,
            };
            if raw_id <= 0 {
                continue;
            }
            let id_str = raw_id.to_string();
            let lens_key = lens_cache_key(kind, &id_str);
            if app.lens.cached_lens(&lens_key).is_none() && seen_lens.insert((kind, id_str.clone()))
            {
                lens_queue.push((kind, id_str));
                if lens_queue.len() >= LENS_IDLE_BATCH {
                    break;
                }
            }
        }

        if lens_queue.len() < LENS_IDLE_BATCH {
            for (_, kind, id_str) in popular_lens_candidates {
                if seen_lens.insert((kind, id_str.clone())) {
                    lens_queue.push((kind, id_str));
                    if lens_queue.len() >= LENS_IDLE_BATCH {
                        break;
                    }
                }
            }
        }

        let total_lens_targets = lens_queue.len();
        for (idx, (kind, id)) in lens_queue.into_iter().enumerate() {
            if !is_playback_idle(&app) {
                break;
            }
            let _ = crate::lens::analyze(&app, kind, &id, false).await;
            let lens_key = lens_cache_key(kind, &id);
            if app.lens.cached_lens(&lens_key).is_some() {
                newly_analyzed_lens += 1;
            }
            if idx + 1 < total_lens_targets {
                tokio::time::sleep(Duration::from_millis(IDLE_PACING_MS)).await;
                if !is_playback_idle(&app) {
                    break;
                }
            }
        }
    }

    let remaining_unenriched = total_unenriched_anime.saturating_sub(newly_enriched_anilist);
    let recommendations = build_recommendations(&log_health, &whisper, remaining_unenriched);
    let has_attention = recommendations.iter().any(|r| {
        let sev = r["severity"].as_str().unwrap_or("info");
        sev == "warn" || sev == "action"
    });
    let status = if has_attention { "attention" } else { "ok" }.to_string();
    let duration_ms = started.elapsed().as_millis() as i64;

    let report = DailyReport {
        status,
        reason: reason.to_string(),
        last_run_at: now_ms(),
        duration_ms,
        catalog: cat_counts,
        whisper,
        enrichment: json!({
            "newlyEnrichedAniList": newly_enriched_anilist,
            "newlyAnalyzedLens": newly_analyzed_lens,
            "stats": app.lens.stats(),
            "sceneStats": json!({ "analyzedCount": app.scene.count() }),
        }),
        log_health: log_health.clone(),
        hygiene: json!({
            "extSubsMB": ext_subs_mb,
            "tempSwept": true,
            "cachesMB": caches_mb,
            "diskSpool": crate::disk_spool::stats(),
        }),
        recommendations,
    };

    let val = serde_json::to_value(&report).unwrap_or_else(|_| json!({ "status": "ok" }));
    if let Ok(bytes) = serde_json::to_vec_pretty(&val) {
        let _ = crate::store::atomic_write(&app.data.join(REPORT_FILE), &bytes);
    }

    let slot_509 = log_health["slot509Count"].as_u64().unwrap_or(0);
    println!(
        "[daily] health & enrichment pass ({reason}) done in {duration_ms}ms (anilist +{newly_enriched_anilist}, lens +{newly_analyzed_lens}, 509s={slot_509})"
    );

    val
}

fn next_daily_delay_secs(last_run_at_ms: i64, now_ts_ms: i64) -> u64 {
    if last_run_at_ms <= 0 {
        return DAILY_INTERVAL_SECS;
    }
    let elapsed_secs = (now_ts_ms.saturating_sub(last_run_at_ms).max(0) / 1000) as u64;
    if elapsed_secs >= DAILY_INTERVAL_SECS {
        60
    } else {
        (DAILY_INTERVAL_SECS - elapsed_secs).max(60)
    }
}

/// Spawn the daily background health & idle enrichment scheduler.
pub fn spawn_daily_loop(app: Arc<App>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(BOOT_DELAY_SECS)).await;

        let last_run_at = latest_report(&app.data)["lastRunAt"].as_i64().unwrap_or(0);
        if last_run_at <= 0 || now_ms().saturating_sub(last_run_at) >= CATCHUP_AGE_MS {
            let _ = run_daily_pass(app.clone(), "startup-catchup").await;
        }

        loop {
            let latest_ts = latest_report(&app.data)["lastRunAt"].as_i64().unwrap_or(0);
            let wait_secs = next_daily_delay_secs(latest_ts, now_ms());
            tokio::time::sleep(Duration::from_secs(wait_secs)).await;
            let _ = run_daily_pass(app.clone(), "daily-24h").await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_report_missing_file_returns_pending_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "tv_rs_daily_missing_{}_{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let rep = latest_report(&dir);
        assert_eq!(rep["neverRun"], json!(true));
        assert_eq!(rep["status"], json!("pending"));
        assert_eq!(rep["recommendations"], json!([]));
    }

    #[test]
    fn parse_log_health_counts_expected_patterns_and_respects_tail_limit() {
        let mut lines = Vec::new();
        // Push 1600 benign/old lines; first 200 include a 509 that falls outside the last 1500 lines.
        lines.push("provider said 509 outside window".to_string());
        for i in 0..1599 {
            lines.push(format!("info line {i}"));
        }
        // Replace the last 8 lines with signal lines inside the 1500-line tail.
        let n = lines.len();
        lines[n - 8] = "WARN slot: provider said 509 on stream".to_string();
        lines[n - 7] = "WARN slot: 509 <unknown body>".to_string();
        lines[n - 6] = "WARN Playback froze for 4.2s".to_string();
        lines[n - 5] = "WARN upstream TimedOut while buffering".to_string();
        lines[n - 4] = "ERROR [whisper] worker stalled on frame".to_string();
        lines[n - 3] = "[error] whisper failed to initialize".to_string();
        lines[n - 2] = "[scene] ep=42 source=rust-gpu-av hw=cuda conf=0.98".to_string();
        lines[n - 1] =
            "[intro] series 101: 12 episodes fingerprinted, intro found in 11".to_string();

        let text = lines.join("\n");
        let health = parse_log_health(&text);

        assert_eq!(health["linesScanned"], json!(1500));
        assert_eq!(health["slot509Count"], json!(2));
        assert_eq!(health["stallCount"], json!(3)); // Playback froze + TimedOut + whisper stalled
        assert_eq!(health["errorCount"], json!(2)); // ERROR + [error] / failed
        assert_eq!(health["whisperErrors"], json!(2));
        assert_eq!(health["sceneAnalyzedLines"], json!(1));
        assert_eq!(health["introMatchedLines"], json!(1));
    }

    #[test]
    fn recommendations_report_healthy_and_warn_states() {
        let clean_log = parse_log_health("[scene] ep=1 ok\n[intro] series 1: intro found in 5");
        let good_whisper = json!({ "available": true, "cuda": true, "backend": "whisper-cli" });
        let healthy = build_recommendations(&clean_log, &good_whisper, 0);
        assert_eq!(healthy.len(), 1);
        assert_eq!(
            healthy[0]["title"],
            json!("Platform Healthy · Zero Critical Bottlenecks")
        );

        let noisy_log = json!({
            "slot509Count": 7,
            "stallCount": 2,
            "errorCount": 3,
            "whisperErrors": 0
        });
        let cpu_whisper = json!({ "available": true, "cuda": false, "backend": "faster-whisper" });
        let warned = build_recommendations(&noisy_log, &cpu_whisper, 40);
        assert!(warned.iter().any(|r| r["area"] == "provider-slots"));
        assert!(warned.iter().any(|r| r["area"] == "whisper-gpu"));
        assert!(warned.iter().any(|r| r["area"] == "enrichment"));
    }

    #[test]
    fn parse_log_health_scopes_to_latest_boot_and_lens_key_matches_lens_cache() {
        let log = "WARN slot: provider said 509 on old build\nprovider said 460 again\nTV running at http://localhost:7878\nprovider said 460 <unknown>\n[scene] ep=7 source=rust-gpu-av hw=cuda\n";
        let health = parse_log_health(log);
        assert_eq!(health["slot509Count"], json!(1));
        assert_eq!(health["sceneAnalyzedLines"], json!(1));
        assert_eq!(lens_cache_key("series", "42"), "s:42");
        assert_eq!(lens_cache_key("movie", "9"), "m:9");
    }

    #[test]
    fn next_daily_delay_secs_preserves_24h_cadence_across_restarts() {
        let now = 2_000_000_000_000i64;
        // 15 hours elapsed since last run -> wait 9 hours, not a full 24 hours.
        assert_eq!(next_daily_delay_secs(now - 15 * 3_600_000, now), 9 * 3600);
        // Already overdue -> clamp to 60s minimum floor.
        assert_eq!(next_daily_delay_secs(now - 25 * 3_600_000, now), 60);
        // Never ran -> full 24h interval.
        assert_eq!(next_daily_delay_secs(0, now), DAILY_INTERVAL_SECS);
    }
}
