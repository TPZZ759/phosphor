// Extra TV guide data. The provider's guide covers only a small subset of AU/regional channels, so we
// load free public XMLTV feeds (default: epgshare01 AU, or any custom `extraEpg` URLs in config.json)
// and match them to channels missing EPG data. Matched channels get the extra guide's id ("x:<id>"),
// so the guide, now/next, Tonight and sports pages all pick it up automatically.
use crate::app::App;
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

pub const DEFAULT_SOURCES: &[&str] = &["https://epgshare01.online/epgshare01/epg_ripper_AU1.xml.gz"];

pub fn files(data: &Path) -> Vec<PathBuf> {
    let dir = data.join("raw");
    let mut v: Vec<PathBuf> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("epgx_") && n.ends_with(".xml"))).collect();
    v.sort(); v
}

fn has_custom_sources(app: &App) -> bool {
    app.cfg.get("extraEpg").as_array().map_or(false, |a| !a.is_empty())
}

fn sources(app: &App) -> Vec<String> {
    let c = app.cfg.get("extraEpg");
    c.as_array()
        .filter(|a| !a.is_empty())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_else(|| DEFAULT_SOURCES.iter().map(|s| s.to_string()).collect())
}

/// Download the extra guides (at most every 12 h). Returns true if anything changed.
pub async fn refresh(app: &App) -> bool {
    let mut changed = false;
    for (i, url) in sources(app).iter().enumerate() {
        let dest = app.data.join("raw").join(format!("epgx_{i}.xml"));
        let age = std::fs::metadata(&dest).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()).unwrap_or(u64::MAX);
        if age < 12 * 3600 { continue; }
        let Ok(r) = app.http.get(url).timeout(std::time::Duration::from_secs(120)).send().await else { continue };
        if !r.status().is_success() { continue; }
        let Ok(bytes) = r.bytes().await else { continue };
        let xml = if bytes.starts_with(&[0x1f, 0x8b]) {
            use std::io::Read; let mut s = String::new();
            if flate2::read::GzDecoder::new(&bytes[..]).read_to_string(&mut s).is_err() { continue; } s
        } else { String::from_utf8_lossy(&bytes).to_string() };
        if !xml.contains("<programme") { continue; }
        if crate::store::atomic_write(&dest, xml.as_bytes()).is_ok() {
            changed = true;
            println!("[epgx] updated {url}");
        }
    }
    changed
}

/// Normalise a channel name for matching: lower case, no country prefix, quality tags or punctuation.
pub fn norm(n: &str) -> String {
    let mut t = n.to_lowercase();
    t = crate::re!(r"^\s*[a-z]{2,3}\s*[:|]\s*").replace(&t, "").to_string();
    t = crate::re!(r"\((nz|au|uk|us|ca)\)|\b(hd|fhd|uhd|4k|sd|raw|\d{2}\s?fps)\b|ᴴᴰ|ᶠᴴᴰ|ᵁᴴᴰ|ᴿᴬᵂ|◉|[⁰¹²³⁴⁵⁶⁷⁸⁹ᶠᵖˢ]").replace_all(&t, " ").to_string();
    t = crate::re!(r"\bchannel\s*(\d)").replace_all(&t, "$1").to_string();
    t = crate::re!(r"[^a-z0-9+ ]").replace_all(&t, " ").to_string();
    crate::re!(r"\s+").replace_all(t.trim(), " ").to_string()
}

const AU_ALIASES: &[(&str, &str)] = &[
    ("fox sports 501", "fox cricket"), ("fox sports 502", "fox league"),
    ("fox sports 504", "fox footy"), ("fox sports 507", "fox sports more"),
    ("espn 1", "espn"), ("espn 2", "espn2"), ("sbs", "sbs"),
    ("racing", "racing com"), ("10", "10"), ("abc news australia", "abc news"),
];

