//! The one instant type behind every `*_at` field.

use std::fmt::{self, Display, Formatter};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime, UtcOffset};

/// An instant in UTC at millisecond resolution.
///
/// Parse any RFC 3339 string once at the boundary that received it (offsets
/// are converted to UTC, finer fractions are dropped); past that line every
/// holder has a value that orders and compares as the instant it is.
///
/// The wire and storage form is one fixed-width string,
/// `YYYY-MM-DDTHH:MM:SS.mmmZ` (see [`Display`]). The store sorts and compares
/// timestamp columns as TEXT, so the canonical form is what makes
/// lexicographic order equal chronological order: UTC only, a four-digit
/// year, and always exactly three fractional digits. Every write goes through
/// [`Display`] (or the serde `String` form, which is the same string).
///
/// @spec docs/L1-sync#sqlite-schema
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "String", into = "String")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "openapi", schema(value_type = String, format = DateTime))]
pub struct Timestamp(OffsetDateTime);

/// Why a string or value is not a [`Timestamp`].
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum InvalidTimestamp {
    #[error("invalid timestamp {value:?} (want RFC 3339): {reason}")]
    Unparsable { value: String, reason: String },
    #[error("timestamp out of range (years 0000-9999 only)")]
    OutOfRange,
}

const MAX_YEAR: i32 = 9999;

impl Timestamp {
    /// 1970-01-01T00:00:00.000Z.
    pub const UNIX_EPOCH: Self = Self(OffsetDateTime::UNIX_EPOCH);

    /// Test-only constructor; panics on an invalid timestamp.
    #[cfg(any(test, feature = "test-support"))]
    #[track_caller]
    pub fn test(value: &str) -> Self {
        value.parse().expect("test timestamp is valid RFC 3339")
    }

    /// The current wall-clock instant.
    pub fn now() -> Self {
        Self::normalize(OffsetDateTime::now_utc())
            .expect("the wall clock is within years 0000-9999")
    }

    /// Converts to UTC and drops sub-millisecond digits. Rejects years the
    /// canonical form cannot render.
    pub fn from_offset_date_time(value: OffsetDateTime) -> Result<Self, InvalidTimestamp> {
        Self::normalize(value)
    }

    /// Seconds since the Unix epoch; rejects values outside years 0000-9999.
    pub fn from_unix_timestamp(seconds: i64) -> Result<Self, InvalidTimestamp> {
        let value = OffsetDateTime::from_unix_timestamp(seconds)
            .map_err(|_| InvalidTimestamp::OutOfRange)?;
        Self::normalize(value)
    }

    pub fn as_offset_date_time(&self) -> OffsetDateTime {
        self.0
    }

    /// Whole seconds since the Unix epoch, rounded toward negative infinity.
    pub fn unix_timestamp(&self) -> i64 {
        self.0.unix_timestamp()
    }

    /// `None` when the result leaves years 0000-9999.
    pub fn checked_add(self, delta: Duration) -> Option<Self> {
        self.0
            .checked_add(delta)
            .and_then(|value| Self::normalize(value).ok())
    }

    /// `None` when the result leaves years 0000-9999.
    pub fn checked_sub(self, delta: Duration) -> Option<Self> {
        self.0
            .checked_sub(delta)
            .and_then(|value| Self::normalize(value).ok())
    }

    /// The smallest whole-second instant not before `self`. `None` at the end
    /// of the representable range.
    pub fn ceil_to_second(self) -> Option<Self> {
        if self.0.nanosecond() == 0 {
            return Some(self);
        }
        let floor = self.0.replace_nanosecond(0).ok()?;
        floor
            .checked_add(Duration::SECOND)
            .and_then(|value| Self::normalize(value).ok())
    }

    fn normalize(value: OffsetDateTime) -> Result<Self, InvalidTimestamp> {
        let utc = value.to_offset(UtcOffset::UTC);
        if !(0..=MAX_YEAR).contains(&utc.year()) {
            return Err(InvalidTimestamp::OutOfRange);
        }
        let millis = utc.millisecond();
        let truncated = utc
            .replace_nanosecond(u32::from(millis) * 1_000_000)
            .map_err(|_| InvalidTimestamp::OutOfRange)?;
        Ok(Self(truncated))
    }
}

impl std::ops::Sub for Timestamp {
    type Output = Duration;

    fn sub(self, rhs: Self) -> Duration {
        self.0 - rhs.0
    }
}

impl Display for Timestamp {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            self.0.year(),
            u8::from(self.0.month()),
            self.0.day(),
            self.0.hour(),
            self.0.minute(),
            self.0.second(),
            self.0.millisecond(),
        )
    }
}

impl FromStr for Timestamp {
    type Err = InvalidTimestamp;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let parsed = OffsetDateTime::parse(value, &Rfc3339).map_err(|error| {
            InvalidTimestamp::Unparsable {
                value: value.to_string(),
                reason: error.to_string(),
            }
        })?;
        Self::normalize(parsed)
    }
}

