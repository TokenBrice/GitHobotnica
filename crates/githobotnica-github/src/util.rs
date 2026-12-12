//! Small helpers with no better home.

use crate::github::{Account, GitHub};
use gitcomet_extension_api::WindowHost;
use gitcomet_ui_kit::gpui::App;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn auth_session(github: &GitHub) -> Option<u64> {
    match &github.account {
        Account::SignedIn { client, .. } => Some(client.session()),
        _ => None,
    }
}

fn web_url(url: &str) -> Option<url::Url> {
    let parsed = url::Url::parse(url).ok()?;
    matches!(parsed.scheme(), "http" | "https").then_some(parsed)
}

pub fn open_https_url(window: &WindowHost, url: &str, cx: &mut App) {
    if let Some(url) = web_url(url) {
        let _ = window.open_url(url.as_str(), cx);
    }
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if index <= chunk.len() {
                out.push(BASE64[((n >> shift) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Seconds since the epoch of a UTC timestamp as GitHub writes them,
/// `2026-11-28T22:11:27Z`.
pub fn parse_timestamp(text: &str) -> Option<i64> {
    let field = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (field(0..4)?, field(5..7)?, field(8..10)?);
    let (hour, minute, second) = (field(11..13)?, field(14..16)?, field(17..19)?);
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// "3h ago" for a GitHub timestamp.
pub fn ago(timestamp: &str) -> String {
    let Some(then) = parse_timestamp(timestamp) else {
        return String::new();
    };
    age_of_commit(then)
}

pub fn age_of_commit(then: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(then, |now| now.as_secs() as i64);
    relative(now.saturating_sub(then))
}

fn relative(seconds: i64) -> String {
    let seconds = seconds.max(0);
    match seconds {
        0..60 => "just now".to_string(),
        60..3_600 => format!("{}m ago", seconds / 60),
        3_600..86_400 => format!("{}h ago", seconds / 3_600),
        86_400..2_592_000 => format!("{}d ago", seconds / 86_400),
        2_592_000..31_536_000 => format!("{}mo ago", seconds / 2_592_000),
        _ => format!("{}y ago", seconds / 31_536_000),
    }
}

/// A label's hex colour (`d73a4a`) as an RGB triple.
pub fn hex_color(hex: &str) -> Option<u32> {
    (hex.len() == 6).then(|| u32::from_str_radix(hex, 16).ok())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_urls_require_http_or_https() {
        for url in ["https://github.com/octo/repo", "http://localhost:8000/"] {
            assert!(web_url(url).is_some(), "{url}");
        }
        for url in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "ssh://git@github.com",
            "//github.com",
        ] {
            assert!(web_url(url).is_none(), "{url}");
        }
    }

    #[test]
    fn base64_matches_the_rfc_examples() {
        for (input, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), encoded);
        }
    }

    #[test]
    fn timestamps_count_from_the_epoch() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_timestamp("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(parse_timestamp("2026-11-28T22:11:27Z"), Some(1_795_903_887));
        assert_eq!(parse_timestamp("yesterday"), None);
    }

    #[test]
    fn ages_read_at_a_glance() {
        assert_eq!(relative(5), "just now");
        assert_eq!(relative(90), "1m ago");
        assert_eq!(relative(7_200), "2h ago");
        assert_eq!(relative(3 * 86_400), "3d ago");
        assert_eq!(relative(400 * 86_400), "1y ago");
    }
}
