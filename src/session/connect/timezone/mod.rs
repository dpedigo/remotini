//! The time zone announced to the server.
//!
//! A server whose "Allow time zone redirection" policy is on runs the session in the time zone of
//! the Client Info PDU (MS-RDPBCGR 2.2.1.11.1.1.1). The zone is sent twice: as rules
//! (`clientTimeZone`: the UTC offset and when daylight saving time starts and ends), and by its
//! Windows name (`dynamicDSTTimeZoneKeyName`). Windows' clock follows the rules; programs in the
//! session may look the zone up by its name.
//!
//! The name comes from the IANA name of the local zone, through [`zones::WINDOWS_ZONES`]. The rules
//! come from the UTC offsets libc reports over the current year. A zone without a Windows name is
//! sent by its rules alone.

mod zones;

use std::time::UNIX_EPOCH;

use ironrdp::pdu::rdp::client_info::{
    DayOfWeek, DayOfWeekOccurrence, DynamicTimeZone, Month, OptionalSystemTime, SystemTime,
    TimezoneInfo,
};

use self::zones::WINDOWS_ZONES;

/// The name sent for a zone Windows has no name for, as FreeRDP does.
const UNNAMED: &str = "Client Local Time";

const DAY: i64 = 24 * 60 * 60;

unsafe extern "C" {
    /// POSIX `tzset`.
    safe fn tzset();
}

/// The local time zone: `TZ`, or the system's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TimeZone {
    pub info: TimezoneInfo,
    /// `None` when Windows has no name for the zone.
    pub dynamic: Option<DynamicTimeZone>,
}

impl TimeZone {
    /// Reads the time zone in use now. UTC if it can't be read.
    pub(super) fn local() -> Self {
        // `localtime_r` alone keeps the zone it first saw, but the system's can change while
        // Remotini runs.
        tzset();
        let iana = local_iana_name();
        let zone = Self::new(iana.as_deref(), unix_now(), |time| {
            local_time(time).map(|tm| tm.tm_gmtoff)
        });
        tracing::info!(
            iana = iana.as_deref().unwrap_or("unknown"),
            windows = zone
                .dynamic
                .as_ref()
                .map_or("none", |d| d.key_name.as_str()),
            bias = zone.info.bias,
            daylight = zone.info.daylight_date.0.is_some(),
            "announcing the local time zone"
        );
        zone
    }

    /// The zone called `iana`, whose UTC offset in seconds at a Unix time is `offset_at`.
    fn new(iana: Option<&str>, now: i64, offset_at: impl Fn(i64) -> Option<i64>) -> Self {
        let windows = iana.and_then(windows_name);
        let (standard_name, daylight_name) = match windows {
            Some(name) => (
                name.to_owned(),
                name.replace("Standard Time", "Daylight Time"),
            ),
            None => (UNNAMED.to_owned(), UNNAMED.to_owned()),
        };
        Self {
            info: TimezoneInfo {
                standard_name,
                daylight_name,
                ..rules_of_year(now, offset_at).unwrap_or_default()
            },
            dynamic: windows.map(|name| DynamicTimeZone {
                key_name: name.to_owned(),
                daylight_time_disabled: false,
            }),
        }
    }
}

/// The rules of the (UTC) year of `now`, without the zone's names. Windows holds one period of
/// daylight saving time a year; a year with any other pattern is sent as the offset in effect now.
fn rules_of_year(now: i64, offset_at: impl Fn(i64) -> Option<i64>) -> Option<TimezoneInfo> {
    let (start, end) = utc_year(now)?;
    let mut changes = Vec::new();
    for day in (start..end).step_by(DAY as usize) {
        let next = day + DAY;
        let (before, after) = (offset_at(day)?, offset_at(next)?);
        if before != after {
            let time = first_with_new_offset(day, next, &offset_at)?;
            changes.push(Change {
                time,
                before,
                after,
            });
        }
    }
    // Daylight saving time is the period with the larger offset. The flag libc has for it is set in
    // winter for Ireland, unlike in Windows.
    let (starts, ends) = match changes.as_slice() {
        [a, b] if a.before == b.after && a.after > a.before => (a, b),
        [a, b] if a.before == b.after => (b, a),
        _ => {
            return Some(TimezoneInfo {
                bias: bias(offset_at(now)?),
                ..TimezoneInfo::default()
            });
        }
    };
    Some(TimezoneInfo {
        bias: bias(starts.before),
        standard_date: OptionalSystemTime(Some(ends.wall_clock()?)),
        daylight_date: OptionalSystemTime(Some(starts.wall_clock()?)),
        // Relative to `bias`.
        daylight_bias: bias(starts.after - starts.before),
        ..TimezoneInfo::default()
    })
}