impl TryFrom<&str> for Timestamp {
    type Error = InvalidTimestamp;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl TryFrom<String> for Timestamp {
    type Error = InvalidTimestamp;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<Timestamp> for String {
    fn from(value: Timestamp) -> Self {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_one_fixed_width_utc_form() {
        assert_eq!(
            Timestamp::UNIX_EPOCH.to_string(),
            "1970-01-01T00:00:00.000Z"
        );
        assert_eq!(
            Timestamp::test("2026-07-07T10:30:00Z").to_string(),
            "2026-07-07T10:30:00.000Z"
        );
        assert_eq!(
            Timestamp::test("2026-07-07T10:30:00.5Z").to_string(),
            "2026-07-07T10:30:00.500Z"
        );
    }

    #[test]
    fn round_trips_through_string_and_serde() {
        let original = Timestamp::test("2026-07-07T10:30:00.123Z");
        assert_eq!(Timestamp::test(&original.to_string()), original);
        let json = serde_json::to_string(&original).unwrap();
        assert_eq!(json, "\"2026-07-07T10:30:00.123Z\"");
        assert_eq!(serde_json::from_str::<Timestamp>(&json).unwrap(), original);
    }

    #[test]
    fn non_utc_offsets_normalize_to_utc() {
        assert_eq!(
            Timestamp::test("2026-07-07T12:30:00+02:00"),
            Timestamp::test("2026-07-07T10:30:00Z")
        );
        assert_eq!(
            Timestamp::test("2026-07-07T12:30:00+02:00").to_string(),
            "2026-07-07T10:30:00.000Z"
        );
        assert_eq!(
            Timestamp::test("2026-07-06T23:30:00-08:00").to_string(),
            "2026-07-07T07:30:00.000Z"
        );
        // A day/year boundary crossed by the offset.
        assert_eq!(
            Timestamp::test("2026-01-01T00:30:00+01:00").to_string(),
            "2025-12-31T23:30:00.000Z"
        );
    }

    #[test]
    fn sub_millisecond_digits_are_dropped() {
        assert_eq!(
            Timestamp::test("2026-07-07T10:30:00.123987654Z").to_string(),
            "2026-07-07T10:30:00.123Z"
        );
        assert_eq!(
            Timestamp::test("2026-07-07T10:30:00.0004Z"),
            Timestamp::test("2026-07-07T10:30:00Z")
        );
    }

    #[test]
    fn rejects_unparsable_and_out_of_range_input() {
        for bad in [
            "",
            "tomorrow 9am",
            "2026-07-07 10:30:00",
            "2026-07-07",
            "2026-07-07T10:30:00",
            "2026-13-07T10:30:00Z",
        ] {
            assert!(
                bad.parse::<Timestamp>().is_err(),
                "{bad:?} must be rejected"
            );
        }
        assert!(serde_json::from_str::<Timestamp>("\"nope\"").is_err());
        assert_eq!(
            Timestamp::from_unix_timestamp(i64::MAX),
            Err(InvalidTimestamp::OutOfRange)
        );
        assert_eq!(
            Timestamp::from_unix_timestamp(-62_167_219_201),
            Err(InvalidTimestamp::OutOfRange)
        );
    }

    #[test]
    fn lexicographic_order_equals_chronological_order() {
        // Spans the precision boundary (whole seconds vs milliseconds), an
        // offset form, the epoch, and a year-length edge.
        let instants = [
            "0001-01-01T00:00:00Z",
            "1970-01-01T00:00:00Z",
            "2026-07-07T09:59:59.999Z",
            "2026-07-07T10:00:00Z",
            "2026-07-07T10:00:00.0004Z",
            "2026-07-07T10:00:00.001Z",
            "2026-07-07T10:00:00.5Z",
            "2026-07-07T10:00:01Z",
            "2026-07-07T12:00:00+02:00",
            "2026-07-07T10:00:01.000000001Z",
            "2026-07-07T10:00:01.01Z",
            "2026-07-07T10:00:02Z",
            "9999-12-31T23:59:59.999Z",
        ];
        let mut parsed: Vec<Timestamp> = instants
            .iter()
            .map(|value| Timestamp::test(value))
            .collect();
        parsed.sort();
        let mut by_text: Vec<String> = parsed.iter().map(Timestamp::to_string).collect();
        by_text.sort();
        let sorted_text: Vec<String> = parsed.iter().map(Timestamp::to_string).collect();
        assert_eq!(by_text, sorted_text);
        // Fixed width, so the comparison above is not an accident of shared
        // prefixes.
        assert!(sorted_text.iter().all(|value| value.len() == 24));
    }

    #[test]
    fn arithmetic_and_rounding() {
        let base = Timestamp::test("2026-07-07T10:30:00.250Z");
        assert_eq!(
            base.ceil_to_second().unwrap(),
            Timestamp::test("2026-07-07T10:30:01Z")
        );
        assert_eq!(
            Timestamp::test("2026-07-07T10:30:00Z")
                .ceil_to_second()
                .unwrap(),
            Timestamp::test("2026-07-07T10:30:00Z")
        );
        assert_eq!(
            base.checked_add(Duration::seconds(10)).unwrap(),
            Timestamp::test("2026-07-07T10:30:10.250Z")
        );
        assert_eq!(
            base.checked_sub(Duration::days(1)).unwrap(),
            Timestamp::test("2026-07-06T10:30:00.250Z")
        );
        assert_eq!(
            base - Timestamp::test("2026-07-07T10:29:00.250Z"),
            Duration::minutes(1)
        );
        assert!(Timestamp::test("9999-12-31T23:59:59.999Z")
            .checked_add(Duration::SECOND)
            .is_none());
    }
}
