// Spoiler-Free Pause "X-Ray" & Live Frame Intelligence Engine for Phosphor TV.
//
// Provides:
// 1. Strict Spoiler-Free Context Builder: pulls title metadata, TMDB cast + headshots,
//    current-episode-only synopsis (never future seasons/episodes), cached Mind Lens themes,
//    and subtitle lines strictly capped at `cue.end_sec <= position_sec + 1.5` within the
//    trailing 120-second window (zero future subtitle leakage).
// 2. Multimodal Pause X-Ray Analysis (`analyze`): supports `"scene"`, `"ask"`, and `"ocr"` modes
//    via Gemini Flash (strict 15s timeout, optional JPEG frame) with a rich, always-available
//    deterministic offline fallback.
// 3. "What Song Is Playing?" (`identify_song`): scans ±25s subtitle cues for musical/lyric/song
//    markers, checks local disk/active spool readiness, and optionally identifies the track via
//    Gemini Flash or returns deterministic soundtrack & lyric metadata offline.

use crate::app::App;
use crate::catalog::Item;
use crate::meta::genre_name;
use crate::tmdb::{NO, TTL_D};
use crate::util::{enc, s, tmdb_img};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

const UA: &str = "tv-rs/1.0 (phosphor-xray; spoiler-free)";
const GEMINI_TIMEOUT_SECS: u64 = 15;
const SPOILER_LEAD_ALLOWANCE_SEC: f64 = 1.5;
const RECENT_DIALOGUE_WINDOW_SEC: f64 = 120.0;
const SONG_SCAN_RADIUS_SEC: f64 = 25.0;
const MAX_FRAME_B64_BYTES: usize = 6 * 1024 * 1024;
const MAX_RECENT_RETURNED_LINES: usize = 8;
const MAX_PROMPT_DIALOGUE_LINES: usize = 24;
const MAX_CAST_MEMBERS: usize = 10;

/// Request payload for `POST /api/xray/analyze`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct XrayRequest {
    pub kind: String,
    pub id: i64,
    #[serde(default)]
    pub season: Option<i32>,
    #[serde(default)]
    pub episode: Option<i32>,
    #[serde(default)]
    pub position_sec: f64,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub frame_jpeg_b64: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
}

/// Request payload for `POST /api/xray/song`.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SongRequest {
    pub kind: String,
    pub id: i64,
    #[serde(default)]
    pub position_sec: f64,
    #[serde(default)]
    pub season: Option<i32>,
    #[serde(default)]
    pub episode: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleCue {
    pub start_sec: f64,
    pub end_sec: f64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CastMember {
    pub character: String,
    pub actor: String,
    pub profile_path: String,
    pub headshot_url: String,
    pub known_for: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub person_id: Option<i64>,
    pub order: i32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MusicCue {
    pub start_sec: f64,
    pub end_sec: f64,
    pub raw_text: String,
    pub lyrics: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotated_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotated_artist: Option<String>,
    pub marker_kind: String,
}

#[derive(Clone, Debug, Default)]
pub struct EpisodeContext {
    pub title: String,
    pub kind: String,
    pub year: Option<i32>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub episode_title: Option<String>,
    pub overview: String,
    pub genres: Vec<String>,
    pub director: String,
    pub composers: Vec<String>,
    pub air_date: String,
    pub still_url: String,
    pub mind_lens_themes: Vec<String>,
    pub mind_lens_verdict: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct XrayContext {
    episode_ctx: EpisodeContext,
    cast: Vec<CastMember>,
    all_cues: Vec<SubtitleCue>,
    window_cues: Vec<SubtitleCue>,
    subtitle_source: &'static str,
    resolved_ep_id: Option<i64>,
    canonical_id: i64,
    item_ext: String,
}

#[derive(Clone, Debug)]
struct AiXrayOutcome {
    answer: String,
    on_screen_characters: Vec<String>,
    ocr_text: Option<String>,
    ocr_translation: Option<String>,
    scene_mood: Option<String>,
}

#[derive(Clone, Debug)]
struct AiSongOutcome {
    found: bool,
    title: Option<String>,
    artist: Option<String>,
    confidence: String,
    note: Option<String>,
}

fn normalize_kind(raw: &str) -> (bool, &'static str, &'static str) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "s" | "tv" | "series" | "e" | "episode" => (true, "s", "tv"),
        _ => (false, "m", "movie"),
    }
}

fn normalize_mode(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or("scene").trim().to_ascii_lowercase().as_str() {
        "ask" | "qa" | "question" => "ask",
        "ocr" | "sign" | "translate" | "text" => "ocr",
        _ => "scene",
    }
}

fn clamp_position(pos: f64) -> f64 {
    if pos.is_finite() && pos > 0.0 {
        pos
    } else {
        0.0
    }
}

pub fn format_timecode(sec: f64) -> String {
    let total = clamp_position(sec).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn clean_subtitle_text(raw: &str) -> String {
    let no_html = crate::re!(r"<[^>]+>").replace_all(raw, "");
    let no_ass = crate::re!(r"\{[^}]*\}").replace_all(&no_html, "");
    let decoded = no_ass
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#039;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ");
    let lines: Vec<&str> = decoded
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let joined = lines.join(" ");
    crate::re!(r"[ \t]{2,}")
        .replace_all(&joined, " ")
        .trim()
        .to_string()
}

/// Parse WebVTT or SubRip (`.vtt` / `.srt`) subtitle text into normalized `(start_sec, end_sec, text)` cues.
/// Optional `offset_sec` shifts all cues (used for active ffmpeg session subtitles starting mid-stream).
pub fn parse_subtitle_cues(raw: &str, offset_sec: f64) -> Vec<SubtitleCue> {
    let shift = if offset_sec.is_finite() { offset_sec.max(0.0) } else { 0.0 };
    let blocks = crate::subsync::parse_vtt_blocks(raw);
    let mut out = Vec::with_capacity(blocks.len());
    for b in blocks {
        let text = clean_subtitle_text(&b.body.join("\n"));
        if text.is_empty() {
            continue;
        }
        let start_sec = (b.start as f64 / 1000.0) + shift;
        let end_sec = (b.end as f64 / 1000.0) + shift;
        if start_sec.is_finite() && end_sec.is_finite() && end_sec >= start_sec {
            out.push(SubtitleCue {
                start_sec,
                end_sec,
                text,
            });
        }
    }
    out.sort_by(|a, b| {
        a.start_sec
            .total_cmp(&b.start_sec)
            .then_with(|| a.end_sec.total_cmp(&b.end_sec))
    });
    out
}

/// Strict spoiler-free subtitle filter:
/// keeps ONLY cues with `cue.end_sec <= position_sec + 1.5` and within the last 120 seconds
/// before `position_sec` (`cue.start_sec >= (position_sec - 120.0).max(0.0)`).
/// Guarantees ZERO future subtitle lines beyond `position_sec + 1.5` can ever leak.
pub fn filter_spoiler_free_cues(cues: &[SubtitleCue], position_sec: f64) -> Vec<SubtitleCue> {
    if !position_sec.is_finite() {
        return Vec::new();
    }
    let pos = position_sec.max(0.0);
    let max_end = pos + SPOILER_LEAD_ALLOWANCE_SEC;
    let min_start = (pos - RECENT_DIALOGUE_WINDOW_SEC).max(0.0);
    let mut out: Vec<SubtitleCue> = cues
        .iter()
        .filter(|c| {
            c.start_sec.is_finite()
                && c.end_sec.is_finite()
                && c.end_sec >= c.start_sec
                && c.start_sec >= min_start
                && c.start_sec <= max_end
                && c.end_sec <= max_end
                && !c.text.trim().is_empty()
        })
        .cloned()
        .collect();
    out.sort_by(|a, b| {
        a.start_sec
            .total_cmp(&b.start_sec)
            .then_with(|| a.end_sec.total_cmp(&b.end_sec))
    });
    out
}

fn clean_quote_trim(raw: &str) -> String {
    raw.trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '“' | '”' | '‘' | '’' | '♪' | '♫' | '♬' | '[' | ']' | '(' | ')'))
        .trim()
        .to_string()
}

