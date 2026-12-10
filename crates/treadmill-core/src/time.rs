//! UTC timestamps with microsecond precision.
//!
//! The core takes "now" as an argument instead of reading a clock, so that
//! every decision can be replayed and simulated. This module only provides the
//! value type and its RFC 3339 text form.

use std::fmt;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

const MICROS_PER_SEC: i64 = 1_000_000;
const SECS_PER_DAY: i64 = 86_400;

/// 0000-01-01T00:00:00Z in seconds since the Unix epoch.
const MIN_SECS: i64 = -62_167_219_200;
/// 9999-12-31T23:59:59Z in seconds since the Unix epoch.
const MAX_SECS: i64 = 253_402_300_799;

/// An instant in UTC, stored as microseconds since the Unix epoch.
///
/// The representable range is the years 0000 through 9999, which is what the
/// fixed-width RFC 3339 form can express. The text form always has six
/// fractional digits and a `Z` suffix, so lexicographic order of the text
/// equals chronological order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

impl Timestamp {
    /// 1970-01-01T00:00:00Z.
    pub const UNIX_EPOCH: Self = Self(0);
    /// The earliest representable instant, 0000-01-01T00:00:00Z.
    pub const MIN: Self = Self(MIN_SECS * MICROS_PER_SEC);
    /// The latest representable instant, 9999-12-31T23:59:59.999999Z.
    pub const MAX: Self = Self(MAX_SECS * MICROS_PER_SEC + (MICROS_PER_SEC - 1));

    /// Builds a timestamp from microseconds since the Unix epoch.
    ///
    /// Returns `None` when the value falls outside [`Self::MIN`]..=[`Self::MAX`].
    #[must_use]
    pub const fn from_micros(micros: i64) -> Option<Self> {
        if micros < Self::MIN.0 || micros > Self::MAX.0 {
            None
        } else {
            Some(Self(micros))
        }
    }

    /// Microseconds since the Unix epoch.
    #[must_use]
    pub const fn as_micros(self) -> i64 {
        self.0
    }

    /// Adds a duration, truncated to whole microseconds.
    ///
    /// Returns `None` on overflow or when the result leaves the representable
    /// range.
    #[must_use]
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        let micros = i64::try_from(duration.as_micros()).ok()?;
        Self::from_micros(self.0.checked_add(micros)?)
    }

    /// The RFC 3339 form, for example `2026-12-10T16:04:35.123456Z`.
    #[must_use]
    pub fn to_rfc3339(self) -> String {
        self.to_string()
    }

    /// Parses an RFC 3339 timestamp.
    ///
    /// Accepts `Z` or a numeric offset, and zero to nine fractional digits.
    /// Digits beyond microseconds are truncated. Leap seconds (`:60`) are
    /// rejected.
    ///
    /// # Errors
    ///
    /// Returns [`ParseTimestampError`] when the text is not a valid timestamp
    /// or lies outside the representable range.
    pub fn parse_rfc3339(text: &str) -> Result<Self, ParseTimestampError> {
        parse(text.as_bytes()).ok_or(ParseTimestampError)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.0.div_euclid(MICROS_PER_SEC);
        let micros = self.0.rem_euclid(MICROS_PER_SEC);
        let days = secs.div_euclid(SECS_PER_DAY);
        let second_of_day = secs.rem_euclid(SECS_PER_DAY);
        let (year, month, day) = civil_from_days(days);
        write!(
            f,
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{micros:06}Z",
            second_of_day / 3600,
            second_of_day % 3600 / 60,
            second_of_day % 60,
        )
    }
}

impl fmt::Debug for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Timestamp({self})")
    }
}

impl FromStr for Timestamp {
    type Err = ParseTimestampError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse_rfc3339(text)
    }
}

impl TryFrom<SystemTime> for Timestamp {
    type Error = TimestampRangeError;

    fn try_from(time: SystemTime) -> Result<Self, Self::Error> {
        let micros = match time.duration_since(UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_micros()).ok(),
            Err(before) => i64::try_from(before.duration().as_micros())
                .ok()
                .map(|micros| -micros),
        };
        micros
            .and_then(Self::from_micros)
            .ok_or(TimestampRangeError)
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse_rfc3339(&text).map_err(serde::de::Error::custom)
    }
}