fn infer_epg_country(ch_id: &str, source_hint: &str) -> String {
    if let Some(c) = crate::re!(r"(?i)\.(au|nz|uk|gb|us|ca|ie|de|fr|es|it|nl|se|no|dk)(?:\d|\b|$)").captures(ch_id) {
        let code = c[1].to_uppercase();
        return if code == "GB" { "UK".to_string() } else { code };
    }
    if let Some(c) = crate::re!(r"(?i)[/_-](AU|NZ|UK|GB|US|CA|IE|DE|FR|ES|IT|NL)\d*(?:\.|_|$)").captures(source_hint) {
        let code = c[1].to_uppercase();
        return if code == "GB" { "UK".to_string() } else { code };
    }
    String::new()
}

fn channel_country(title: &str, cat_name: &str) -> String {
    let from_cat = crate::guide::country_tag(cat_name);
    if !from_cat.is_empty() { return from_cat; }
    crate::guide::country_tag(title)
}

#[derive(Default)]
struct ChannelIndex {
    names_any: HashMap<String, String>,
    compact_any: HashMap<String, String>,
    names_by_cc: HashMap<(String, String), String>,
    compact_by_cc: HashMap<(String, String), String>,
    known_ccs: HashSet<String>,
}

impl ChannelIndex {
    fn insert(&mut self, cid: &str, cc: &str, dn: String) {
        if dn.is_empty() {
            return;
        }
        let compact = dn.replace(' ', "");
        self.names_any.entry(dn.clone()).or_insert_with(|| cid.to_string());
        if !compact.is_empty() {
            self.compact_any.entry(compact.clone()).or_insert_with(|| cid.to_string());
        }
        if !cc.is_empty() {
            self.known_ccs.insert(cc.to_string());
            self.names_by_cc.entry((cc.to_string(), dn)).or_insert_with(|| cid.to_string());
            if !compact.is_empty() {
                self.compact_by_cc.entry((cc.to_string(), compact)).or_insert_with(|| cid.to_string());
            }
        }
    }

