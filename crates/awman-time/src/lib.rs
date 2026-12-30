//! Persisted timestamp compatibility over maintained `time` and `jiff`.
//!
//! The public names keep timestamp users small while replacing the abandoned
//! implementation. Calendar parsing/arithmetic is `time`; local timezone and
//! strftime rendering are `jiff`. JSON remains RFC3339 with the established
//! 0/3/6/9 fractional precision. SQL timestamps use `time::PrimitiveDateTime`.
#![forbid(unsafe_code)]
use std::{fmt, marker::PhantomData, ops, str::FromStr, time::SystemTime};
pub use time::PrimitiveDateTime as NaiveDateTime;
use time::{
    format_description::well_known::Rfc3339, macros::format_description, OffsetDateTime, UtcOffset,
};
#[derive(Debug)]
pub struct ParseError(Box<dyn std::error::Error + Send + Sync>);
impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for ParseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}
impl From<time::error::Parse> for ParseError {
    fn from(e: time::error::Parse) -> Self {
        Self(Box::new(e))
    }
}
impl From<time::error::ComponentRange> for ParseError {
    fn from(e: time::error::ComponentRange) -> Self {
        Self(Box::new(e))
    }
}
impl From<jiff::Error> for ParseError {
    fn from(e: jiff::Error) -> Self {
        Self(Box::new(e))
    }
}
impl From<&str> for ParseError {
    fn from(e: &str) -> Self {
        Self(e.into())
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Utc;
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Local;
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct FixedOffset;

#[derive(Clone, Copy)]
pub struct DateTime<Tz = Utc> {
    inner: OffsetDateTime,
    zone: PhantomData<Tz>,
}
impl<Tz> DateTime<Tz> {
    const fn new(inner: OffsetDateTime) -> Self {
        Self {
            inner,
            zone: PhantomData,
        }
    }
    pub fn timestamp(&self) -> i64 {
        self.inner.unix_timestamp()
    }
    pub fn timestamp_millis(&self) -> i64 {
        self.inner.unix_timestamp_nanos().div_euclid(1_000_000) as i64
    }
    pub fn timestamp_micros(&self) -> i64 {
        self.inner.unix_timestamp_nanos().div_euclid(1_000) as i64
    }
    pub fn timestamp_nanos_opt(&self) -> Option<i64> {
        self.inner.unix_timestamp_nanos().try_into().ok()
    }
    pub fn naive_utc(&self) -> NaiveDateTime {
        let utc = self.inner.to_offset(UtcOffset::UTC);
        NaiveDateTime::new(utc.date(), utc.time())
    }
    pub fn date_naive(&self) -> NaiveDate {
        NaiveDate(self.inner.date())
    }
    pub fn with_timezone<Z: Zone>(&self, zone: &Z) -> DateTime<Z> {
        DateTime::new(self.inner.to_offset(zone.offset(self.timestamp())))
    }
    pub fn signed_duration_since<Z>(&self, other: DateTime<Z>) -> Duration {
        Duration(self.inner - other.inner)
    }
    pub fn checked_add_signed(&self, duration: Duration) -> Option<Self> {
        self.inner.checked_add(duration.0).map(Self::new)
    }
    pub fn to_rfc3339(&self) -> String {
        self.to_rfc3339_opts(SecondsFormat::AutoSi, false)
    }
    pub fn to_rfc3339_opts(&self, precision: SecondsFormat, use_z: bool) -> String {
        let base = self
            .inner
            .format(format_description!(
                "[year]-[month]-[day]T[hour]:[minute]:[second]"
            ))
            .expect("valid timestamp");
        let nanos = self.inner.nanosecond();
        let digits = match precision {
            SecondsFormat::Secs => 0,
            SecondsFormat::Millis => 3,
            SecondsFormat::Micros => 6,
            SecondsFormat::Nanos => 9,
            SecondsFormat::AutoSi => {
                if nanos == 0 {
                    0
                } else if nanos.is_multiple_of(1_000_000) {
                    3
                } else if nanos.is_multiple_of(1_000) {
                    6
                } else {
                    9
                }
            }
        };
        let fraction = if digits == 0 {
            String::new()
        } else {
            format!(".{:09}", nanos)[..digits + 1].to_string()
        };
        let offset = if use_z && self.inner.offset() == UtcOffset::UTC {
            "Z".to_string()
        } else {
            self.inner.offset().to_string()[..6].to_string()
        };
        format!("{base}{fraction}{offset}")
    }
    pub fn format(&self, pattern: &str) -> String {
        let instant = jiff::Timestamp::from_nanosecond(self.inner.unix_timestamp_nanos())
            .expect("timestamp range");
        let offset = jiff::tz::Offset::from_seconds(self.inner.offset().whole_seconds())
            .expect("offset range");
        instant
            .to_zoned_datetime(jiff::tz::TimeZone::fixed(offset))
            .strftime(pattern)
            .to_string()
    }
}
impl DateTime<Utc> {
    pub const UNIX_EPOCH: Self = Self::new(OffsetDateTime::UNIX_EPOCH);
    pub const MAX_UTC: Self = Self::new(time::PrimitiveDateTime::MAX.assume_utc());
    pub fn from_timestamp(seconds: i64, nanos: u32) -> Option<Self> {
        if nanos >= 1_000_000_000 {
            return None;
        }
        OffsetDateTime::from_unix_timestamp(seconds)
            .ok()?
            .replace_nanosecond(nanos)
            .ok()
            .map(Self::new)
    }
    pub fn from_timestamp_millis(millis: i64) -> Option<Self> {
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(millis) * 1_000_000)
            .ok()
            .map(Self::new)
    }
}
impl DateTime<FixedOffset> {
    pub fn parse_from_rfc3339(text: &str) -> Result<Self, ParseError> {
        Ok(Self::new(OffsetDateTime::parse(text, &Rfc3339)?))
    }
    pub fn parse_from_str(text: &str, pattern: &str) -> Result<Self, ParseError> {
        let zoned = jiff::fmt::strtime::parse(pattern, text)?.to_zoned_datetime()?;
        let instant = OffsetDateTime::from_unix_timestamp_nanos(zoned.timestamp().as_nanosecond())?;
        Ok(Self::new(instant.to_offset(UtcOffset::from_whole_seconds(
            zoned.offset().seconds(),
        )?)))
    }
}
impl Utc {
    pub fn now() -> DateTime<Utc> {
        DateTime::new(OffsetDateTime::now_utc())
    }
}
impl Local {
    pub fn now() -> DateTime<Local> {
        Utc::now().with_timezone(&Local)
    }
}
pub trait Zone {
    fn offset(&self, seconds: i64) -> UtcOffset;
}
impl Zone for Utc {
    fn offset(&self, _: i64) -> UtcOffset {
        UtcOffset::UTC
    }
}
impl Zone for Local {
    fn offset(&self, seconds: i64) -> UtcOffset {
        let instant = jiff::Timestamp::from_second(seconds).expect("timestamp range");
        UtcOffset::from_whole_seconds(
            instant
                .to_zoned_datetime(jiff::tz::TimeZone::system())
                .offset()
                .seconds(),
        )
        .expect("local offset")
    }
}
pub trait TimeZone {
    fn with_ymd_and_hms(
        &self,
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> Option<DateTime<Utc>>;
    fn timestamp_opt(&self, seconds: i64, nanos: u32) -> Option<DateTime<Utc>>;
}
impl TimeZone for Utc {
    fn with_ymd_and_hms(
        &self,
        y: i32,
        m: u32,
        d: u32,
        h: u32,
        min: u32,
        s: u32,
    ) -> Option<DateTime<Utc>> {
        let date = time::Date::from_calendar_date(
            y,
            time::Month::try_from(u8::try_from(m).ok()?).ok()?,
            u8::try_from(d).ok()?,
        )
        .ok()?;
        date.with_hms(
            u8::try_from(h).ok()?,
            u8::try_from(min).ok()?,
            u8::try_from(s).ok()?,
        )
        .ok()
        .map(|v| DateTime::new(v.assume_utc()))
    }
    fn timestamp_opt(&self, s: i64, n: u32) -> Option<DateTime<Utc>> {
        DateTime::from_timestamp(s, n)
    }
}
impl<Tz> fmt::Debug for DateTime<Tz> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_rfc3339_opts(SecondsFormat::AutoSi, true))
    }
}
/// Historical text rendering distinguishes UTC's name from numeric offsets.
pub trait DisplayZone {
    const UTC_NAME: bool;
}
impl DisplayZone for Utc {
    const UTC_NAME: bool = true;
}
impl DisplayZone for Local {
    const UTC_NAME: bool = false;
}
impl DisplayZone for FixedOffset {
    const UTC_NAME: bool = false;
}
impl<Tz: DisplayZone> fmt::Display for DateTime<Tz> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rfc = self.to_rfc3339();
        let timestamp = rfc[..rfc.len() - 6].replace('T', " ");
        let offset = self.inner.offset().to_string();
        let label = if Tz::UTC_NAME {
            "UTC"
        } else if self.inner.offset().seconds_past_minute() == 0 {
            &offset[..6]
        } else {
            &offset
        };
        write!(f, "{timestamp} {label}")
    }
}
impl<Tz, Z> PartialEq<DateTime<Z>> for DateTime<Tz> {
    fn eq(&self, o: &DateTime<Z>) -> bool {
        self.inner == o.inner
    }
}
impl<Tz> Eq for DateTime<Tz> {}
impl<Tz, Z> PartialOrd<DateTime<Z>> for DateTime<Tz> {
    fn partial_cmp(&self, o: &DateTime<Z>) -> Option<std::cmp::Ordering> {
        Some(self.inner.cmp(&o.inner))
    }
}
impl<Tz> Ord for DateTime<Tz> {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.inner.cmp(&o.inner)
    }
}
impl<Tz> std::hash::Hash for DateTime<Tz> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.inner.unix_timestamp_nanos().hash(state);
    }
}
impl Default for DateTime<Utc> {
    fn default() -> Self {
        Self::new(OffsetDateTime::UNIX_EPOCH)
    }
}
impl From<SystemTime> for DateTime<Utc> {
    fn from(t: SystemTime) -> Self {
        Self::new(t.into())
    }
}
impl From<OffsetDateTime> for DateTime<Utc> {
    fn from(t: OffsetDateTime) -> Self {
        Self::new(t.to_offset(UtcOffset::UTC))
    }
}
impl FromStr for DateTime<Utc> {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(DateTime::parse_from_rfc3339(s)?.with_timezone(&Utc))
    }
}
impl<Tz> ops::Add<std::time::Duration> for DateTime<Tz> {
    type Output = Self;
    fn add(self, duration: std::time::Duration) -> Self {
        Self::new(self.inner + duration)
    }
}
impl<Tz> ops::Sub<std::time::Duration> for DateTime<Tz> {
    type Output = Self;
    fn sub(self, duration: std::time::Duration) -> Self {
        Self::new(self.inner - duration)
    }
}
impl<Tz> serde::Serialize for DateTime<Tz> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_rfc3339_opts(SecondsFormat::AutoSi, true))
    }
}
impl<'de> serde::Deserialize<'de> for DateTime<Utc> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}
#[derive(Clone, Copy)]
pub enum SecondsFormat {
    Secs,
    Millis,
    Micros,
    Nanos,
    AutoSi,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Duration(time::Duration);
impl Duration {
    pub const MAX: Self = Self(time::Duration::MAX);
    pub const fn zero() -> Self {
        Self(time::Duration::ZERO)
    }
    pub const fn seconds(n: i64) -> Self {
        Self(time::Duration::seconds(n))
    }
    pub fn try_seconds(n: i64) -> Option<Self> {
        // Preserve chrono's signed-millisecond duration range.
        n.checked_mul(1_000).map(|_| Self::seconds(n))
    }
    pub const fn milliseconds(n: i64) -> Self {
        Self(time::Duration::milliseconds(n))
    }
    pub const fn minutes(n: i64) -> Self {
        Self(time::Duration::minutes(n))
    }
    pub const fn hours(n: i64) -> Self {
        Self(time::Duration::hours(n))
    }
    pub const fn days(n: i64) -> Self {
        Self(time::Duration::days(n))
    }
    pub fn try_milliseconds(n: i64) -> Option<Self> {
        Some(Self::milliseconds(n))
    }
    pub fn from_std(n: std::time::Duration) -> Result<Self, time::error::ConversionRange> {
        n.try_into().map(Self)
    }
    pub fn to_std(self) -> Result<std::time::Duration, time::error::ConversionRange> {
        self.0.try_into()
    }
    pub const fn num_seconds(self) -> i64 {
        self.0.whole_seconds()
    }
    pub const fn num_minutes(self) -> i64 {
        self.0.whole_minutes()
    }
    pub const fn num_days(self) -> i64 {
        self.0.whole_days()
    }
    pub const fn num_hours(self) -> i64 {
        self.0.whole_hours()
    }
    pub const fn num_milliseconds(self) -> i64 {
        self.0.whole_milliseconds() as i64
    }
    pub fn num_nanoseconds(self) -> Option<i64> {
        self.0.whole_nanoseconds().try_into().ok()
    }
}
impl<Tz> ops::Add<Duration> for DateTime<Tz> {
    type Output = Self;
    fn add(self, d: Duration) -> Self {
        Self::new(self.inner + d.0)
    }
}
impl<Tz> ops::Sub<Duration> for DateTime<Tz> {
    type Output = Self;
    fn sub(self, d: Duration) -> Self {
        Self::new(self.inner - d.0)
    }
}
impl<Tz, Z> ops::Sub<DateTime<Z>> for DateTime<Tz> {
    type Output = Duration;
    fn sub(self, o: DateTime<Z>) -> Duration {
        Duration(self.inner - o.inner)
    }
}
impl<Tz: Copy> ops::AddAssign<Duration> for DateTime<Tz> {
    fn add_assign(&mut self, d: Duration) {
        *self = *self + d;
    }
}
impl ops::Add<Duration> for NaiveDateTime {
    type Output = Self;
    fn add(self, d: Duration) -> Self {
        self + d.0
    }
}
impl ops::Sub<Duration> for NaiveDateTime {
    type Output = Self;
    fn sub(self, d: Duration) -> Self {
        self - d.0
    }
}
impl ops::Mul<i32> for Duration {
    type Output = Self;
    fn mul(self, n: i32) -> Self {
        Self(self.0 * n)
    }
}
impl ops::Div<i32> for Duration {
    type Output = Self;
    fn div(self, n: i32) -> Self {
        Self(self.0 / n)
    }
}
impl ops::Add for Duration {
    type Output = Self;
    fn add(self, n: Self) -> Self {
        Self(self.0 + n.0)
    }
}
impl ops::Neg for Duration {
    type Output = Self;
    fn neg(self) -> Self {
        Self(-self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct NaiveDate(time::Date);
impl NaiveDate {
    pub fn checked_add_signed(&self, d: Duration) -> Option<Self> {
        self.0.checked_add(d.0).map(Self)
    }
    pub fn parse_from_str(s: &str, pattern: &str) -> Result<Self, ParseError> {
        let format = match pattern {
            "%Y-%m-%d" => format_description!("[year]-[month]-[day]"),
            "%Y%m%d" => format_description!("[year][month][day]"),
            _ => return Err("unsupported date format".into()),
        };
        Ok(Self(time::Date::parse(s, format)?))
    }
    pub fn from_ymd_opt(y: i32, m: u32, d: u32) -> Option<Self> {
        Some(Self(
            time::Date::from_calendar_date(
                y,
                time::Month::try_from(u8::try_from(m).ok()?).ok()?,
                u8::try_from(d).ok()?,
            )
            .ok()?,
        ))
    }
    pub fn and_hms_opt(self, h: u32, m: u32, s: u32) -> Option<NaiveDateTime> {
        self.0
            .with_hms(h.try_into().ok()?, m.try_into().ok()?, s.try_into().ok()?)
            .ok()
    }
}
impl ops::Sub for NaiveDate {
    type Output = Duration;
    fn sub(self, other: Self) -> Duration {
        Duration(self.0 - other.0)
    }
}
impl fmt::Display for NaiveDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
pub trait Datelike {
    fn year(&self) -> i32;
    fn month(&self) -> u32;
    fn day(&self) -> u32;
}
impl Datelike for NaiveDate {
    fn year(&self) -> i32 {
        self.0.year()
    }
    fn month(&self) -> u32 {
        self.0.month() as u32
    }
    fn day(&self) -> u32 {
        self.0.day() as u32
    }
}
pub trait NaiveDateTimeExt {
    fn and_utc(self) -> DateTime<Utc>;
}
impl NaiveDateTimeExt for NaiveDateTime {
    fn and_utc(self) -> DateTime<Utc> {
        self.assume_utc().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compact_nightly_dates_keep_calendar_validation() {
        let leap = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        assert_eq!(
            NaiveDate::parse_from_str("20240229", "%Y%m%d").unwrap(),
            leap
        );
        for invalid in [
            "20230229",
            "20241301",
            "20240100",
            "2024-02-29",
            "202402290",
            "2024022",
        ] {
            assert!(
                NaiveDate::parse_from_str(invalid, "%Y%m%d").is_err(),
                "{invalid}"
            );
        }
    }
    #[test]
    fn unsigned_lease_duration_keeps_subsecond_precision() {
        let at = DateTime::<Utc>::from_timestamp(0, 999_999_999).unwrap();
        let ttl = std::time::Duration::new(30, 2);
        let end = at + ttl;
        assert_eq!(end.timestamp(), 31);
        assert_eq!(end.timestamp_nanos_opt(), Some(31_000_000_001));
        assert_eq!(end - ttl, at);
    }
    #[test]
    fn whole_day_differences_preserve_calendar_and_signed_truncation() {
        let leap = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        let march = NaiveDate::from_ymd_opt(2024, 3, 1).unwrap();
        assert_eq!((march - leap).num_days(), 1);
        assert_eq!((leap - march).num_days(), -1);
        assert_eq!((march - march).num_days(), 0);
        assert_eq!(Duration::hours(47).num_days(), 1);
        assert_eq!(Duration::hours(-47).num_days(), -1);
    }
    #[test]
    fn checked_seconds_preserve_the_persisted_duration_range() {
        assert_eq!(Duration::try_seconds(-1).unwrap().num_milliseconds(), -1000);
        assert!(Duration::try_seconds(i64::MAX / 1000).is_some());
        assert!(Duration::try_seconds(i64::MAX / 1000 + 1).is_none());
        assert!(Duration::try_seconds(i64::MIN / 1000 - 1).is_none());
    }

    #[test]
    fn historical_display_and_subsecond_rounding_match_independent_old_vectors() {
        for (raw, display, millis, formatted) in [
            (
                "1969-12-31T23:59:59.999999999Z",
                "1969-12-31 23:59:59.999999999 UTC",
                -1,
                "23:59:59.999",
            ),
            (
                "2026-01-02T03:04:05.100Z",
                "2026-01-02 03:04:05.100 UTC",
                1_767_323_045_100,
                "03:04:05.100",
            ),
            (
                "2026-01-02T03:04:05.123456789+02:30",
                "2026-01-02 00:34:05.123456789 UTC",
                1_767_314_045_123,
                "00:34:05.123",
            ),
        ] {
            let at: DateTime = raw.parse().unwrap();
            assert_eq!(at.to_string(), display);
            assert_eq!(at.timestamp_millis(), millis);
            assert_eq!(at.format("%H:%M:%S%.3f"), formatted);
        }
        assert_eq!(
            DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456789+02:30")
                .unwrap()
                .to_string(),
            "2026-01-02 03:04:05.123456789 +02:30"
        );
    }
    #[test]
    fn historical_timestamp_json_and_precision_are_preserved() {
        // Existing JSON/database/API values emitted by chrono 0.4.45. Compare
        // exact bytes as well as instants; same-library roundtrips are weaker.
        for text in [
            "1970-01-01T00:00:00Z",
            "2026-01-02T03:04:05.123Z",
            "2026-01-02T03:04:05.123456Z",
            "2026-01-02T03:04:05.123456789Z",
            "1969-12-31T23:59:59.999Z",
        ] {
            let parsed: DateTime<Utc> = serde_json::from_str(&format!("\"{text}\"")).unwrap();
            assert_eq!(
                serde_json::to_string(&parsed).unwrap(),
                format!("\"{text}\"")
            );
            let again: DateTime<Utc> =
                serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
            assert_eq!(parsed, again);
        }
        let offset: DateTime<Utc> = "2026-01-02T05:04:05.123456789+02:00".parse().unwrap();
        assert_eq!(offset.to_rfc3339(), "2026-01-02T03:04:05.123456789+00:00");
        assert_eq!(
            offset.to_rfc3339_opts(SecondsFormat::Millis, true),
            "2026-01-02T03:04:05.123Z"
        );
        assert_eq!(
            offset.timestamp_nanos_opt(),
            Some(1_767_323_045_123_456_789)
        );
        assert_eq!(
            DateTime::from_timestamp(-1, 999_000_000)
                .unwrap()
                .timestamp_millis(),
            -1
        );
    }
    #[test]
    fn calendar_deadlines_duration_and_strftime_keep_their_contracts() {
        let at = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
        assert_eq!(at.format("%Y-%m-%d %H:%M:%S"), "2026-01-02 03:04:05");
        assert_eq!((at + Duration::hours(1) - at).num_seconds(), 3600);
        assert_eq!(at.naive_utc().and_utc(), at);
        assert_eq!(
            NaiveDate::parse_from_str("2026-02-28", "%Y-%m-%d")
                .unwrap()
                .and_hms_opt(23, 59, 59)
                .unwrap()
                .and_utc()
                .to_rfc3339(),
            "2026-02-28T23:59:59+00:00"
        );
        assert!(NaiveDate::parse_from_str("2026-02-29", "%Y-%m-%d").is_err());
        assert!("2026-01-01T00:00:00".parse::<DateTime<Utc>>().is_err());
        assert!(DateTime::from_timestamp(0, 1_000_000_000).is_none());
    }
}

// Execute the production filesystem framing boundary against historical bytes.
#[cfg(test)]
#[path = "../../../third_party/microsandbox-filesystem-0.7.8/lib/backends/mobility.rs"]
mod snapshot_codec;
#[cfg(test)]
mod snapshot_compatibility {
    #[derive(Debug, serde::Serialize, serde::Deserialize, PartialEq)]
    struct State {
        serial: u64,
        signed: i64,
        path: Vec<u8>,
        rows: Vec<(String, Option<u64>)>,
    }
    fn historical(hex: &str) -> Vec<u8> {
        hex.as_bytes()
            .chunks_exact(2)
            .map(|b| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 16).unwrap())
            .collect()
    }
    #[test]
    fn bincode_two_snapshot_bytes_remain_readable_and_byte_identical() {
        // Generated independently with published bincode 2.0.1, both configs
        // used by the SDK/libkrun. Includes varint thresholds, negative values,
        // non-UTF8 paths, optional fields and nested collections.
        let state = State {
            serial: u64::MAX,
            signed: -251,
            path: vec![0, 128, 255],
            rows: vec![("file".into(), Some(42)), ("link".into(), None)],
        };
        let fixed = historical("ffffffffffffffff05ffffffffffffff03000000000000000080ff0200000000000000040000000000000066696c65012a0000000000000004000000000000006c696e6b00");
        let varint = historical("fdfffffffffffffffffbf501030080ff020466696c65012a046c696e6b00");
        let config = bincode_next::config::standard();
        let (old, consumed): (State, usize) =
            bincode_next::serde::decode_from_slice(&varint, config).unwrap();
        assert_eq!(old, state);
        assert_eq!(consumed, varint.len());
        assert_eq!(
            bincode_next::serde::encode_to_vec(&state, config).unwrap(),
            varint
        );
        let mut frame = b"MSBCOMP\0\x01\0".to_vec();
        frame.extend_from_slice(&fixed);
        let old: State = super::snapshot_codec::decode(b"MSBCOMP\0", &frame, 1_048_576).unwrap();
        assert_eq!(old, state);
        assert_eq!(
            super::snapshot_codec::encode(b"MSBCOMP\0", &state, 1_048_576).unwrap(),
            frame
        );
        frame.push(0);
        assert!(super::snapshot_codec::decode::<State>(b"MSBCOMP\0", &frame, 1_048_576).is_err());
        assert!(super::snapshot_codec::encode(b"MSBCOMP\0", &state, 16).is_err());
    }
}