fn parse_song_annotation(text: &str) -> (Option<String>, Option<String>) {
    // Pattern 1a: "Song Title" by Artist (allows apostrophes inside double quotes)
    if let Some(cap) = crate::re!(
        r#"(?i)["“]([^"”]{2,90})["”]\s+by\s+([A-Za-z0-9][A-Za-z0-9 .&'/\-]{1,60}?)(?:\s+(?:playing|plays|continues|fades|begins|starts|over|in|on)\b|[\]\)\n,;.!?♪♫]|$)"#
    )
    .captures(text)
    {
        let title = clean_quote_trim(&cap[1]);
        let artist = clean_quote_trim(&cap[2]);
        if !title.is_empty() && !artist.is_empty() {
            return (Some(title), Some(artist));
        }
    }

    // Pattern 1b: 'Song Title' by Artist
    if let Some(cap) = crate::re!(
        r#"(?i)'([^']{2,90})'\s+by\s+([A-Za-z0-9][A-Za-z0-9 .&'/\-]{1,60}?)(?:\s+(?:playing|plays|continues|fades|begins|starts|over|in|on)\b|[\]\)\n,;.!?♪♫]|$)"#
    )
    .captures(text)
    {
        let title = clean_quote_trim(&cap[1]);
        let artist = clean_quote_trim(&cap[2]);
        if !title.is_empty() && !artist.is_empty() {
            return (Some(title), Some(artist));
        }
    }

    // Pattern 2: Artist's "Song Title" playing
    if let Some(cap) = crate::re!(
        r#"(?i)(?:[\[\(\s♪♫]|^)([A-Za-z0-9][A-Za-z0-9 .&'\-]{1,50}?)'s\s+["“]([^"”]{2,90})["”]"#
    )
    .captures(text)
    {
        let artist = clean_quote_trim(&cap[1]);
        let title = clean_quote_trim(&cap[2]);
        if !title.is_empty() && !artist.is_empty() {
            return (Some(title), Some(artist));
        }
    }

    // Pattern 3: playing <Title> by <Artist>
    if let Some(cap) = crate::re!(
        r#"(?i)\b(?:playing|song[:\s]+)\s+([A-Za-z0-9][A-Za-z0-9 .&'\-]{1,70}?)\s+by\s+([A-Za-z0-9][A-Za-z0-9 .&'/\-]{1,60}?)(?:[\]\)\n,;.!?♪♫]|$)"#
    )
    .captures(text)
    {
        let title = clean_quote_trim(&cap[1]);
        let artist = clean_quote_trim(&cap[2]);
        if !title.is_empty() && !artist.is_empty() {
            return (Some(title), Some(artist));
        }
    }

    // Pattern 4: [playing "Song Title"] or ("Song Title" playing)
    if let Some(cap) = crate::re!(
        r#"(?i)(?:\bplaying\s+["“]([^"”]{2,90})["”]|["“]([^"”]{2,90})["”]\s+(?:playing|plays)\b)"#
    )
    .captures(text)
    {
        let raw_t = cap.get(1).or_else(|| cap.get(2)).map(|m| m.as_str()).unwrap_or("");
        let title = clean_quote_trim(raw_t);
        if !title.is_empty() {
            return (Some(title), None);
        }
    }

    (None, None)
}