/// A change of the UTC offset.
#[derive(Debug)]
struct Change {
    time: i64,
    before: i64,
    after: i64,
}

impl Change {
    /// When the change happens, as a weekday of a month, on the clock in effect before it.
    fn wall_clock(&self) -> Option<SystemTime> {
        let local = self.time + self.before;
        let tm = utc_time(local)?;
        // The last such weekday of its month is `Last`, also when it is the fourth.
        let is_last = utc_time(local + 7 * DAY)?.tm_mon != tm.tm_mon;
        let occurrence = if is_last { 5 } else { (tm.tm_mday - 1) / 7 + 1 };
        let field = |value: libc::c_int| u16::try_from(value).ok();
        Some(SystemTime {
            month: Month::try_from(field(tm.tm_mon + 1)?).ok()?,
            day_of_week: DayOfWeek::try_from(field(tm.tm_wday)?).ok()?,
            day: DayOfWeekOccurrence::try_from(field(occurrence)?).ok()?,
            hour: field(tm.tm_hour)?,
            minute: field(tm.tm_min)?,
            second: field(tm.tm_sec)?,
            milliseconds: 0,
        })
    }
}

/// The first second after `before`, up to `after`, with the offset of `after`.
fn first_with_new_offset(
    mut before: i64,
    mut after: i64,
    offset_at: impl Fn(i64) -> Option<i64>,
) -> Option<i64> {
    let new = offset_at(after)?;
    while after - before > 1 {
        let middle = before + (after - before) / 2;
        if offset_at(middle)? == new {
            after = middle;
        } else {
            before = middle;
        }
    }
    Some(after)
}

/// The start of the UTC year of `now` and of the next one.
fn utc_year(now: i64) -> Option<(i64, i64)> {
    let year_start = |time: i64| {
        let tm = utc_time(time)?;
        Some(time - time.rem_euclid(DAY) - i64::from(tm.tm_yday) * DAY)
    };
    let start = year_start(now)?;
    Some((start, year_start(start + 370 * DAY)?))
}

/// A UTC offset in seconds as Windows counts it: in minutes west of UTC.
fn bias(offset: i64) -> i32 {
    // The conversion can't fail: UTC offsets are under a day.
    i32::try_from(-offset / 60).unwrap_or(0)
}

fn unix_now() -> i64 {
    UNIX_EPOCH
        .elapsed()
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .unwrap_or(0)
}

/// `localtime_r`.
fn local_time(time: i64) -> Option<libc::tm> {
    // SAFETY: `tm` is plain data (integers and a pointer), for which zero is valid.
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    // SAFETY: both pointers are valid for the call.
    let result = unsafe { libc::localtime_r(&raw const time, &raw mut tm) };
    (!result.is_null()).then_some(tm)
}

/// `gmtime_r`.
fn utc_time(time: i64) -> Option<libc::tm> {
    // SAFETY: `tm` is plain data (integers and a pointer), for which zero is valid.
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    // SAFETY: both pointers are valid for the call.
    let result = unsafe { libc::gmtime_r(&raw const time, &raw mut tm) };
    (!result.is_null()).then_some(tm)
}

/// The IANA name of the zone libc uses: from `TZ`, else from where `/etc/localtime` points, else
/// from `/etc/timezone` (systems where `/etc/localtime` is a copy).
fn local_iana_name() -> Option<String> {
    if let Ok(tz) = std::env::var("TZ") {
        return iana_name_from_tz(&tz).map(str::to_owned);
    }
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|target| zoneinfo_name(target.to_str()?).map(str::to_owned))
        .or_else(|| {
            let name = std::fs::read_to_string("/etc/timezone").ok()?;
            Some(name.trim().to_owned())
        })
}

