//! Points in time as Coldarr stores and compares them, plus the duration
//! notation its settings and messages use.

use std::fmt;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp, ZonedDateTime, civil, tz::TimeZone};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// An instant. Its default is [`Time::ZERO`], which stands for "never" in
/// Coldarr's state files - a cache that was never refreshed, a download that
/// hasn't completed - and is written there as `0001-01-01T00:00:00Z`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Time(Timestamp);

impl Time {
    /// 0001-01-01T00:00:00Z, meaning "never".
    pub const ZERO: Time = Time(Timestamp::constant(-62_135_596_800, 0));

    pub fn now() -> Time {
        Time(Timestamp::now())
    }

    pub fn from_unix(seconds: i64) -> Option<Time> {
        Timestamp::from_second(seconds).ok().map(Time)
    }

    pub fn is_zero(self) -> bool {
        self == Time::ZERO
    }

    /// How long after `earlier` this is, negative if it's before it. Held to
    /// the ~292 years 64 bits of nanoseconds can count, so an item with no
    /// known date reads as very old rather than absurdly so.
    pub fn since(self, earlier: Time) -> SignedDuration {
        let nanos = self.0.as_nanosecond() - earlier.0.as_nanosecond();
        SignedDuration::from_nanos(nanos.clamp(i64::MIN.into(), i64::MAX.into()) as i64)
    }

    /// This time `d` later. A time past what can be represented stays at the
    /// last one that can.
    pub fn plus(self, d: SignedDuration) -> Time {
        Time(self.0.saturating_add(d).unwrap_or(self.0))
    }

    pub fn minus(self, d: SignedDuration) -> Time {
        Time(self.0.saturating_sub(d).unwrap_or(self.0))
    }

    /// The time on the server's own clock and calendar.
    pub fn local(self) -> ZonedDateTime {
        self.0.to_zoned_datetime(TimeZone::system())
    }

    /// `strftime` formatting in the server's time zone.
    pub fn format_local(self, layout: &str) -> String {
        self.local().strftime(layout).to_string()
    }

    /// `strftime` formatting in UTC.
    pub fn format_utc(self, layout: &str) -> String {
        self.0
            .to_zoned_datetime(TimeZone::UTC)
            .strftime(layout)
            .to_string()
    }

    pub fn timestamp(self) -> Timestamp {
        self.0
    }

    /// Reads an RFC 3339 timestamp, whatever its offset.
    pub fn parse(s: &str) -> Result<Time, jiff::Error> {
        s.parse::<Timestamp>().map(Time)
    }

    /// Reads a timestamp with no zone designator as UTC.
    pub fn parse_bare_utc(s: &str) -> Result<Time, jiff::Error> {
        let at: civil::DateTime = s.parse()?;
        Ok(Time(at.to_zoned_datetime(TimeZone::UTC)?.timestamp()))
    }
}

impl Default for Time {
    fn default() -> Self {
        Time::ZERO
    }
}

impl From<&ZonedDateTime> for Time {
    fn from(z: &ZonedDateTime) -> Self {
        Time(z.timestamp())
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for Time {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Time {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        Time::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// A whole number of days as a duration.
pub fn days(n: i64) -> SignedDuration {
    SignedDuration::from_hours(n.saturating_mul(24).clamp(-2_000_000, 2_000_000))
}

/// Writes a duration the way Coldarr's settings spell them, such as `1h2m3s`,
/// `15m0s`, `1.5s` or `300ms`.
pub fn format_duration(d: Duration) -> String {
    let nanos = d.as_nanos();
    if nanos == 0 {
        return "0s".to_string();
    }
    if nanos < 1_000 {
        return format!("{nanos}ns");
    }
    if nanos < 1_000_000 {
        return format!("{}µs", decimal(nanos, 1_000));
    }
    if nanos < 1_000_000_000 {
        return format!("{}ms", decimal(nanos, 1_000_000));
    }
    let seconds = decimal(nanos % 60_000_000_000, 1_000_000_000);
    let minutes = d.as_secs() / 60;
    match (minutes / 60, minutes % 60) {
        (0, 0) => format!("{seconds}s"),
        (0, m) => format!("{m}m{seconds}s"),
        (h, m) => format!("{h}h{m}m{seconds}s"),
    }
}

fn decimal(value: u128, unit: u128) -> String {
    let (whole, rest) = (value / unit, value % unit);
    if rest == 0 {
        return whole.to_string();
    }
    let digits = unit.ilog10() as usize;
    let fraction = format!("{rest:0digits$}");
    format!("{whole}.{}", fraction.trim_end_matches('0'))
}

/// Reads a duration such as `90s`, `1m30s`, `1.5h` or `300ms`. `None` for
/// anything malformed or negative.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let mut rest = s.strip_prefix('+').unwrap_or(s);
    if rest == "0" {
        return Some(Duration::ZERO);
    }
    if rest.is_empty() {
        return None;
    }
    let mut total = 0f64;
    while !rest.is_empty() {
        let end = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let value: f64 = rest[..end].parse().ok()?;
        rest = &rest[end..];
        let end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let unit = match &rest[..end] {
            "ns" => 1e-9,
            "us" | "µs" | "μs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return None,
        };
        rest = &rest[end..];
        total += value * unit;
    }
    Duration::try_from_secs_f64(total).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_is_never_and_the_default() {
        assert!(Time::default().is_zero());
        assert_eq!(
            serde_json::to_string(&Time::ZERO).unwrap(),
            "\"0001-01-01T00:00:00Z\""
        );
        let back: Time = serde_json::from_str("\"0001-01-01T00:00:00Z\"").unwrap();
        assert!(back.is_zero());
    }

    #[test]
    fn reads_the_offsets_go_wrote() {
        let a: Time = serde_json::from_str("\"2026-07-05T03:00:00.123456789-05:00\"").unwrap();
        let b = Time::parse("2026-07-05T08:00:00.123456789Z").unwrap();
        assert_eq!(a, b);
        assert_eq!(
            Time::parse_bare_utc("2026-07-05T08:00:00.1234567")
                .unwrap()
                .to_string(),
            "2026-07-05T08:00:00.1234567Z"
        );
        assert!(serde_json::from_str::<Time>("\"yesterday\"").is_err());
    }

    #[test]
    fn since_saturates_for_an_unknown_date() {
        let now = Time::parse("2026-07-05T08:00:00Z").unwrap();
        assert_eq!(
            now.since(Time::ZERO).as_hours(),
            i64::MAX / 3_600_000_000_000
        );
        assert_eq!(now.since(now.plus(days(1))).as_hours(), -24);
        assert_eq!(now.minus(days(1)).plus(days(1)), now);
    }

    #[test]
    fn durations_round_trip() {
        for (text, d) in [
            ("0s", Duration::ZERO),
            ("5ns", Duration::from_nanos(5)),
            ("1.5µs", Duration::from_nanos(1500)),
            ("300ms", Duration::from_millis(300)),
            ("1.5s", Duration::from_millis(1500)),
            ("10s", Duration::from_secs(10)),
            ("15m0s", Duration::from_secs(900)),
            ("1h2m3s", Duration::from_secs(3723)),
        ] {
            assert_eq!(format_duration(d), text);
            assert_eq!(parse_duration(text), Some(d), "{text}");
        }
        assert_eq!(parse_duration("0"), Some(Duration::ZERO));
        for bad in ["", "5", "s", "-5s", "5 s", "1x", "1..5s"] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
    }
}