/// Scan subtitle cues within ±25 seconds of `position_sec` for musical markers (`♪`, `♫`,
/// `[music]`, `(playing ...)`, song title/artist annotations) and extract clean lyric snippets.
pub fn extract_music_cues(cues: &[SubtitleCue], position_sec: f64) -> Vec<MusicCue> {
    if !position_sec.is_finite() {
        return Vec::new();
    }
    let pos = position_sec.max(0.0);
    let min_sec = (pos - SONG_SCAN_RADIUS_SEC).max(0.0);
    let max_sec = pos + SONG_SCAN_RADIUS_SEC;

    let mut out = Vec::new();
    for c in cues {
        if !c.start_sec.is_finite() || !c.end_sec.is_finite() {
            continue;
        }
        if c.end_sec < min_sec || c.start_sec > max_sec {
            continue;
        }
        let raw = c.text.trim();
        if raw.is_empty() {
            continue;
        }

        let has_note = raw.contains('♪') || raw.contains('♫') || raw.contains('♬') || raw.contains('♩');
        let (annotated_title, annotated_artist) = parse_song_annotation(raw);
        let has_song_tag = annotated_title.is_some();
        let has_bracket_music = crate::re!(
            r"(?i)[\[\(][^\]\)]*\b(?:music|song|singing|playing|melody|guitar|piano|synth|score|soundtrack|theme|choir|orchestra|radio|band|chorus)\b[^\]\)]*[\]\)]"
        )
        .is_match(raw);

        if !has_note && !has_song_tag && !has_bracket_music {
            continue;
        }

        let lyrics = if has_note {
            let no_brackets = crate::re!(r"\[[^\]]*\]|\([^)]*\)").replace_all(raw, " ");
            let no_notes = no_brackets
                .replace(['♪', '♫', '♬', '♩'], " ");
            let collapsed = crate::re!(r"[ \t]{2,}")
                .replace_all(&no_notes, " ")
                .trim()
                .trim_matches(|ch: char| ch == '-' || ch == '–' || ch == '—')
                .trim()
                .to_string();
            if collapsed.chars().any(|ch| ch.is_alphanumeric()) {
                collapsed
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        let marker_kind = if has_song_tag {
            "song_tag"
        } else if has_note && !lyrics.is_empty() {
            "lyric"
        } else {
            "music_cue"
        };

        out.push(MusicCue {
            start_sec: c.start_sec,
            end_sec: c.end_sec,
            raw_text: raw.to_string(),
            lyrics,
            annotated_title,
            annotated_artist,
            marker_kind: marker_kind.to_string(),
        });
    }
    out
}

fn build_lyric_snippet(cues: &[MusicCue]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for mc in cues {
        let l = mc.lyrics.trim();
        if l.is_empty() {
            continue;
        }
        let key = l.to_ascii_lowercase();
        if seen.insert(key) {
            lines.push(l.to_string());
        }
        if lines.len() >= 8 {
            break;
        }
    }
    let joined = lines.join(" / ");
    if joined.chars().count() > 420 {
        joined.chars().take(420).collect()
    } else {
        joined
    }
}

fn sanitize_jpeg_b64(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let body = if s.starts_with("data:") {
        s.split_once(',').map(|(_, rest)| rest).unwrap_or("")
    } else {
        s
    };
    let clean: String = body.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if clean.len() < 32 || clean.len() > MAX_FRAME_B64_BYTES {
        return None;
    }
    if !clean
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
    {
        return None;
    }
    Some(clean)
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

fn extract_cast_from_tmdb(
    tmdb_doc: Option<&Value>,
    episode_doc: Option<&Value>,
    fallback_names: &[String],
) -> Vec<CastMember> {
    let mut out: Vec<CastMember> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(arr) = tmdb_doc.and_then(|d| d["credits"]["cast"].as_array()) {
        for (idx, c) in arr.iter().enumerate() {
            let actor = s(&c["name"]).trim().to_string();
            if actor.is_empty() || !seen.insert(actor.to_ascii_lowercase()) {
                continue;
            }
            let character = s(&c["character"]).trim().to_string();
            let profile_path = s(&c["profile_path"]).trim().to_string();
            let headshot_url = tmdb_img(&profile_path, "w185");
            let known_for = s(&c["known_for_department"]).trim().to_string();
            let person_id = c["id"].as_i64().filter(|&x| x > 0);
            let order = c["order"].as_i64().unwrap_or(idx as i64) as i32;
            out.push(CastMember {
                character,
                actor,
                profile_path,
                headshot_url,
                known_for: if known_for.is_empty() {
                    "Acting".to_string()
                } else {
                    known_for
                },
                person_id,
                order,
            });
            if out.len() >= MAX_CAST_MEMBERS {
                break;
            }
        }
    }

    // Merge current-episode guest stars ONLY (never future episodes).
    if out.len() < MAX_CAST_MEMBERS {
        if let Some(guests) = episode_doc.and_then(|e| e["guest_stars"].as_array()) {
            for (idx, g) in guests.iter().enumerate() {
                let actor = s(&g["name"]).trim().to_string();
                if actor.is_empty() || !seen.insert(actor.to_ascii_lowercase()) {
                    continue;
                }
                let character = s(&g["character"]).trim().to_string();
                let profile_path = s(&g["profile_path"]).trim().to_string();
                let headshot_url = tmdb_img(&profile_path, "w185");
                let person_id = g["id"].as_i64().filter(|&x| x > 0);
                out.push(CastMember {
                    character,
                    actor,
                    profile_path,
                    headshot_url,
                    known_for: "Guest Star".to_string(),
                    person_id,
                    order: (100 + idx) as i32,
                });
                if out.len() >= MAX_CAST_MEMBERS {
                    break;
                }
            }
        }
    }

    if out.is_empty() {
        for (idx, name) in fallback_names.iter().enumerate() {
            let actor = name.trim().to_string();
            if actor.is_empty() || !seen.insert(actor.to_ascii_lowercase()) {
                continue;
            }
            out.push(CastMember {
                character: String::new(),
                actor,
                profile_path: String::new(),
                headshot_url: String::new(),
                known_for: "Cast".to_string(),
                person_id: None,
                order: idx as i32,
            });
            if out.len() >= MAX_CAST_MEMBERS {
                break;
            }
        }
    }

    out
}

fn extract_composers(tmdb_doc: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for c in tmdb_doc
        .and_then(|d| d["credits"]["crew"].as_array())
        .into_iter()
        .flatten()
    {
        let job = s(&c["job"]);
        let dept = s(&c["department"]);
        let is_music = job.eq_ignore_ascii_case("Original Music Composer")
            || job.eq_ignore_ascii_case("Music")
            || job.eq_ignore_ascii_case("Composer")
            || job.eq_ignore_ascii_case("Music Supervisor")
            || (dept.eq_ignore_ascii_case("Sound") && job.to_ascii_lowercase().contains("music"));
        if !is_music {
            continue;
        }
        let name = s(&c["name"]).trim().to_string();
        if !name.is_empty() && seen.insert(name.to_ascii_lowercase()) {
            out.push(name);
            if out.len() >= 4 {
                break;
            }
        }
    }
    out
}

fn extract_mind_lens_themes(lens_doc: Option<&Value>) -> (Option<String>, Vec<String>) {
    let Some(doc) = lens_doc else {
        return (None, Vec::new());
    };
    let verdict = doc["verdict"]
        .as_str()
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_string);
    let mut themes = Vec::new();
    let mut seen = HashSet::new();
    for sig in doc["framingSignals"].as_array().into_iter().flatten() {
        if let Some(lbl) = sig["label"].as_str().map(str::trim).filter(|x| !x.is_empty()) {
            if seen.insert(lbl.to_ascii_lowercase()) {
                themes.push(lbl.to_string());
                if themes.len() >= 4 {
                    break;
                }
            }
        }
    }
    if themes.len() < 4 {
        for insight in doc["humanNatureValue"].as_array().into_iter().flatten() {
            if let Some(txt) = insight.as_str().map(str::trim).filter(|x| !x.is_empty()) {
                let short: String = if txt.chars().count() > 110 {
                    format!("{}...", txt.chars().take(107).collect::<String>())
                } else {
                    txt.to_string()
                };
                if seen.insert(short.to_ascii_lowercase()) {
                    themes.push(short);
                    if themes.len() >= 4 {
                        break;
                    }
                }
            }
        }
    }
    (verdict, themes)
}

fn resolve_episode_from_cached_xinfo(
    app: &App,
    series_id: i64,
    season: Option<i32>,
    episode: Option<i32>,
) -> (Option<i64>, Option<String>, Option<String>, Option<String>) {
    let (Some(sn), Some(en)) = (season.filter(|&x| x >= 0), episode.filter(|&x| x > 0)) else {
        return (None, None, None, None);
    };
    let key = format!("get_series_info:{series_id}");
    let cached = app.xinfo.lock().unwrap().get(&key).map(|(_, v)| v.clone());
    let Some(v) = cached else {
        return (None, None, None, None);
    };
    let Some(arr) = v["episodes"][sn.to_string()].as_array() else {
        return (None, None, None, None);
    };
    for e in arr {
        if crate::util::i(&e["episode_num"]) == en as i64 {
            let eid = crate::util::i(&e["id"]);
            let title = s(&e["title"]).trim().to_string();
            let plot = s(&e["info"]["plot"]).trim().to_string();
            let ext = s(&e["container_extension"]).trim().to_string();
            return (
                (eid > 0).then_some(eid),
                (!title.is_empty()).then_some(title),
                (!plot.is_empty()).then_some(plot),
                (!ext.is_empty()).then_some(ext),
            );
        }
    }
    (None, None, None, None)
}

fn load_cached_subtitles(
    app: &App,
    is_series: bool,
    req_id: i64,
    canonical_id: i64,
    resolved_ep_id: Option<i64>,
    season: Option<i32>,
    episode: Option<i32>,
) -> (Vec<SubtitleCue>, &'static str) {
    let mut keys: Vec<String> = Vec::new();
    if is_series {
        if let Some(eid) = resolved_ep_id {
            keys.push(format!("e:{eid}"));
        }
        keys.push(format!("e:{req_id}"));
        if let (Some(sn), Some(en)) = (season, episode) {
            keys.push(format!("s:{canonical_id}:s{sn}e{en}"));
            keys.push(format!("s:{canonical_id}:{sn}:{en}"));
            if req_id != canonical_id {
                keys.push(format!("s:{req_id}:s{sn}e{en}"));
                keys.push(format!("s:{req_id}:{sn}:{en}"));
            }
        }
        keys.push(format!("s:{canonical_id}"));
    } else {
        keys.push(format!("m:{req_id}"));
        if canonical_id != req_id {
            keys.push(format!("m:{canonical_id}"));
        }
    }

    let mut tried: HashSet<String> = HashSet::new();
    for k in keys {
        if !tried.insert(k.clone()) {
            continue;
        }
        if let Some(vtt_path) = crate::extsubs::cached_vtt_path(app, &k) {
            if let Ok(raw) = std::fs::read_to_string(&vtt_path) {
                let cues = parse_subtitle_cues(&raw, 0.0);
                if !cues.is_empty() {
                    return (cues, "cached_vtt");
                }
            }
        }
        if let Some(srt_path) = crate::extsubs::cached_srt_path(app, &k) {
            if let Ok(raw) = std::fs::read_to_string(&srt_path) {
                let cues = parse_subtitle_cues(&raw, 0.0);
                if !cues.is_empty() {
                    return (cues, "cached_srt");
                }
            }
        }
    }

    if app.stream.is_active() {
        let base_offset = app.stream.session_start().unwrap_or(0.0);
        for track_idx in 0..3i64 {
            let raw = app.stream.read_sub(track_idx);
            if raw.trim().is_empty() {
                continue;
            }
            let cues = parse_subtitle_cues(&raw, base_offset);
            if !cues.is_empty() {
                return (cues, "active_stream");
            }
        }
    }

    (Vec::new(), "none")
}

async fn build_spoiler_free_context(
    app: &Arc<App>,
    kind: &str,
    id: i64,
    mut season: Option<i32>,
    mut episode: Option<i32>,
    position_sec: f64,
) -> XrayContext {
    let (is_series, cat_kind, tmdb_mt) = normalize_kind(kind);
    let cat = app.catalog();

    let mut resolved_ep_id: Option<i64> = None;
    let item: Option<Item> = if is_series {
        if let Some(it) = cat.series_item(id).cloned() {
            Some(it)
        } else {
            // Caller may have passed an episode stream ID instead of series catalog ID.
            let sk = app.skips.entry(id);
            let sid = sk["sid"].as_i64().unwrap_or(0);
            if sid > 0 {
                resolved_ep_id = Some(id);
                if season.is_none() {
                    season = sk["season"].as_i64().map(|x| x as i32);
                }
                if episode.is_none() {
                    episode = sk["n"].as_i64().filter(|&x| x > 0).map(|x| x as i32);
                }
                cat.series_item(sid).cloned()
            } else {
                None
            }
        }
    } else {
        cat.movie(id).cloned()
    };

    let canonical_id = item.as_ref().map(|it| it.id).unwrap_or(id);
    let item_ext = item.as_ref().map(|it| it.ext.clone()).unwrap_or_default();
    let meta_opt = item.as_ref().and_then(|it| app.meta_of(it));
    let tmdb_id = item
        .as_ref()
        .and_then(|it| it.tmdb.clone())
        .or_else(|| meta_opt.as_ref().filter(|m| m.t > 0).map(|m| m.t.to_string()));

    let (xinfo_ep_id, xinfo_ep_title, xinfo_ep_plot, xinfo_ep_ext) = if is_series {
        resolve_episode_from_cached_xinfo(app, canonical_id, season, episode)
    } else {
        (None, None, None, None)
    };
    if resolved_ep_id.is_none() {
        resolved_ep_id = xinfo_ep_id;
    }

    // Fetch TMDB title details (same query shape as detail pages -> instant cache hit)
    // and ONLY the current season for TV (NEVER future seasons!).
    let tmdb_enabled = app.tmdb.enabled();
    let title_fut = async {
        match tmdb_id.as_deref().filter(|_| tmdb_enabled) {
            Some(tid) => {
                let append = if is_series {
                    "credits,videos,content_ratings"
                } else {
                    "credits,videos,release_dates,content_ratings"
                };
                app.tmdb
                    .get(
                        format!("/{tmdb_mt}/{tid}"),
                        [("append_to_response", append.to_string())],
                        TTL_D,
                    )
                    .await
            }
            None => None,
        }
    };
    let season_fut = async {
        if !is_series || !tmdb_enabled {
            return None;
        }
        let (Some(tid), Some(sn)) = (tmdb_id.as_deref(), season.filter(|&x| x >= 0)) else {
            return None;
        };
        app.tmdb
            .get(format!("/tv/{tid}/season/{sn}"), NO, TTL_D)
            .await
    };

    let (tmdb_doc, season_doc) = tokio::join!(title_fut, season_fut);
    let td = tmdb_doc.as_deref();

    // Strictly isolate ONLY the current episode from the current season (zero future episodes).
    let cur_ep_doc: Option<Value> = if is_series {
        episode.filter(|&en| en > 0).and_then(|en| {
            season_doc
                .as_deref()?
                .get("episodes")?
                .as_array()?
                .iter()
                .find(|e| e["episode_number"].as_i64() == Some(en as i64))
                .cloned()
        })
    } else {
        None
    };

    let title = td
        .and_then(|d| {
            let k = if is_series { "name" } else { "title" };
            d[k].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string)
        })
        .or_else(|| item.as_ref().map(|it| it.title.clone()).filter(|x| !x.is_empty()))
        .unwrap_or_else(|| format!("Title #{id}"));

    let year = item
        .as_ref()
        .and_then(|it| it.year)
        .or_else(|| meta_opt.as_ref().map(|m| m.year()).filter(|&y| y > 0))
        .or_else(|| {
            td.and_then(|d| {
                let k = if is_series { "first_air_date" } else { "release_date" };
                d[k].as_str()?.get(0..4)?.parse::<i32>().ok()
            })
        });

    let episode_title = if is_series {
        cur_ep_doc
            .as_ref()
            .and_then(|e| e["name"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string))
            .or(xinfo_ep_title)
    } else {
        None
    };

    // For series, prefer the current episode's synopsis ONLY; fall back to high-level series premise
    // only when episode overview is missing (never future episode plots).
    let overview = if is_series {
        cur_ep_doc
            .as_ref()
            .and_then(|e| e["overview"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string))
            .or(xinfo_ep_plot)
            .or_else(|| td.and_then(|d| d["overview"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string)))
            .or_else(|| meta_opt.as_ref().map(|m| m.ov.clone()).filter(|x| !x.is_empty()))
            .or_else(|| item.as_ref().map(|it| it.plot.clone()).filter(|x| !x.is_empty()))
            .unwrap_or_default()
    } else {
        td.and_then(|d| d["overview"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string))
            .or_else(|| meta_opt.as_ref().map(|m| m.ov.clone()).filter(|x| !x.is_empty()))
            .or_else(|| item.as_ref().map(|it| it.plot.clone()).filter(|x| !x.is_empty()))
            .unwrap_or_default()
    };

    let mut genres: Vec<String> = td
        .and_then(|d| d["genres"].as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|g| g["name"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string))
                .take(5)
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
            for g in it.genre.split([',', '/', '|']).map(str::trim).filter(|x| !x.is_empty()).take(5) {
                genres.push(g.to_string());
            }
        }
    }

    let director = td
        .and_then(|d| {
            if is_series {
                d["created_by"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|c| c["name"].as_str())
                    .map(str::to_string)
            } else {
                d["credits"]["crew"]
                    .as_array()
                    .and_then(|a| a.iter().find(|c| c["job"] == "Director"))
                    .and_then(|c| c["name"].as_str())
                    .map(str::to_string)
            }
        })
        .or_else(|| meta_opt.as_ref().and_then(|m| m.dir.first().cloned()))
        .unwrap_or_default();

    let composers = extract_composers(td);

    let air_date = if is_series {
        cur_ep_doc
            .as_ref()
            .and_then(|e| e["air_date"].as_str().map(str::trim).map(str::to_string))
            .unwrap_or_default()
    } else {
        td.and_then(|d| d["release_date"].as_str().map(str::trim).map(str::to_string))
            .or_else(|| meta_opt.as_ref().map(|m| m.d.clone()))
            .unwrap_or_default()
    };

    let still_url = cur_ep_doc
        .as_ref()
        .and_then(|e| e["still_path"].as_str())
        .filter(|p| !p.is_empty())
        .map(|p| tmdb_img(p, "w500"))
        .or_else(|| {
            td.and_then(|d| d["backdrop_path"].as_str())
                .filter(|p| !p.is_empty())
                .map(|p| tmdb_img(p, "w780"))
        })
        .unwrap_or_default();

    let fallback_cast: Vec<String> = meta_opt
        .as_ref()
        .map(|m| m.cast.clone())
        .unwrap_or_default();
    let cast = extract_cast_from_tmdb(td, cur_ep_doc.as_ref(), &fallback_cast);

    let lens_doc = app
        .lens
        .cached_lens(&format!("{cat_kind}:{canonical_id}"))
        .or_else(|| {
            if id != canonical_id {
                app.lens.cached_lens(&format!("{cat_kind}:{id}"))
            } else {
                None
            }
        });
    let (mind_lens_verdict, mind_lens_themes) = extract_mind_lens_themes(lens_doc.as_ref());

    let (all_cues, subtitle_source) = load_cached_subtitles(
        app,
        is_series,
        id,
        canonical_id,
        resolved_ep_id,
        season,
        episode,
    );
    let window_cues = filter_spoiler_free_cues(&all_cues, position_sec);

    let effective_ext = xinfo_ep_ext
        .filter(|x| !x.is_empty())
        .unwrap_or(item_ext);

    XrayContext {
        episode_ctx: EpisodeContext {
            title,
            kind: if is_series { "series".into() } else { "movie".into() },
            year,
            season: if is_series { season } else { None },
            episode: if is_series { episode } else { None },
            episode_title,
            overview,
            genres,
            director,
            composers,
            air_date,
            still_url,
            mind_lens_themes,
            mind_lens_verdict,
        },
        cast,
        all_cues,
        window_cues,
        subtitle_source,
        resolved_ep_id,
        canonical_id,
        item_ext: effective_ext,
    }
}

