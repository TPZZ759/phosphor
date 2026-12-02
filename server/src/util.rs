use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

/// Unified playback completion ratio threshold (90%) shared across Continue Watching, DNA, Discover, and Fights.
pub const COMPLETE_RATIO: f64 = 0.90;

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Compile a regex once, on first use.
#[macro_export]
macro_rules! re {
    ($s:expr) => {{
        static R: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new($s).unwrap());
        &*R
    }};
}

/// Lowercase, strip accents and punctuation, collapse spaces.
pub fn norm(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let mut out = String::with_capacity(s.len());
    let mut last_space = true;
    for c in s.nfd() {
        if unicode_normalization::char::is_combining_mark(c) { continue; }
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() { out.push(c); last_space = false; }
        else if !last_space { out.push(' '); last_space = true; }
    }
    out.trim_end().to_string()
}

pub fn num(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}
pub fn s(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}
pub fn i(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Value::String(s) => s.trim().parse::<f64>().map(|f| f as i64).unwrap_or(0),
        _ => 0,
    }
}

pub fn tmdb_img(p: &str, size: &str) -> String {
    if p.is_empty() { String::new() } else { format!("https://image.tmdb.org/t/p/{size}{p}") }
}

pub fn enc(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

pub fn title_case(s: &str) -> String {
    let mut out = String::new();
    let mut up = true;
    for c in s.chars() {
        if up && c.is_alphabetic() { out.extend(c.to_uppercase()); up = false; } else { out.push(c); }
        if c == ' ' || c == '-' || c == '(' { up = true; }
    }
    out
}

/// Return the first non-empty environment variable value from `keys`.
pub fn env_any(keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Ok(v) = std::env::var(k) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn norm_strips_accents_punctuation_and_collapses_spaces() {
        assert_eq!(norm("Café Amélie!"), "cafe amelie");
        assert_eq!(norm("Spider-Man: No Way Home (2021)"), "spider man no way home 2021");
        assert_eq!(norm("   Pokémon   2000  "), "pokemon 2000");
        assert_eq!(norm("!!! --- ???"), "");
        assert_eq!(norm(""), "");
    }

    #[test]
    fn num_parses_numbers_and_strings_safely() {
        assert_eq!(num(&json!(42)), 42.0);
        assert_eq!(num(&json!(8.75)), 8.75);
        assert_eq!(num(&json!(" 9.5 ")), 9.5);
        assert_eq!(num(&json!("-12.25")), -12.25);
        assert_eq!(num(&json!("not-a-number")), 0.0);
        assert_eq!(num(&json!(null)), 0.0);
        assert_eq!(num(&json!(true)), 0.0);
        assert_eq!(num(&json!([1, 2])), 0.0);
    }

    #[test]
    fn enc_percent_encodes_non_alphanumeric_and_utf8() {
        assert_eq!(enc("abc123"), "abc123");
        assert_eq!(enc("a b/c?d=e&f#g"), "a%20b%2Fc%3Fd%3De%26f%23g");
        assert_eq!(enc("café"), "caf%C3%A9");
        assert_eq!(enc(""), "");
    }

    #[test]
    fn title_case_capitalizes_after_space_hyphen_and_paren() {
        assert_eq!(title_case("spider-man (no way home)"), "Spider-Man (No Way Home)");
        assert_eq!(title_case("the lord of the rings"), "The Lord Of The Rings");
        assert_eq!(title_case("already Title"), "Already Title");
        assert_eq!(title_case(""), "");
    }

    #[test]
    fn env_any_returns_first_non_empty_and_falls_back() {
        let k1 = "PHOSPHOR_UNIT_TEST_ENV_ANY_PRIMARY";
        let k2 = "TV_UNIT_TEST_ENV_ANY_FALLBACK";
        std::env::remove_var(k1);
        std::env::remove_var(k2);
        assert_eq!(env_any(&[k1, k2]), None);

        // Whitespace-only primary is ignored and falls back to secondary
        std::env::set_var(k1, "   ");
        std::env::set_var(k2, " 7878 ");
        assert_eq!(env_any(&[k1, k2]).as_deref(), Some("7878"));

        // Non-empty primary wins over secondary
        std::env::set_var(k1, "9090");
        assert_eq!(env_any(&[k1, k2]).as_deref(), Some("9090"));

        std::env::remove_var(k1);
        std::env::remove_var(k2);
    }
}