/// The IANA name in a `TZ` value, which can also be a path or a POSIX rule. A rule comes back
/// unchanged: no Windows zone has it.
fn iana_name_from_tz(tz: &str) -> Option<&str> {
    let tz = tz.strip_prefix(':').unwrap_or(tz);
    if tz.is_empty() {
        // libc uses UTC.
        Some("UTC")
    } else if tz.starts_with('/') {
        zoneinfo_name(tz)
    } else {
        Some(tz)
    }
}

/// The IANA name in a path to a zoneinfo file.
fn zoneinfo_name(path: &str) -> Option<&str> {
    let (_, name) = path.split_once("zoneinfo/")?;
    // The same zones again, with other leap second handling.
    Some(
        name.strip_prefix("posix/")
            .or_else(|| name.strip_prefix("right/"))
            .unwrap_or(name),
    )
}

/// The Windows time zone key name for an IANA zone.
fn windows_name(iana: &str) -> Option<&'static str> {
    WINDOWS_ZONES
        .iter()
        .find(|(_, names)| names.split(' ').any(|name| name == iana))
        .map(|(windows, _)| *windows)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 60 * 60;
    /// 2026-12-22T04:00Z.
    const NOW: i64 = 1_797_912_000;

    /// A zone at `first` hours that changes at each time to the hours next to it.
    fn offsets(first: i64, changes: &[(i64, i64)]) -> impl Fn(i64) -> Option<i64> {
        move |time| {
            let hours = changes
                .iter()
                .rev()
                .find(|(at, _)| *at <= time)
                .map_or(first, |(_, hours)| *hours);
            Some(hours * HOUR)
        }
    }

    fn sunday(month: Month, day: DayOfWeekOccurrence, hour: u16) -> OptionalSystemTime {
        OptionalSystemTime(Some(SystemTime {
            month,
            day_of_week: DayOfWeek::Sunday,
            day,
            hour,
            minute: 0,
            second: 0,
            milliseconds: 0,
        }))
    }

    #[test]
    fn denver_has_a_name_and_both_transitions() {
        // 2026-03-08T09:00Z and 2026-11-01T08:00Z.
        let changes = [(1_772_960_400, -6), (1_793_520_000, -7)];
        let zone = TimeZone::new(Some("America/Denver"), NOW, offsets(-7, &changes));
        assert_eq!(
            zone.info,
            TimezoneInfo {
                bias: 420,
                standard_name: "Mountain Standard Time".to_owned(),
                standard_date: sunday(Month::November, DayOfWeekOccurrence::First, 2),
                standard_bias: 0,
                daylight_name: "Mountain Daylight Time".to_owned(),
                daylight_date: sunday(Month::March, DayOfWeekOccurrence::Second, 2),
                daylight_bias: -60,
            }
        );
        assert_eq!(zone.dynamic.unwrap().key_name, "Mountain Standard Time");
    }

    #[test]
    fn southern_daylight_time_spans_the_new_year() {
        // Sydney: 2026-04-04T16:00Z and 2026-10-03T16:00Z.
        let changes = [(1_775_318_400, 10), (1_791_043_200, 11)];
        let info = TimeZone::new(Some("Australia/Sydney"), NOW, offsets(11, &changes)).info;
        assert_eq!((info.bias, info.daylight_bias), (-600, -60));
        assert_eq!(
            info.daylight_date,
            sunday(Month::October, DayOfWeekOccurrence::First, 2)
        );
        assert_eq!(
            info.standard_date,
            sunday(Month::April, DayOfWeekOccurrence::First, 3)
        );
    }

    #[test]
    fn the_last_weekday_of_a_month_is_last() {
        // Berlin: 2026-03-29T01:00Z and 2026-10-25T01:00Z (the fourth Sunday, and the last).
        let changes = [(1_774_746_000, 2), (1_792_890_000, 1)];
        let info = TimeZone::new(Some("Europe/Berlin"), NOW, offsets(1, &changes)).info;
        assert_eq!(
            info.daylight_date,
            sunday(Month::March, DayOfWeekOccurrence::Last, 2)
        );
        assert_eq!(
            info.standard_date,
            sunday(Month::October, DayOfWeekOccurrence::Last, 3)
        );
    }

    #[test]
    fn other_patterns_are_sent_as_the_offset_now() {
        for changes in [
            &[][..],
            // One change: the zone moved for good.
            &[(1_772_960_400, 4)],
            // Three.
            &[(1_772_960_400, 3), (1_775_318_400, 5), (1_791_043_200, 4)],
        ] {
            let info = TimeZone::new(None, NOW, offsets(4, changes)).info;
            assert_eq!((info.bias, info.daylight_bias), (-240, 0));
            assert_eq!(info.daylight_date, OptionalSystemTime(None));
            assert_eq!(info.standard_date, OptionalSystemTime(None));
        }
    }

    #[test]
    fn a_zone_without_a_windows_name_is_sent_by_its_rules() {
        let zone = TimeZone::new(Some("Antarctica/Troll"), NOW, offsets(2, &[]));
        assert_eq!(zone.dynamic, None);
        assert_eq!(zone.info.standard_name, UNNAMED);
        assert_eq!(zone.info.bias, -120);
    }

    #[test]
    fn unreadable_times_give_utc() {
        let zone = TimeZone::new(None, NOW, |_| None);
        assert_eq!(zone.info.bias, 0);
    }

    #[test]
    fn tz_values_name_their_zone() {
        for (tz, name) in [
            ("Europe/Paris", Some("Europe/Paris")),
            (":Europe/Paris", Some("Europe/Paris")),
            ("/usr/share/zoneinfo/Europe/Paris", Some("Europe/Paris")),
            (
                "/usr/share/zoneinfo/posix/Europe/Paris",
                Some("Europe/Paris"),
            ),
            ("", Some("UTC")),
            ("/etc/localtime", None),
        ] {
            assert_eq!(iana_name_from_tz(tz), name, "{tz}");
        }
        assert_eq!(
            zoneinfo_name("../usr/share/zoneinfo/America/Denver"),
            Some("America/Denver")
        );
        assert_eq!(windows_name("MST7MDT,M3.2.0,M11.1.0"), None);
    }

    #[test]
    fn current_and_older_names_are_known() {
        for (iana, windows) in [
            ("America/New_York", "Eastern Standard Time"),
            ("US/Eastern", "Eastern Standard Time"),
            ("Asia/Kolkata", "India Standard Time"),
            ("Asia/Calcutta", "India Standard Time"),
            ("Europe/Kyiv", "FLE Standard Time"),
            ("Etc/UTC", "UTC"),
            ("UTC", "UTC"),
        ] {
            assert_eq!(windows_name(iana), Some(windows), "{iana}");
        }
    }

    #[test]
    fn zones_that_left_their_cldr_zone_have_one_with_their_offsets() {
        for (iana, windows) in [
            ("America/Vancouver", "US Mountain Standard Time"),
            ("Canada/Pacific", "US Mountain Standard Time"),
            ("America/Edmonton", "Canada Central Standard Time"),
            ("America/Inuvik", "Canada Central Standard Time"),
            ("America/Yellowknife", "Canada Central Standard Time"),
            ("Canada/Mountain", "Canada Central Standard Time"),
            ("America/Rainy_River", "Eastern Standard Time (Mexico)"),
            ("America/Winnipeg", "Eastern Standard Time (Mexico)"),
            ("Canada/Central", "Eastern Standard Time (Mexico)"),
            ("America/Scoresbysund", "Greenland Standard Time"),
            ("Antarctica/Vostok", "West Asia Standard Time"),
            ("Antarctica/Casey", "W. Australia Standard Time"),
        ] {
            assert_eq!(windows_name(iana), Some(windows), "{iana}");
        }
    }

    #[test]
    fn names_fit_their_field_and_appear_once() {
        let mut seen = std::collections::HashSet::new();
        for (windows, names) in WINDOWS_ZONES {
            // 32 UTF-16 units, the last one zero.
            assert!(windows.len() < 32, "{windows}");
            for name in names.split(' ') {
                assert!(seen.insert(name), "{name}");
            }
        }
    }
}