fn detect_mentioned_characters(cast: &[CastMember], recent_cues: &[SubtitleCue]) -> Vec<String> {
    if cast.is_empty() || recent_cues.is_empty() {
        return Vec::new();
    }
    let corpus = recent_cues
        .iter()
        .map(|c| c.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();

    let mut matched = Vec::new();
    for member in cast {
        let ch = member.character.trim();
        if ch.is_empty() {
            continue;
        }
        // Match full character name or significant first/last name token (>= 4 chars)
        let ch_low = ch.to_ascii_lowercase();
        let direct = ch_low.len() >= 3 && corpus.contains(&ch_low);
        let token_hit = !direct
            && ch_low
                .split(|c: char| !c.is_alphanumeric())
                .filter(|tok| {
                    tok.len() >= 4
                        && !matches!(
                            *tok,
                            "voice" | "young" | "older" | "agent" | "doctor" | "captain" | "officer" | "chief" | "king" | "queen" | "self"
                        )
                })
                .any(|tok| corpus.contains(tok));
        if direct || token_hit {
            let label = if !member.actor.is_empty() {
                format!("{} ({})", member.character, member.actor)
            } else {
                member.character.clone()
            };
            if !matched.contains(&label) {
                matched.push(label);
            }
            if matched.len() >= 5 {
                break;
            }
        }
    }
    matched
}

fn spoiler_cap_badge(ctx: &EpisodeContext, position_sec: f64) -> String {
    let tc = format_timecode(position_sec);
    match (ctx.season, ctx.episode) {
        (Some(s), Some(e)) => format!("S{s:02}E{e:02} · {tc}"),
        _ => tc,
    }
}

fn build_deterministic_answer(
    mode: &str,
    ctx: &EpisodeContext,
    cast: &[CastMember],
    recent_lines: &[SubtitleCue],
    mentioned_chars: &[String],
    question: Option<&str>,
    has_frame: bool,
    ai_configured: bool,
) -> String {
    let heading = match (ctx.season, ctx.episode, ctx.episode_title.as_deref()) {
        (Some(s), Some(e), Some(ep_t)) if !ep_t.is_empty() => {
            format!("{} — S{s:02}E{e:02} \"{ep_t}\"", ctx.title)
        }
        (Some(s), Some(e), _) => format!("{} — S{s:02}E{e:02}", ctx.title),
        _ => ctx.title.clone(),
    };

    match mode {
        "ocr" => {
            let sign_lines: Vec<&str> = recent_lines
                .iter()
                .filter(|c| c.text.contains('[') || (c.text.chars().any(|ch| ch.is_uppercase()) && c.text.len() <= 60))
                .map(|c| c.text.as_str())
                .collect();
            let mut parts = Vec::new();
            if has_frame && !ai_configured {
                parts.push(format!(
                    "Captured the paused frame from {heading}. Add a Gemini API key in Settings to run live multimodal OCR and translation on on-screen signs."
                ));
            } else if !has_frame {
                parts.push(format!(
                    "No paused frame was attached for {heading}. Capture a frame in the player to read and translate on-screen signs."
                ));
            } else {
                parts.push(format!(
                    "Live OCR for {heading} is temporarily unavailable; showing spoiler-safe subtitle context instead."
                ));
            }
            if !sign_lines.is_empty() {
                parts.push(format!(
                    "Recent subtitle text: {}",
                    sign_lines.into_iter().rev().take(3).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" | ")
                ));
            }
            parts.join(" ")
        }
        "ask" => {
            let q = question.unwrap_or("").trim();
            let q_low = q.to_ascii_lowercase();
            let mut parts = Vec::new();
            if !q_low.is_empty() {
                let matching_cast: Vec<String> = cast
                    .iter()
                    .filter(|m| {
                        (!m.character.is_empty() && q_low.contains(&m.character.to_ascii_lowercase()))
                            || (!m.actor.is_empty() && q_low.contains(&m.actor.to_ascii_lowercase()))
                            || m.character
                                .split_whitespace()
                                .any(|w| w.len() >= 4 && q_low.contains(&w.to_ascii_lowercase()))
                    })
                    .take(3)
                    .map(|m| {
                        if m.character.is_empty() {
                            m.actor.clone()
                        } else {
                            format!("{} is played by {}", m.character, m.actor)
                        }
                    })
                    .collect();
                if !matching_cast.is_empty() {
                    parts.push(format!("Cast match: {}.", matching_cast.join("; ")));
                }
            }
            if parts.is_empty() && !ctx.overview.is_empty() {
                parts.push(format!("Spoiler-free context for {heading}: {}", ctx.overview));
            }
            if !recent_lines.is_empty() {
                let tail: Vec<&str> = recent_lines
                    .iter()
                    .rev()
                    .take(2)
                    .map(|c| c.text.as_str())
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                parts.push(format!("Most recent dialogue: \"{}\"", tail.join(" / ")));
            }
            if !ai_configured {
                parts.push(
                    "Configure a Gemini API key in Settings for full spoiler-free Q&A grounded in the paused frame."
                        .to_string(),
                );
            }
            parts.join(" ")
        }
        _ => {
            let mut parts = Vec::new();
            if !ctx.overview.is_empty() {
                parts.push(format!("{heading}: {}", ctx.overview));
            } else {
                parts.push(format!("Paused on {heading}."));
            }
            if !mentioned_chars.is_empty() {
                parts.push(format!(
                    "Referenced in recent dialogue: {}.",
                    mentioned_chars.join(", ")
                ));
            } else if !cast.is_empty() {
                let top: Vec<String> = cast
                    .iter()
                    .take(4)
                    .map(|c| {
                        if c.character.is_empty() {
                            c.actor.clone()
                        } else {
                            format!("{} ({})", c.character, c.actor)
                        }
                    })
                    .collect();
                parts.push(format!("Key cast: {}.", top.join(", ")));
            }
            if let Some(last) = recent_lines.last() {
                parts.push(format!(
                    "Last line ({}): \"{}\"",
                    format_timecode(last.end_sec),
                    last.text
                ));
            }
            if !ctx.mind_lens_themes.is_empty() {
                parts.push(format!("Themes: {}.", ctx.mind_lens_themes.join(" · ")));
            }
            parts.join(" ")
        }
    }
}

