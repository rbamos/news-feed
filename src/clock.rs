//! Time helpers. Times are stored as unix seconds and shown in UTC.

use jiff::Timestamp;
use jiff::tz::TimeZone;

pub fn now() -> i64 {
    Timestamp::now().as_second()
}

/// Formats unix seconds with a strftime pattern, in UTC.
pub fn format(seconds: i64, pattern: &str) -> Option<String> {
    Timestamp::from_second(seconds)
        .ok()
        .map(|t| t.strftime(pattern).to_string())
}

/// Formats unix seconds with a strftime pattern, in a timezone.
pub fn format_in(seconds: i64, pattern: &str, tz: &TimeZone) -> Option<String> {
    Timestamp::from_second(seconds).ok().map(|t| {
        t.to_zoned_datetime(tz.clone())
            .strftime(pattern)
            .to_string()
    })
}

/// Parses an RFC 3339 / ISO 8601 timestamp with offset, such as "2026-12-20T10:00:00Z".
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    text.trim().parse::<Timestamp>().ok().map(|t| t.as_second())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let t = parse_rfc3339("2026-12-20T10:00:00Z").unwrap();
        assert_eq!(
            format(t, "%Y-%m-%d %H:%M UTC").unwrap(),
            "2026-12-20 10:00 UTC"
        );
        assert_eq!(format(t, "%A").unwrap(), "Sunday");
        assert_eq!(parse_rfc3339("2026-12-20T12:00:00+02:00"), Some(t));
        assert!(parse_rfc3339("not a date").is_none());
        let ny = TimeZone::get("America/New_York").unwrap();
        assert_eq!(format_in(t, "%H:%M", &ny).unwrap(), "05:00");
    }
}