    fn lookup<'a>(&'a self, ch_cc: &str, is_anz: bool, national: bool, n: &str, tries: &[String]) -> Option<&'a String> {
        let compact = if national { String::new() } else { n.replace(' ', "") };
        if !ch_cc.is_empty() {
            if let Some(hit) = tries.iter().find_map(|t| self.names_by_cc.get(&(ch_cc.to_string(), t.clone()))) {
                return Some(hit);
            }
            if !national && !compact.is_empty() {
                if let Some(hit) = self.compact_by_cc.get(&(ch_cc.to_string(), compact.clone())) {
                    return Some(hit);
                }
            }
        }
        if is_anz || ch_cc.is_empty() || !self.known_ccs.contains(ch_cc) {
            if let Some(hit) = tries.iter().find_map(|t| self.names_any.get(t)) {
                return Some(hit);
            }
            if !national && !compact.is_empty() {
                return self.compact_any.get(&compact);
            }
        }
        None
    }
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut i = 0;
    let end = hay.len() - needle.len();
    while i <= end {
        if hay[i] == first && &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn extract_channel_id(open_tag: &str) -> Option<String> {
    let c = crate::re!(r#"(?i)\bid\s*=\s*(?:"([^"]+)"|'([^']+)')"#).captures(open_tag)?;
    let raw = c.get(1).or_else(|| c.get(2))?.as_str();
    let cid = crate::sports::decode_xml_entities(raw);
    (!cid.is_empty()).then_some(cid)
}

/// Stream-parse `<channel id="...">...</channel>` blocks from an XMLTV reader without loading
/// the full 100+ MB file into RAM.
fn parse_channels_reader<R: Read>(mut reader: R, src_hint: &str, index: &mut ChannelIndex) {
    const OPEN: &[u8] = b"<channel";
    const CLOSE: &[u8] = b"</channel>";
    const MAX_BLOCK: usize = 64 * 1024;
    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut chunk = [0u8; 64 * 1024];
    let mut eof = false;

    loop {
        if !eof {
            match reader.read(&mut chunk) {
                Ok(0) => eof = true,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
        }

        let mut cursor = 0usize;
        while cursor < buf.len() {
            let Some(rel_open) = find_bytes(&buf[cursor..], OPEN) else {
                let keep = if eof { 0 } else { (OPEN.len() - 1).min(buf.len() - cursor) };
                cursor = buf.len() - keep;
                break;
            };
            let open_pos = cursor + rel_open;
            let after_open = open_pos + OPEN.len();
            if after_open >= buf.len() {
                cursor = if eof { buf.len() } else { open_pos };
                break;
            }
            let delim = buf[after_open];
            if !matches!(delim, b' ' | b'\t' | b'\r' | b'\n' | b'>') {
                cursor = after_open;
                continue;
            }

            let mut tag_end = None;
            let mut in_quote: u8 = 0;
            let mut j = after_open;
            while j < buf.len() {
                let b = buf[j];
                if in_quote != 0 {
                    if b == in_quote { in_quote = 0; }
                } else if b == b'"' || b == b'\'' {
                    in_quote = b;
                } else if b == b'>' {
                    tag_end = Some(j);
                    break;
                }
                j += 1;
            }
            let Some(gt_pos) = tag_end else {
                cursor = if eof || buf.len() - open_pos > MAX_BLOCK { buf.len() } else { open_pos };
                break;
            };

            if gt_pos > open_pos && buf[gt_pos - 1] == b'/' {
                cursor = gt_pos + 1;
                continue;
            }

            let Some(rel_close) = find_bytes(&buf[gt_pos + 1..], CLOSE) else {
                cursor = if eof || buf.len() - open_pos > MAX_BLOCK { buf.len() } else { open_pos };
                break;
            };
            let close_pos = gt_pos + 1 + rel_close;

            let open_str = String::from_utf8_lossy(&buf[open_pos..=gt_pos]);
            if let Some(cid) = extract_channel_id(&open_str) {
                let cc = infer_epg_country(&cid, src_hint);
                let body = String::from_utf8_lossy(&buf[gt_pos + 1..close_pos]);
                for d in crate::re!(r"(?is)<display-name[^>]*>([\s\S]*?)</display-name>").captures_iter(&body) {
                    let dn = norm(&crate::sports::decode_xml_entities(&d[1]));
                    index.insert(&cid, &cc, dn);
                }
            }

            cursor = close_pos + CLOSE.len();
        }

        if cursor > 0 {
            buf.drain(..cursor);
        }
        if eof {
            break;
        }
    }
}

/// Map provider stream id -> "x:<extra guide channel id>" for channels missing EPG.
/// When only the default AU feed is active, matches AU/NZ channels; when custom `extraEpg` URLs
/// are configured, generalizes to ALL English/sports channels missing EPG (matching country first).
pub fn compute(app: &App) -> HashMap<i64, String> {
    let custom = has_custom_sources(app);
    let src_urls = sources(app);
    let city = { let c = app.cfg.str("city"); if c.is_empty() { "sydney".to_string() } else { c.to_lowercase() } };
    let mut index = ChannelIndex::default();

    for (idx, f) in files(&app.data).iter().enumerate() {
        let src_hint = src_urls.get(idx).map(String::as_str).unwrap_or("");
        let Ok(file) = std::fs::File::open(f) else { continue };
        parse_channels_reader(BufReader::with_capacity(64 * 1024, file), src_hint, &mut index);
    }
    if index.names_any.is_empty() { return HashMap::new(); }

    let cat = app.catalog();
    let have = app.epg.read().unwrap().clone();
    let mut out = HashMap::new();

    for ch in cat.live.iter() {
        let cname = cat.cat_name("live", &ch.cat);
        let ch_cc = channel_country(&ch.title, &cname);
        let is_anz = ch_cc == "AU" || ch_cc == "NZ" || crate::re!(r"(?i)^(AU|NZ)\s*\|").is_match(&cname);
        if !custom && !is_anz { continue; }
        if custom && !is_anz && !ch.en && !ch.sport { continue; }
        if !ch.epg.is_empty() && !ch.epg.starts_with("x:") && have.get(&ch.epg).map_or(false, |l| !l.is_empty()) {
            continue;
        }

        let mut n = norm(&ch.title);
        if is_anz {
            // "9NOW 9GEM (NSW)" -> "9gem sydney": streaming-service prefixes off, states -> capital cities
            n = crate::re!(r"^(9now|7plus|10play|abc iview|sbs on demand)\s+").replace(&n, "").to_string();
            for (st, c) in [("nsw", "sydney"), ("vic", "melbourne"), ("qld", "brisbane"), ("wa", "perth"), ("sa", "adelaide"), ("tas", "hobart"), ("act", "canberra"), ("nt", "darwin")] {
                n = crate::re!(r"\b(nsw|vic|qld|wa|sa|tas|act|nt)\b")
                    .replace(&n, |m: &regex::Captures| if &m[1] == st { c.to_string() } else { m[0].to_string() })
                    .to_string();
            }
            for (a, b) in AU_ALIASES { if n == *a { n = b.to_string(); } }
        }
        let national = n.ends_with(" national");
        let base = n.trim_end_matches(" national").to_string();
        let tries = if is_anz {
            vec![n.clone(), format!("{base} {city}"), base.clone(), base.replace(' ', ""), format!("{} {city}", base.replace(' ', ""))]
        } else {
            vec![n.clone(), base.clone(), base.replace(' ', "")]
        };

        if let Some(id) = index.lookup(&ch_cc, is_anz, national, &n, &tries) {
            out.insert(ch.id, format!("x:{id}"));
        }
    }
    out
}

pub fn alias_path(data: &Path) -> PathBuf { data.join("epg-alias.json") }
pub fn load_aliases(data: &Path) -> HashMap<i64, String> {
    std::fs::read(alias_path(data)).ok().and_then(|b| serde_json::from_slice::<HashMap<String, String>>(&b).ok())
        .map(|m| m.into_iter().filter_map(|(k, v)| Some((k.parse().ok()?, v))).collect()).unwrap_or_default()
}
pub fn save_aliases(data: &Path, m: &HashMap<i64, String>) -> bool {
    let old = load_aliases(data);
    if &old == m { return false; }
    let s: HashMap<String, &String> = m.iter().map(|(k, v)| (k.to_string(), v)).collect();
    if let Ok(bytes) = serde_json::to_vec(&s) {
        let _ = crate::store::atomic_write(&alias_path(data), &bytes);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_channel_parser_and_o1_index_handle_small_chunks_and_compact_lookup() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<tv>
  <channel id="fox.footy.au">
    <display-name lang="en">Fox Footy HD</display-name>
    <display-name>FOX SPORTS 504</display-name>
  </channel>
  <channel id='sky.sports.uk'>
    <display-name>Sky Sports &amp; Main Event</display-name>
  </channel>
  <channel id="empty.ch" />
  <programme start="20261120120000 +0000" stop="20261120130000 +0000" channel="fox.footy.au">
    <title>AFL Replay</title>
  </programme>
</tv>"#;
        let mut idx = ChannelIndex::default();
        // Tiny 19-byte BufReader forces tags to split across reads!
        let reader = BufReader::with_capacity(19, std::io::Cursor::new(xml.as_bytes()));
        parse_channels_reader(reader, "https://example.com/epg_ripper_AU1.xml.gz", &mut idx);

        // Exact AU lookup
        let hit_au = idx.lookup("AU", true, false, "fox footy", &["fox footy".into()]);
        assert_eq!(hit_au.map(String::as_str), Some("fox.footy.au"));

        // Compact (spaceless) O(1) country lookup ("foxfooty" -> "fox footy")
        let hit_compact = idx.lookup("AU", true, false, "foxfooty", &["foxfooty".into()]);
        assert_eq!(hit_compact.map(String::as_str), Some("fox.footy.au"));

        // Single-quoted channel id & XML entity decoding
        let hit_uk = idx.lookup("UK", false, false, "sky sports main event", &["sky sports main event".into()]);
        assert_eq!(hit_uk.map(String::as_str), Some("sky.sports.uk"));

        // National flag blocks compact fallback
        let miss_nat = idx.lookup("AU", true, true, "foxfooty", &["nonexistent".into()]);
        assert_eq!(miss_nat, None);
    }
}