/// Pure deterministic X-Ray payload builder used both for offline/no-key mode and as the
/// guaranteed baseline when an AI request fails or times out.
pub fn build_deterministic_xray_payload(
    mode: &str,
    ctx: &EpisodeContext,
    cast: &[CastMember],
    window_cues: &[SubtitleCue],
    position_sec: f64,
    question: Option<&str>,
    has_frame: bool,
    subtitle_source: &str,
    ai_configured: bool,
) -> Value {
    let pos = clamp_position(position_sec);
    let recent_slice: Vec<SubtitleCue> = if window_cues.len() > MAX_RECENT_RETURNED_LINES {
        window_cues[window_cues.len() - MAX_RECENT_RETURNED_LINES..].to_vec()
    } else {
        window_cues.to_vec()
    };
    let mentioned = detect_mentioned_characters(cast, &recent_slice);
    let answer = build_deterministic_answer(
        mode,
        ctx,
        cast,
        &recent_slice,
        &mentioned,
        question,
        has_frame,
        ai_configured,
    );

    let recent_json: Vec<Value> = recent_slice
        .iter()
        .map(|c| {
            json!({
                "startSec": (c.start_sec * 10.0).round() / 10.0,
                "endSec": (c.end_sec * 10.0).round() / 10.0,
                "timecode": format_timecode(c.start_sec),
                "text": c.text,
            })
        })
        .collect();

    json!({
        "ok": true,
        "mode": mode,
        "title": ctx.title,
        "kind": ctx.kind,
        "year": ctx.year,
        "positionSec": (pos * 10.0).round() / 10.0,
        "timecode": format_timecode(pos),
        "spoilerCap": spoiler_cap_badge(ctx, pos),
        "episodeContext": {
            "title": ctx.title,
            "kind": ctx.kind,
            "year": ctx.year,
            "season": ctx.season,
            "episode": ctx.episode,
            "episodeTitle": ctx.episode_title,
            "overview": ctx.overview,
            "genres": ctx.genres,
            "director": ctx.director,
            "airDate": ctx.air_date,
            "stillUrl": ctx.still_url,
            "mindLensVerdict": ctx.mind_lens_verdict,
            "mindLensThemes": ctx.mind_lens_themes,
        },
        "cast": cast,
        "recentDialogue": recent_json,
        "dialogueTotalInWindow": window_cues.len(),
        "subtitleSource": subtitle_source,
        "hasFrame": has_frame,
        "onScreenCharacters": mentioned,
        "ocrText": Value::Null,
        "ocrTranslation": Value::Null,
        "sceneMood": Value::Null,
        "answer": answer,
        "aiUsed": false,
        "aiConfigured": ai_configured,
        "aiError": Value::Null,
    })
}

fn build_gemini_xray_prompts(
    mode: &str,
    ctx: &EpisodeContext,
    cast: &[CastMember],
    window_cues: &[SubtitleCue],
    position_sec: f64,
    question: Option<&str>,
    has_frame: bool,
) -> (String, String) {
    let badge = spoiler_cap_badge(ctx, position_sec);
    let system_instruction = format!(
        concat!(
            "You are Phosphor TV's Spoiler-Free Pause X-Ray assistant. ",
            "HARD SPOILER RULE: The viewer is watching \"{title}\" and is currently paused at {badge}. ",
            "You MUST NEVER reveal, hint at, foreshadow, or reference ANY plot events, character deaths, ",
            "betrayals, twists, identities, or outcomes occurring AFTER {badge} (including later scenes ",
            "in this title or any future episodes/seasons). ",
            "Base your response strictly on the provided spoiler-safe context, recent dialogue up to {badge}, ",
            "the attached paused frame (if present), and universally established non-spoiler character introductions prior to this point. ",
            "Respond ONLY as valid JSON with keys: ",
            "answer (string, concise 2-4 sentences), ",
            "onScreenCharacters (array of strings, max 5), ",
            "ocrText (string or null), ",
            "ocrTranslation (string or null), ",
            "sceneMood (string or null, 2-5 words)."
        ),
        title = ctx.title,
        badge = badge,
    );

    let cast_lines: Vec<String> = cast
        .iter()
        .take(10)
        .map(|c| {
            if c.character.is_empty() {
                format!("- {} ({})", c.actor, c.known_for)
            } else {
                format!("- {} — played by {} ({})", c.character, c.actor, c.known_for)
            }
        })
        .collect();

    let dialogue_slice = if window_cues.len() > MAX_PROMPT_DIALOGUE_LINES {
        &window_cues[window_cues.len() - MAX_PROMPT_DIALOGUE_LINES..]
    } else {
        window_cues
    };
    let dialogue_lines: Vec<String> = dialogue_slice
        .iter()
        .map(|c| format!("[{}] {}", format_timecode(c.start_sec), c.text))
        .collect();

    let task = match mode {
        "ocr" => {
            if has_frame {
                "TASK (OCR): Read any visible on-screen text, signs, notes, documents, chyrons, or foreign-language captions in the attached paused frame. Put the transcribed text in `ocrText`, an English translation in `ocrTranslation` (or null if already English), and a concise spoiler-free explanation in `answer`."
            } else {
                "TASK (OCR): No frame image was attached; summarize any sign/caption text visible in recent dialogue and explain that a paused frame is needed for visual OCR."
            }
        }
        "ask" => "TASK (ASK): Answer the viewer's question below concisely and strictly without spoilers beyond the current pause timestamp.",
        _ => "TASK (SCENE): Identify who is likely on screen (matching the paused frame if attached and recent dialogue against the cast list) and concisely summarize what is happening right now without any future spoilers.",
    };

    let mut prompt = String::with_capacity(2048);
    prompt.push_str(task);
    prompt.push_str("\n\n");
    prompt.push_str(&format!("Title: {} ({:?})\n", ctx.title, ctx.year));
    prompt.push_str(&format!("Media Kind: {}\n", ctx.kind));
    if let (Some(sn), Some(en)) = (ctx.season, ctx.episode) {
        prompt.push_str(&format!(
            "Current Episode: S{sn:02}E{en:02} {}\n",
            ctx.episode_title.as_deref().unwrap_or("")
        ));
    }
    prompt.push_str(&format!("Pause Position: {}\n", format_timecode(position_sec)));
    if !ctx.genres.is_empty() {
        prompt.push_str(&format!("Genres: {}\n", ctx.genres.join(", ")));
    }
    if !ctx.overview.is_empty() {
        prompt.push_str(&format!("Spoiler-Safe Synopsis: {}\n", ctx.overview));
    }
    if !ctx.mind_lens_themes.is_empty() {
        prompt.push_str(&format!(
            "High-Level Themes: {}\n",
            ctx.mind_lens_themes.join(", ")
        ));
    }
    if !cast_lines.is_empty() {
        prompt.push_str("\nCast:\n");
        prompt.push_str(&cast_lines.join("\n"));
        prompt.push('\n');
    }
    if !dialogue_lines.is_empty() {
        prompt.push_str("\nRecent Spoiler-Safe Dialogue (strictly up to current pause position):\n");
        prompt.push_str(&dialogue_lines.join("\n"));
        prompt.push('\n');
    }
    if mode == "ask" {
        if let Some(q) = question.map(str::trim).filter(|q| !q.is_empty()) {
            prompt.push_str(&format!("\nViewer Question: {q}\n"));
        }
    }

    (system_instruction, prompt)
}