/// The text is not an RFC 3339 timestamp in the supported range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid RFC 3339 timestamp")]
pub struct ParseTimestampError;

/// The instant lies outside the years 0000 through 9999.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("timestamp outside the supported range (years 0000 to 9999)")]
pub struct TimestampRangeError;

// Proleptic Gregorian calendar conversions. Both use the well-known
// era-based day counting scheme: shift the year to start in March so the leap
// day falls at the end, then count days within 400-year eras.

/// Days since 1970-01-01 for a civil date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Civil date `(year, month, day)` for days since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if is_leap_year(year) => 29,
        _ => 28,
    }
}

/// Reads exactly `count` ASCII digits starting at `*pos`.
fn digits(bytes: &[u8], pos: &mut usize, count: usize) -> Option<i64> {
    let slice = bytes.get(*pos..*pos + count)?;
    let mut value = 0_i64;
    for byte in slice {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + i64::from(byte - b'0');
    }
    *pos += count;
    Some(value)
}

fn expect(bytes: &[u8], pos: &mut usize, wanted: u8) -> Option<()> {
    if *bytes.get(*pos)? == wanted {
        *pos += 1;
        Some(())
    } else {
        None
    }
}

fn parse(bytes: &[u8]) -> Option<Timestamp> {
    let mut pos = 0;
    let year = digits(bytes, &mut pos, 4)?;
    expect(bytes, &mut pos, b'-')?;
    let month = digits(bytes, &mut pos, 2)?;
    expect(bytes, &mut pos, b'-')?;
    let day = digits(bytes, &mut pos, 2)?;
    match bytes.get(pos)? {
        b'T' | b't' => pos += 1,
        _ => return None,
    }
    let hour = digits(bytes, &mut pos, 2)?;
    expect(bytes, &mut pos, b':')?;
    let minute = digits(bytes, &mut pos, 2)?;
    expect(bytes, &mut pos, b':')?;
    let second = digits(bytes, &mut pos, 2)?;

    if !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }

    let mut micros = 0_i64;
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let start = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            if pos - start < 6 {
                micros = micros * 10 + i64::from(bytes[pos] - b'0');
            }
            pos += 1;
        }
        let count = pos - start;
        if count == 0 || count > 9 {
            return None;
        }
        for _ in count..6 {
            micros *= 10;
        }
    }

    let offset_secs = match bytes.get(pos)? {
        b'Z' | b'z' => {
            pos += 1;
            0
        }
        sign @ (b'+' | b'-') => {
            let sign = if *sign == b'+' { 1 } else { -1 };
            pos += 1;
            let offset_hour = digits(bytes, &mut pos, 2)?;
            expect(bytes, &mut pos, b':')?;
            let offset_minute = digits(bytes, &mut pos, 2)?;
            if offset_hour > 23 || offset_minute > 59 {
                return None;
            }
            sign * (offset_hour * 3600 + offset_minute * 60)
        }
        _ => return None,
    };
    if pos != bytes.len() {
        return None;
    }

    let secs =
        days_from_civil(year, month, day) * SECS_PER_DAY + hour * 3600 + minute * 60 + second
            - offset_secs;
    Timestamp::from_micros(secs.checked_mul(MICROS_PER_SEC)?.checked_add(micros)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(text: &str) -> Timestamp {
        Timestamp::parse_rfc3339(text).unwrap()
    }

    #[test]
    fn formats_known_instants() {
        assert_eq!(
            Timestamp::UNIX_EPOCH.to_string(),
            "1970-01-01T00:00:00.000000Z"
        );
        assert_eq!(Timestamp::MIN.to_string(), "0000-01-01T00:00:00.000000Z");
        assert_eq!(Timestamp::MAX.to_string(), "9999-12-31T23:59:59.999999Z");
        // 2026-12-10T16:04:35Z, checked against `date -u -d @1796918675`.
        assert_eq!(
            Timestamp::from_micros(1_796_918_675_123_456)
                .unwrap()
                .to_string(),
            "2026-12-10T16:04:35.123456Z"
        );
        assert_eq!(
            Timestamp::from_micros(-1).unwrap().to_string(),
            "1969-12-31T23:59:59.999999Z"
        );
        // Leap day in a century leap year.
        assert_eq!(
            Timestamp::from_micros(951_782_400_000_000)
                .unwrap()
                .to_string(),
            "2000-02-29T00:00:00.000000Z"
        );
    }

    #[test]
    fn parses_offsets_and_fractions() {
        assert_eq!(ts("1970-01-01T00:00:00Z"), Timestamp::UNIX_EPOCH);
        assert_eq!(ts("1970-01-01t00:00:00z"), Timestamp::UNIX_EPOCH);
        assert_eq!(ts("1970-01-01T09:00:00+09:00"), Timestamp::UNIX_EPOCH);
        assert_eq!(ts("1969-12-31T19:00:00-05:00"), Timestamp::UNIX_EPOCH);
        assert_eq!(ts("1970-01-01T00:00:00.5Z").as_micros(), 500_000);
        assert_eq!(ts("1970-01-01T00:00:00.000001Z").as_micros(), 1);
        // Nanoseconds are truncated, not rounded.
        assert_eq!(ts("1970-01-01T00:00:00.123456789Z").as_micros(), 123_456);
    }

    #[test]
    fn rejects_malformed_text() {
        for bad in [
            "",
            "2026-12-10",
            "2026-12-10T16:04:35",
            "2026-12-10 16:04:35Z",
            "2026-13-01T00:00:00Z",
            "2026-00-01T00:00:00Z",
            "2026-02-29T00:00:00Z",
            "2026-04-31T00:00:00Z",
            "2026-12-10T24:00:00Z",
            "2026-12-10T16:60:00Z",
            "2026-12-10T16:04:60Z",
            "2026-12-10T16:04:35.Z",
            "2026-12-10T16:04:35.1234567890Z",
            "2026-12-10T16:04:35+0900",
            "2026-12-10T16:04:35+24:00",
            "2026-12-10T16:04:35Zjunk",
            "+026-12-10T16:04:35Z",
            // In range as written, but outside it once converted to UTC.
            "0000-01-01T00:00:00+00:01",
            "9999-12-31T23:59:59-00:01",
        ] {
            assert!(Timestamp::parse_rfc3339(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn from_micros_enforces_the_range() {
        assert!(Timestamp::from_micros(Timestamp::MIN.as_micros() - 1).is_none());
        assert!(Timestamp::from_micros(Timestamp::MAX.as_micros() + 1).is_none());
        assert_eq!(
            Timestamp::from_micros(Timestamp::MAX.as_micros()),
            Some(Timestamp::MAX)
        );
    }

    #[test]
    fn checked_add_stops_at_the_range_end() {
        let later = Timestamp::UNIX_EPOCH
            .checked_add(Duration::from_secs(90))
            .unwrap();
        assert_eq!(later.to_string(), "1970-01-01T00:01:30.000000Z");
        assert!(
            Timestamp::MAX
                .checked_add(Duration::from_micros(1))
                .is_none()
        );
        assert!(Timestamp::UNIX_EPOCH.checked_add(Duration::MAX).is_none());
    }

    #[test]
    fn converts_from_system_time() {
        let after = UNIX_EPOCH + Duration::from_micros(1_500_000);
        assert_eq!(Timestamp::try_from(after).unwrap().as_micros(), 1_500_000);
        let before = UNIX_EPOCH - Duration::from_micros(1_500_000);
        assert_eq!(Timestamp::try_from(before).unwrap().as_micros(), -1_500_000);
    }

    #[test]
    fn serde_uses_the_text_form() {
        let value = ts("2026-12-10T16:04:35.123456Z");
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(json, "\"2026-12-10T16:04:35.123456Z\"");
        assert_eq!(serde_json::from_str::<Timestamp>(&json).unwrap(), value);
        assert!(serde_json::from_str::<Timestamp>("\"yesterday\"").is_err());
    }
}