async fn call_gemini_xray(
    http: &reqwest::Client,
    gemini_key: &str,
    system_instruction: &str,
    prompt: &str,
    frame_b64: Option<&str>,
) -> Result<AiXrayOutcome, String> {
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent?key={}",
        enc(gemini_key)
    );

    let mut parts = vec![json!({ "text": prompt })];
    if let Some(b64) = frame_b64 {
        parts.push(json!({
            "inline_data": {
                "mime_type": "image/jpeg",
                "data": b64
            }
        }));
    }

    let body = json!({
        "systemInstruction": {
            "parts": [{ "text": system_instruction }]
        },
        "contents": [{
            "role": "user",
            "parts": parts
        }],
        "generationConfig": {
            "responseMimeType": "application/json",
            "temperature": 0.2,
            "maxOutputTokens": 650
        }
    });

    let resp = http
        .post(&url)
        .header("User-Agent", UA)
        .timeout(Duration::from_secs(GEMINI_TIMEOUT_SECS))
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Gemini request timed out (15s)".to_string()
            } else {
                "Gemini request failed".to_string()
            }
        })?;

    if !resp.status().is_success() {
        return Err(format!("Gemini HTTP {}", resp.status().as_u16()));
    }

    let val: Value = resp
        .json()
        .await
        .map_err(|_| "Gemini response JSON decode failed".to_string())?;
    let raw_text = val["candidates"][0]["content"]["parts"][0]["text"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "Gemini returned empty response".to_string())?;

    let cleaned = strip_code_fences(raw_text);
    if let Ok(parsed) = serde_json::from_str::<Value>(cleaned) {
        if let Some(ans) = parsed["answer"]
            .as_str()
            .map(str::trim)
            .filter(|a| !a.is_empty())
        {
            let chars = parsed["onScreenCharacters"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string))
                        .take(5)
                        .collect()
                })
                .unwrap_or_default();
            let ocr_text = parsed["ocrText"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string);
            let ocr_translation = parsed["ocrTranslation"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string);
            let scene_mood = parsed["sceneMood"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string);
            return Ok(AiXrayOutcome {
                answer: ans.to_string(),
                on_screen_characters: chars,
                ocr_text,
                ocr_translation,
                scene_mood,
            });
        }
    }

    Ok(AiXrayOutcome {
        answer: cleaned.chars().take(1200).collect(),
        on_screen_characters: Vec::new(),
        ocr_text: None,
        ocr_translation: None,
        scene_mood: None,
    })
}

async fn call_gemini_song(
    http: &reqwest::Client,
    gemini_key: &str,
    ctx: &EpisodeContext,
    position_sec: f64,
    lyric_snippet: &str,
    music_cues: &[MusicCue],
) -> Result<AiSongOutcome, String> {
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent?key={}",
        enc(gemini_key)
    );

    let cue_lines: Vec<String> = music_cues
        .iter()
        .take(10)
        .map(|c| format!("[{}] {}", format_timecode(c.start_sec), c.raw_text))
        .collect();

    let system_instruction = concat!(
        "You identify songs playing in movies and TV episodes from subtitle lyric snippets and soundtrack context. ",
        "Never include plot spoilers. If you are not reasonably confident of the song, set found=false rather than guessing. ",
        "Respond ONLY with valid JSON: {found: bool, title: string|null, artist: string|null, confidence: \"high\"|\"medium\"|\"low\", note: string|null}."
    );

    let ep_part = match (ctx.season, ctx.episode, ctx.episode_title.as_deref()) {
        (Some(sn), Some(en), Some(et)) => format!(" S{sn:02}E{en:02} \"{et}\""),
        (Some(sn), Some(en), None) => format!(" S{sn:02}E{en:02}"),
        _ => String::new(),
    };
    let composers_line = if ctx.composers.is_empty() {
        String::new()
    } else {
        format!("Composers/Music: {}\n", ctx.composers.join(", "))
    };
    let prompt = format!(
        "Title: {} ({:?}){}\nTimestamp: {}\n{}Lyric Snippet: {}\nMusical Subtitle Cues:\n{}",
        ctx.title,
        ctx.year,
        ep_part,
        format_timecode(position_sec),
        composers_line,
        lyric_snippet,
        cue_lines.join("\n")
    );

    let body = json!({
        "systemInstruction": {
            "parts": [{ "text": system_instruction }]
        },
        "contents": [{
            "role": "user",
            "parts": [{ "text": prompt }]
        }],
        "generationConfig": {
            "responseMimeType": "application/json",
            "temperature": 0.1,
            "maxOutputTokens": 260
        }
    });

    let resp = http
        .post(&url)
        .header("User-Agent", UA)
        .timeout(Duration::from_secs(GEMINI_TIMEOUT_SECS))
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Gemini song lookup timed out (15s)".to_string()
            } else {
                "Gemini song lookup failed".to_string()
            }
        })?;

    if !resp.status().is_success() {
        return Err(format!("Gemini HTTP {}", resp.status().as_u16()));
    }

    let val: Value = resp
        .json()
        .await
        .map_err(|_| "Gemini song JSON decode failed".to_string())?;
    let raw_text = val["candidates"][0]["content"]["parts"][0]["text"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "Gemini returned empty song response".to_string())?;

    let parsed: Value = serde_json::from_str(strip_code_fences(raw_text))
        .map_err(|_| "Gemini song payload was not valid JSON".to_string())?;

    let title = parsed["title"]
        .as_str()
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_string);
    let artist = parsed["artist"]
        .as_str()
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_string);
    let found = parsed["found"].as_bool().unwrap_or(false) && title.is_some();
    let confidence = match parsed["confidence"].as_str().unwrap_or("low") {
        "high" => "high",
        "medium" => "medium",
        _ => "low",
    }
    .to_string();
    let note = parsed["note"]
        .as_str()
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_string);

    Ok(AiSongOutcome {
        found,
        title,
        artist,
        confidence,
        note,
    })
}

fn check_audio_slice_readiness(
    is_series: bool,
    req_id: i64,
    canonical_id: i64,
    resolved_ep_id: Option<i64>,
    ext_hint: &str,
    position_sec: f64,
) -> Value {
    let pos = clamp_position(position_sec);
    let win_start = (pos - SONG_SCAN_RADIUS_SEC).max(0.0);
    let win_end = pos + SONG_SCAN_RADIUS_SEC;

    let disk_enabled = crate::disk_spool::is_enabled();
    let mut cached_bytes: Option<u64> = None;
    let mut disk_cache_hit = false;

    if disk_enabled {
        let prefix = if is_series { "series" } else { "movie" };
        let mut candidate_ids: Vec<i64> = Vec::new();
        if let Some(eid) = resolved_ep_id {
            candidate_ids.push(eid);
        }
        if !candidate_ids.contains(&req_id) {
            candidate_ids.push(req_id);
        }
        if !is_series && !candidate_ids.contains(&canonical_id) {
            candidate_ids.push(canonical_id);
        }

        let mut exts: Vec<&str> = Vec::new();
        let trimmed_ext = ext_hint.trim();
        if !trimmed_ext.is_empty() {
            exts.push(trimmed_ext);
        }
        for e in ["mkv", "mp4", "ts"] {
            if !exts.contains(&e) {
                exts.push(e);
            }
        }

        'probe: for cid in candidate_ids {
            for ext in &exts {
                let synthetic_path = format!("/{prefix}/{cid}.{ext}");
                let key = crate::disk_spool::key_for_url(&synthetic_path);
                if let Some(total) = crate::disk_spool::known_total(&key) {
                    cached_bytes = Some(total);
                    disk_cache_hit = true;
                    break 'probe;
                }
            }
        }
    }

    let active_meta = crate::spool::active_meta();
    let active_spool = active_meta.is_some();
    let active_spool_eof = active_meta.as_ref().is_some_and(|(_, _, _, eof)| *eof);
    let active_total_bytes = active_meta.as_ref().map(|(_, _, total, _)| *total);
    let disk_stats = crate::disk_spool::stats();

    json!({
        "diskSpoolEnabled": disk_enabled,
        "diskCacheHit": disk_cache_hit,
        "diskUsedMB": disk_stats["usedMB"].as_u64().unwrap_or(0),
        "cachedBytes": cached_bytes.or(active_total_bytes),
        "activeSpool": active_spool,
        "activeSpoolEof": active_spool_eof,
        "ready": disk_cache_hit || active_spool,
        "windowSec": [
            (win_start * 10.0).round() / 10.0,
            (win_end * 10.0).round() / 10.0,
        ],
    })
}

/// Pause X-Ray Analysis entry point for `POST /api/xray/analyze`.
/// Always returns a rich spoiler-free payload even offline or without a Gemini API key.
pub async fn analyze(app: Arc<App>, req: XrayRequest) -> Value {
    let mode = normalize_mode(req.mode.as_deref());
    let pos_sec = clamp_position(req.position_sec);
    let clean_frame = sanitize_jpeg_b64(req.frame_jpeg_b64.as_deref());
    let has_frame = clean_frame.is_some();

    let gemini_key = app.cfg.str("geminiKey").trim().to_string();
    let ai_configured = !gemini_key.is_empty();

    let ctx = build_spoiler_free_context(
        &app,
        &req.kind,
        req.id,
        req.season,
        req.episode,
        pos_sec,
    )
    .await;

    let mut payload = build_deterministic_xray_payload(
        mode,
        &ctx.episode_ctx,
        &ctx.cast,
        &ctx.window_cues,
        pos_sec,
        req.question.as_deref(),
        has_frame,
        ctx.subtitle_source,
        ai_configured,
    );

    if ai_configured {
        let (sys_instr, prompt) = build_gemini_xray_prompts(
            mode,
            &ctx.episode_ctx,
            &ctx.cast,
            &ctx.window_cues,
            pos_sec,
            req.question.as_deref(),
            has_frame,
        );
        match call_gemini_xray(
            &app.http,
            &gemini_key,
            &sys_instr,
            &prompt,
            clean_frame.as_deref(),
        )
        .await
        {
            Ok(ai) => {
                payload["answer"] = json!(ai.answer);
                payload["aiUsed"] = json!(true);
                if !ai.on_screen_characters.is_empty() {
                    payload["onScreenCharacters"] = json!(ai.on_screen_characters);
                }
                if let Some(txt) = ai.ocr_text {
                    payload["ocrText"] = json!(txt);
                }
                if let Some(tr) = ai.ocr_translation {
                    payload["ocrTranslation"] = json!(tr);
                }
                if let Some(mood) = ai.scene_mood {
                    payload["sceneMood"] = json!(mood);
                }
            }
            Err(err_msg) => {
                payload["aiError"] = json!(err_msg);
            }
        }
    }

    payload
}

/// "What Song Is Playing?" entry point for `POST /api/xray/song`.
/// Scans ±25s subtitle cues for musical markers & lyrics, checks local spool/disk cache readiness,
/// and optionally identifies the track via Gemini Flash when a key is configured.
pub async fn identify_song(
    app: Arc<App>,
    kind: String,
    id: i64,
    position_sec: f64,
    season: Option<i32>,
    episode: Option<i32>,
) -> Value {
    let pos_sec = clamp_position(position_sec);
    let (is_series, _, _) = normalize_kind(&kind);
    let gemini_key = app.cfg.str("geminiKey").trim().to_string();
    let ai_configured = !gemini_key.is_empty();

    let ctx = build_spoiler_free_context(&app, &kind, id, season, episode, pos_sec).await;
    let music_cues = extract_music_cues(&ctx.all_cues, pos_sec);
    let lyric_snippet = build_lyric_snippet(&music_cues);
    let audio_slice = check_audio_slice_readiness(
        is_series,
        id,
        ctx.canonical_id,
        ctx.resolved_ep_id,
        &ctx.item_ext,
        pos_sec,
    );

    // Check for explicit SDH subtitle song annotation first (works 100% offline with high confidence).
    let direct_tag = music_cues.iter().find(|mc| mc.annotated_title.is_some());
    let mut found = direct_tag.is_some();
    let mut song_title = direct_tag.and_then(|mc| mc.annotated_title.clone());
    let mut song_artist = direct_tag.and_then(|mc| mc.annotated_artist.clone());
    let mut confidence = if found { "high".to_string() } else { "none".to_string() };
    let mut source = if found {
        "subtitle_annotation".to_string()
    } else if !lyric_snippet.is_empty() {
        "subtitle_lyrics".to_string()
    } else if !music_cues.is_empty() {
        "subtitle_music_cue".to_string()
    } else {
        "metadata_only".to_string()
    };
    let mut note: Option<String> = None;
    let mut ai_used = false;
    let mut ai_error: Option<String> = None;

    // If Gemini is configured and we have lyrics (or an incomplete song tag), identify via Gemini.
    if ai_configured && (!lyric_snippet.is_empty() || (found && song_artist.is_none())) {
        match call_gemini_song(
            &app.http,
            &gemini_key,
            &ctx.episode_ctx,
            pos_sec,
            &lyric_snippet,
            &music_cues,
        )
        .await
        {
            Ok(ai) => {
                ai_used = true;
                if ai.found {
                    found = true;
                    song_title = ai.title.or(song_title);
                    song_artist = ai.artist.or(song_artist);
                    confidence = ai.confidence;
                    source = "gemini_lyrics".to_string();
                }
                note = ai.note;
            }
            Err(e) => {
                ai_error = Some(e);
            }
        }
    }

    let summary = if found {
        match (&song_title, &song_artist) {
            (Some(t), Some(a)) => format!("Likely track: \"{t}\" by {a}"),
            (Some(t), None) => format!("Likely track: \"{t}\""),
            _ => "Detected musical cue near current playback position.".to_string(),
        }
    } else if !lyric_snippet.is_empty() {
        if ai_configured {
            format!("Captured lyrics near {}: \"{}\"", format_timecode(pos_sec), lyric_snippet)
        } else {
            format!(
                "Captured lyrics near {}: \"{}\" (configure Gemini API key in Settings for automatic track matching).",
                format_timecode(pos_sec),
                lyric_snippet
            )
        }
    } else if let Some(first_cue) = music_cues.first() {
        format!("Detected music cue near {}: {}", format_timecode(pos_sec), first_cue.raw_text)
    } else if !ctx.episode_ctx.composers.is_empty() {
        format!(
            "No musical subtitle cues within ±25s of {}. Score/music credits: {}.",
            format_timecode(pos_sec),
            ctx.episode_ctx.composers.join(", ")
        )
    } else {
        format!(
            "No musical subtitle cues found within ±25s of {}.",
            format_timecode(pos_sec)
        )
    };

    json!({
        "ok": true,
        "found": found,
        "title": song_title,
        "artist": song_artist,
        "confidence": confidence,
        "source": source,
        "note": note,
        "summary": summary,
        "positionSec": (pos_sec * 10.0).round() / 10.0,
        "timecode": format_timecode(pos_sec),
        "lyricSnippet": lyric_snippet,
        "musicCues": music_cues,
        "subtitleSource": ctx.subtitle_source,
        "soundtrackContext": {
            "showTitle": ctx.episode_ctx.title,
            "kind": ctx.episode_ctx.kind,
            "year": ctx.episode_ctx.year,
            "season": ctx.episode_ctx.season,
            "episode": ctx.episode_ctx.episode,
            "episodeTitle": ctx.episode_ctx.episode_title,
            "composers": ctx.episode_ctx.composers,
        },
        "audioSlice": audio_slice,
        "aiUsed": ai_used,
        "aiConfigured": ai_configured,
        "aiError": ai_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spoiler_guard_strips_future_subtitles_and_caps_window() {
        // Mix of SRT comma timestamps and VTT dot timestamps spanning before, inside, and after position_sec=300.0
        let sample_srt = "\
1
00:02:10,000 --> 00:02:14,000
Way too old dialogue outside 120s window.

2
00:03:00,000 --> 00:03:04,500
<i>Exactly at the 120s window floor.</i>

3
00:04:50,000 --> 00:04:55,000
Recent spoiler-safe line right before pause.

4
00:04:59,000 --> 00:05:01,500
Line finishing right at the +1.5s boundary.

5
00:05:00,500 --> 00:05:01,600
FUTURE SPOILER: crosses +1.5s end cap by 0.1s!

6
00:05:10,000 --> 00:05:14,000
FUTURE SPOILER: The butler is the secret mastermind!

7
00:15:00,000 --> 00:15:05,000
FUTURE SPOILER: Finale reveal!
";

        let all_cues = parse_subtitle_cues(sample_srt, 0.0);
        assert_eq!(all_cues.len(), 7);

        let pos = 300.0;
        let safe = filter_spoiler_free_cues(&all_cues, pos);

        assert_eq!(safe.len(), 3, "only cues within [180.0, 301.5] may pass");
        assert_eq!(safe[0].text, "Exactly at the 120s window floor.");
        assert_eq!(safe[1].text, "Recent spoiler-safe line right before pause.");
        assert_eq!(safe[2].text, "Line finishing right at the +1.5s boundary.");

        for cue in &safe {
            assert!(
                cue.end_sec <= pos + SPOILER_LEAD_ALLOWANCE_SEC,
                "future cue leaked past +1.5s: {:?}",
                cue
            );
            assert!(
                cue.start_sec >= pos - RECENT_DIALOGUE_WINDOW_SEC,
                "stale cue leaked outside 120s window: {:?}",
                cue
            );
            assert!(
                !cue.text.contains("FUTURE SPOILER"),
                "spoiler text must never appear in filtered cues"
            );
        }
    }

    #[test]
    fn extract_music_cues_detects_lyrics_and_song_tags() {
        let vtt = "\
WEBVTT

00:00:10.000 --> 00:00:14.000
♪ Early intro song far outside ±25s window ♪

00:01:40.000 --> 00:01:44.000
Regular spoken dialogue should be ignored.

00:01:45.000 --> 00:01:49.000
[\"Running Up That Hill\" by Kate Bush playing]

00:01:52.000 --> 00:01:57.000
♪ And if I only could ♪

00:01:58.000 --> 00:02:03.000
♫ I'd make a deal with God ♫

00:02:05.000 --> 00:02:09.000
[dramatic synth music swells]

00:02:50.000 --> 00:02:54.000
♪ Future song far outside ±25s window ♪
";
        let cues = parse_subtitle_cues(vtt, 0.0);
        let found = extract_music_cues(&cues, 120.0); // ±25s => [95.0, 145.0]

        assert_eq!(found.len(), 4, "expected 1 song tag + 2 lyric cues + 1 music cue inside [95, 145]");
        assert_eq!(found[0].marker_kind, "song_tag");
        assert_eq!(found[0].annotated_title.as_deref(), Some("Running Up That Hill"));
        assert_eq!(found[0].annotated_artist.as_deref(), Some("Kate Bush"));

        assert_eq!(found[1].marker_kind, "lyric");
        assert_eq!(found[1].lyrics, "And if I only could");
        assert_eq!(found[2].marker_kind, "lyric");
        assert_eq!(found[2].lyrics, "I'd make a deal with God");
        assert_eq!(found[3].marker_kind, "music_cue");

        let snippet = build_lyric_snippet(&found);
        assert!(snippet.contains("And if I only could"));
        assert!(snippet.contains("I'd make a deal with God"));
        assert!(!snippet.contains("Early intro"));
        assert!(!snippet.contains("Future song"));
    }

    #[test]
    fn deterministic_fallback_payload_includes_cast_and_recent_lines() {
        let ep_ctx = EpisodeContext {
            title: "Severance".into(),
            kind: "series".into(),
            year: Some(2022),
            season: Some(1),
            episode: Some(3),
            episode_title: Some("In Perpetuity".into()),
            overview: "Mark takes the team on a field trip to the Perpetuity Wing.".into(),
            genres: vec!["Drama".into(), "Mystery".into(), "Sci-Fi".into()],
            director: "Ben Stiller".into(),
            composers: vec!["Theodore Shapiro".into()],
            air_date: "2022-02-25".into(),
            still_url: "https://image.tmdb.org/t/p/w500/still.jpg".into(),
            mind_lens_themes: vec!["Corporate Alienation".into(), "Identity Split".into()],
            mind_lens_verdict: Some("High Substance".into()),
        };

        let cast = vec![
            CastMember {
                character: "Mark Scout".into(),
                actor: "Adam Scott".into(),
                profile_path: "/adam.jpg".into(),
                headshot_url: tmdb_img("/adam.jpg", "w185"),
                known_for: "Acting".into(),
                person_id: Some(36801),
                order: 0,
            },
            CastMember {
                character: "Helly Riggs".into(),
                actor: "Britt Lower".into(),
                profile_path: "/britt.jpg".into(),
                headshot_url: tmdb_img("/britt.jpg", "w185"),
                known_for: "Acting".into(),
                person_id: Some(12345),
                order: 1,
            },
        ];

        // 10 spoiler-safe cues -> deterministic payload should cap recentDialogue to the last 8
        let mut window_cues = Vec::new();
        for idx in 0..10 {
            let start = 500.0 + (idx as f64) * 5.0;
            let text = if idx == 9 {
                "Mark, why did Helly try to leave through the stairwell?".to_string()
            } else {
                format!("Dialogue line number {}", idx + 1)
            };
            window_cues.push(SubtitleCue {
                start_sec: start,
                end_sec: start + 3.0,
                text,
            });
        }

        let scene_out = build_deterministic_xray_payload(
            "scene",
            &ep_ctx,
            &cast,
            &window_cues,
            550.0,
            None,
            false,
            "cached_vtt",
            false,
        );

        assert_eq!(scene_out["ok"], true);
        assert_eq!(scene_out["aiUsed"], false);
        assert_eq!(scene_out["spoilerCap"], "S01E03 · 09:10");
        assert_eq!(scene_out["episodeContext"]["episodeTitle"], "In Perpetuity");
        assert_eq!(
            scene_out["episodeContext"]["overview"],
            "Mark takes the team on a field trip to the Perpetuity Wing."
        );

        let out_cast = scene_out["cast"].as_array().expect("cast array");
        assert_eq!(out_cast.len(), 2);
        assert_eq!(out_cast[0]["character"], "Mark Scout");
        assert_eq!(out_cast[0]["actor"], "Adam Scott");
        assert_eq!(out_cast[0]["headshotUrl"], "https://image.tmdb.org/t/p/w185/adam.jpg");

        let out_lines = scene_out["recentDialogue"].as_array().expect("recentDialogue array");
        assert_eq!(out_lines.len(), MAX_RECENT_RETURNED_LINES);
        assert_eq!(out_lines[0]["text"], "Dialogue line number 3");
        assert_eq!(
            out_lines[7]["text"],
            "Mark, why did Helly try to leave through the stairwell?"
        );

        let answer = scene_out["answer"].as_str().expect("answer string");
        assert!(answer.contains("Severance"));
        assert!(answer.contains("Mark Scout"));
        assert!(answer.contains("Corporate Alienation"));

        // Verify "ask" and "ocr" modes also return helpful offline answers
        let ask_out = build_deterministic_xray_payload(
            "ask",
            &ep_ctx,
            &cast,
            &window_cues,
            550.0,
            Some("Who plays Mark Scout?"),
            false,
            "cached_vtt",
            false,
        );
        assert!(ask_out["answer"].as_str().unwrap().contains("Adam Scott"));

        let ocr_out = build_deterministic_xray_payload(
            "ocr",
            &ep_ctx,
            &cast,
            &window_cues,
            550.0,
            None,
            true,
            "cached_vtt",
            false,
        );
        assert_eq!(ocr_out["hasFrame"], true);
        assert!(ocr_out["answer"].as_str().unwrap().contains("Gemini API key"));
    }
}
