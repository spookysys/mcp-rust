//! An instant, a date, and the ways the servers here write each one down.
//!
//! A mail `Date:` header is RFC 5322, an IMAP `INTERNALDATE` is its own thing, iCalendar writes
//! `20260821T143000Z`, and every tool argument in this workspace is ISO 8601. They are the same instant
//! in four spellings, so they share one type: [`Stamp`], a civil date and time in UTC.
//!
//! A date is a different thing. The day a whole-day event is on, or the day a mail search starts from,
//! has no time and no zone: it is the same day in every zone. So it has its own type, [`Date`], and
//! [`When`] is the one-or-the-other a tool argument or an iCalendar value can be. Turning a date into
//! an instant, or an instant into a date, needs a zone, and that is done in [`crate::tz`], not here.
//! Doing it here was how every whole-day event came out a day early east of UTC.
//!
//! Nothing in this file knows about zones. A parser reads the offset a sender wrote and applies it, so
//! a [`Stamp`] is always UTC; a time that carried no offset is left as the wall clock it is, for a
//! caller that knows which zone to read it in. [`Stamp::iso_at`] writes one back out at an offset,
//! and [`crate::tz`] is what works out which offset that should be.

use std::time::{SystemTime, UNIX_EPOCH};

/// A civil date and time, in UTC.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Stamp {
    pub year: i64,
    /// 1 to 12.
    pub month: u32,
    /// 1 to 31.
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

/// A calendar date, with no time and no zone.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Date {
    pub year: i64,
    /// 1 to 12.
    pub month: u32,
    /// 1 to 31.
    pub day: u32,
}

/// A date, or an instant: the two things a time argument and an iCalendar value can be.
///
/// A tool that takes one accepts both, and the form of the value says which it is: `2026-08-21` is a
/// day, `2026-08-21T14:30` is a time. An event whose start is a day is a whole-day event, so there is
/// no flag to keep in step with the value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum When {
    Day(Date),
    At(Stamp),
}

impl From<Stamp> for When {
    fn from(instant: Stamp) -> When {
        When::At(instant)
    }
}

impl Date {
    /// `2026-08-21`, the form every tool argument and result uses for a date.
    pub fn iso(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// `20260821`, an iCalendar DATE, which is what a whole-day event carries.
    pub fn ical(&self) -> String {
        format!("{:04}{:02}{:02}", self.year, self.month, self.day)
    }

    /// `21-Aug-2026`, the only date form IMAP SEARCH accepts.
    pub fn imap(&self) -> String {
        format!(
            "{:02}-{}-{}",
            self.day,
            MONTHS[self.month as usize - 1],
            self.year
        )
    }

    /// Move by whole days, which is how a whole-day event's exclusive end is built.
    pub fn plus_days(&self, days: i64) -> Date {
        let (year, month, day) =
            civil_from_days(days_from_civil(self.year, self.month, self.day) + days);
        Date { year, month, day }
    }

    /// Midnight at the start of this day, as a wall clock with no zone. Which instant that is depends
    /// on the zone, and [`crate::tz`] answers that.
    pub fn midnight(&self) -> Stamp {
        Stamp {
            year: self.year,
            month: self.month,
            day: self.day,
            hour: 0,
            minute: 0,
            second: 0,
        }
    }
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];

impl Stamp {
    /// This instant.
    pub fn now() -> Stamp {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            // A clock before 1970 is a broken machine, not something to model. Answer the epoch and let
            // the timestamps look wrong, rather than panic inside a mail send.
            .unwrap_or(0);
        Stamp::from_unix(secs)
    }

    /// The instant `seconds` after the epoch.
    pub fn from_unix(seconds: i64) -> Stamp {
        // Floor division, so an instant before 1970 lands on the right day rather than truncating
        // towards zero and gaining one.
        let days = seconds.div_euclid(86_400);
        let rest = seconds.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        Stamp {
            year,
            month,
            day,
            hour: (rest / 3600) as u32,
            minute: (rest / 60 % 60) as u32,
            second: (rest % 60) as u32,
        }
    }

    /// Seconds since the epoch.
    pub fn unix(&self) -> i64 {
        days_from_civil(self.year, self.month, self.day) * 86_400
            + i64::from(self.hour) * 3600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }

    /// `Thu, 21 Aug 2026 14:30:00 +0000`, for a mail `Date:` header.
    pub fn rfc5322(&self) -> String {
        let weekday =
            WEEKDAYS[days_from_civil(self.year, self.month, self.day).rem_euclid(7) as usize];
        format!(
            "{weekday}, {:02} {} {} {:02}:{:02}:{:02} +0000",
            self.day,
            MONTHS[self.month as usize - 1],
            self.year,
            self.hour,
            self.minute,
            self.second
        )
    }

    /// `2026-08-21T14:30:00Z`, the form every tool argument and result in this workspace uses.
    pub fn iso(&self) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// `2026-08-21T16:30:00+02:00`: the same instant, written as the clock on a wall `offset` seconds
    /// ahead of UTC.
    ///
    /// This is what a tool reports, because a person means a wall clock and a model handed one has no
    /// arithmetic to do. It carries the offset, so it names exactly one instant, exactly as `Z` does.
    /// An offset of zero writes `+00:00` rather than `Z`, so every timestamp on the wire has one shape.
    pub fn iso_at(&self, offset: i32) -> String {
        let wall = self.at(offset);
        let sign = if offset < 0 { '-' } else { '+' };
        let offset = offset.unsigned_abs();
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{sign}{:02}:{:02}",
            wall.year,
            wall.month,
            wall.day,
            wall.hour,
            wall.minute,
            wall.second,
            offset / 3600,
            offset / 60 % 60,
        )
    }

    /// `20260821T143000Z`, an iCalendar UTC date-time (RFC 5545 form 2).
    pub fn ical(&self) -> String {
        format!(
            "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// `20260821T163000`, this instant as the wall clock `offset` seconds ahead of UTC, with no `Z`:
    /// an iCalendar local date-time (RFC 5545 form 3), which a `TZID` parameter names the zone of.
    pub fn ical_at(&self, offset: i32) -> String {
        let wall = self.at(offset);
        format!(
            "{:04}{:02}{:02}T{:02}{:02}{:02}",
            wall.year, wall.month, wall.day, wall.hour, wall.minute, wall.second
        )
    }

    /// The same instant, read as the clock on a wall `offset` seconds ahead of UTC.
    pub fn at(&self, offset: i32) -> Stamp {
        Stamp::from_unix(self.unix() + i64::from(offset))
    }

    /// The calendar date this instant falls on, in UTC.
    pub fn date(&self) -> Date {
        Date {
            year: self.year,
            month: self.month,
            day: self.day,
        }
    }
}

/// Read ISO 8601: `2026-08-21T14:30:00Z`, `...+02:00`, `...-0700`, or a bare `2026-08-21`.
///
/// A bare date is a [`When::Day`]. A time with neither `Z` nor an offset is left where it is: a wall
/// clock with no zone, and this file does not know which zone to read it in. [`crate::tz::parse`] is
/// the one that does. Fractional seconds are read and dropped, because nothing here has a use for them
/// and rejecting a timestamp over them would only be rude.
pub fn parse_iso(text: &str) -> Result<When, String> {
    let text = text.trim();
    let bad = || format!("`{text}` is not an ISO 8601 date or date-time");
    let (date, rest) = match text.split_once(['T', 't', ' ']) {
        Some((date, rest)) => (date, Some(rest)),
        None => (text, None),
    };

    let mut parts = date.split('-');
    let year: i64 = parts.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let month: u32 = parts.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let day: u32 = parts.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(bad());
    }

    let Some(rest) = rest else {
        return Ok(When::Day(Date { year, month, day }));
    };

    // The offset is whatever follows the time, so find where the time ends.
    let (time, offset) = match rest.find(['Z', 'z', '+']) {
        Some(at) => rest.split_at(at),
        // A time carries no `-` of its own, so the first one begins a negative offset. `rest` can be
        // empty here, from a value like `2026-08-21T`, so this looks at the whole of it and slices
        // nothing: `find` on an empty string is `None`, and the time then parses as absent and fails.
        None => match rest.find('-') {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        },
    };

    let mut fields = time.split(':');
    let hour: u32 = fields.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let minute: u32 = fields.next().unwrap_or("0").parse().map_err(|_| bad())?;
    // Fractional seconds ride on the seconds field; take the whole part.
    let seconds = fields.next().unwrap_or("0");
    let second: u32 = seconds
        .split_once('.')
        .map_or(seconds, |(whole, _)| whole)
        .parse()
        .map_err(|_| bad())?;
    if hour > 23 || minute > 59 || second > 60 {
        return Err(bad());
    }

    let stamp = Stamp {
        year,
        month,
        day,
        hour,
        minute,
        second,
    };
    Ok(When::At(Stamp::from_unix(
        stamp.unix() - parse_offset(offset)?,
    )))
}

/// Read `20260821T143000Z`, `20260821T143000` (a wall clock, for the caller to place in its zone), or
/// a DATE `20260821`, which is a [`When::Day`].
pub fn parse_ical(text: &str) -> Result<When, String> {
    let text = text.trim();
    let bad = || format!("`{text}` is not an iCalendar date or date-time");
    let digits = text.trim_end_matches(['Z', 'z']);
    let (date, time) = match digits.split_once(['T', 't']) {
        Some((date, time)) => (date, time),
        None => (digits, ""),
    };
    // Both parts are checked to be ASCII digits before they are sliced by byte. A server-sent value
    // with a multi-byte character in it would otherwise panic the slice.
    if date.len() != 8
        || !date.bytes().all(|b| b.is_ascii_digit())
        || !time.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(bad());
    }
    let number = |s: &str| s.parse::<u32>().map_err(|_| bad());
    let stamp = Stamp {
        year: i64::from(number(&date[0..4])?),
        month: number(&date[4..6])?,
        day: number(&date[6..8])?,
        hour: if time.len() >= 2 {
            number(&time[0..2])?
        } else {
            0
        },
        minute: if time.len() >= 4 {
            number(&time[2..4])?
        } else {
            0
        },
        second: if time.len() >= 6 {
            number(&time[4..6])?
        } else {
            0
        },
    };
    if !(1..=12).contains(&stamp.month) || !(1..=31).contains(&stamp.day) || stamp.hour > 23 {
        return Err(bad());
    }
    Ok(if time.is_empty() {
        When::Day(stamp.date())
    } else {
        When::At(stamp)
    })
}

/// Read an RFC 5322 `Date:` header, such as `Thu, 21 Aug 2026 14:30:00 +0200`.
///
/// The day name is optional and ignored: it is redundant with the date, and a sender that writes the
/// wrong one is not a reason to lose the message's date.
pub fn parse_rfc5322(text: &str) -> Result<Stamp, String> {
    let text = text.trim();
    let bad = || format!("`{text}` is not an RFC 5322 date");
    // Drop the day name, and any comment the sender left in parentheses.
    let body = text.split_once(',').map_or(text, |(_, rest)| rest);
    let body = body.split_once('(').map_or(body, |(before, _)| before);
    let mut fields = body.split_whitespace();

    let day: u32 = fields.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let name = fields.next().ok_or_else(bad)?;
    let month = MONTHS
        .iter()
        .position(|m| m.eq_ignore_ascii_case(name))
        .ok_or_else(bad)? as u32
        + 1;
    let year: i64 = fields.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    // Two-digit years are long obsolete but still arrive. RFC 5322 section 4.3 fixes the reading.
    let year = match year {
        0..=49 => year + 2000,
        50..=99 => year + 1900,
        _ => year,
    };

    let time = fields.next().unwrap_or("00:00:00");
    let mut clock = time.split(':');
    let hour: u32 = clock.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let minute: u32 = clock.next().unwrap_or("0").parse().map_err(|_| bad())?;
    let second: u32 = clock.next().unwrap_or("0").parse().map_err(|_| bad())?;
    if !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return Err(bad());
    }

    let stamp = Stamp {
        year,
        month,
        day,
        hour,
        minute,
        second,
    };
    Ok(Stamp::from_unix(
        stamp.unix() - parse_offset(fields.next().unwrap_or("+0000"))?,
    ))
}

/// Read an IMAP `INTERNALDATE`, such as `21-Aug-2026 14:30:00 +0200`, with or without its quotes.
pub fn parse_internaldate(text: &str) -> Result<Stamp, String> {
    let text = text.trim().trim_matches('"');
    let bad = || format!("`{text}` is not an IMAP INTERNALDATE");
    let mut fields = text.split_whitespace();
    let date = fields.next().ok_or_else(bad)?;
    let mut parts = date.split('-');
    let day: u32 = parts
        .next()
        .ok_or_else(bad)?
        .trim()
        .parse()
        .map_err(|_| bad())?;
    let name = parts.next().ok_or_else(bad)?;
    let month = MONTHS
        .iter()
        .position(|m| m.eq_ignore_ascii_case(name))
        .ok_or_else(bad)? as u32
        + 1;
    let year: i64 = parts.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;

    let time = fields.next().unwrap_or("00:00:00");
    let mut clock = time.split(':');
    let hour: u32 = clock.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let minute: u32 = clock.next().unwrap_or("0").parse().map_err(|_| bad())?;
    let second: u32 = clock.next().unwrap_or("0").parse().map_err(|_| bad())?;
    if !(1..=31).contains(&day) || hour > 23 {
        return Err(bad());
    }

    let stamp = Stamp {
        year,
        month,
        day,
        hour,
        minute,
        second,
    };
    Ok(Stamp::from_unix(
        stamp.unix() - parse_offset(fields.next().unwrap_or("+0000"))?,
    ))
}

/// Seconds a zone is ahead of UTC: `+0200` is 7200, `Z` and an empty string are 0.
///
/// An obsolete alphabetic zone (`GMT`, `EST`, `PDT`) reads as UTC. RFC 5322 section 4.3 says to treat
/// every one of them as `-0000` because they were widely written wrong, and a few hours of error on an
/// old message beats refusing to show it.
fn parse_offset(text: &str) -> Result<i64, String> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("z") {
        return Ok(0);
    }
    let (sign, rest) = match text.as_bytes()[0] {
        b'+' => (1, &text[1..]),
        b'-' => (-1, &text[1..]),
        _ => return Ok(0),
    };
    // Both `+02:00` and `+0200` occur, so read the digits and ignore the colon.
    let digits: String = rest.chars().filter(char::is_ascii_digit).collect();
    if digits.len() != 4 {
        return Err(format!("`{text}` is not a UTC offset"));
    }
    let hours: i64 = digits[0..2]
        .parse()
        .map_err(|_| format!("`{text}` is not a UTC offset"))?;
    let minutes: i64 = digits[2..4]
        .parse()
        .map_err(|_| format!("`{text}` is not a UTC offset"))?;
    Ok(sign * (hours * 3600 + minutes * 60))
}

/// Days from 1970-01-01 to a civil date, by Howard Hinnant's algorithm. Exact for every year the
/// proleptic Gregorian calendar covers, with no table and no loop.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let month = i64::from(month);
    // March starts the year, which puts the leap day at the end where it stops complicating the maths.
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = (month_prime + if month_prime < 10 { 3 } else { -9 }) as u32;
    (year + i64::from(month <= 2), month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The instant a date-time names. Every test here that reads one wants the `At` half.
    fn at(text: &str) -> Stamp {
        match parse_iso(text).expect(text) {
            When::At(instant) => instant,
            When::Day(_) => panic!("{text} is a date, not a time"),
        }
    }

    #[test]
    fn the_epoch_is_the_first_of_january_1970() {
        let stamp = Stamp::from_unix(0);
        assert_eq!(stamp.iso(), "1970-01-01T00:00:00Z");
        assert_eq!(stamp.unix(), 0);
        assert_eq!(stamp.rfc5322(), "Thu, 01 Jan 1970 00:00:00 +0000");
    }

    /// Every day for four hundred years, which is one whole Gregorian cycle: leap years, century years,
    /// and the four-hundred-year exception all appear in it.
    #[test]
    fn civil_dates_round_trip_across_a_whole_gregorian_cycle() {
        for days in days_from_civil(1800, 1, 1)..days_from_civil(2200, 1, 1) {
            let (year, month, day) = civil_from_days(days);
            assert_eq!(
                days_from_civil(year, month, day),
                days,
                "{year}-{month}-{day}"
            );
        }
    }

    #[test]
    fn the_leap_day_of_2024_is_a_real_date() {
        let stamp = at("2024-02-29T12:00:00Z");
        assert_eq!(stamp.iso(), "2024-02-29T12:00:00Z");
        assert_eq!(stamp.date().plus_days(1).iso(), "2024-03-01");
    }

    /// An offset is applied and then discarded, so the same instant in two zones is one stamp.
    #[test]
    fn an_offset_is_applied_and_the_result_is_utc() {
        let berlin = at("2026-08-21T16:30:00+02:00");
        let utc = at("2026-08-21T14:30:00Z");
        assert_eq!(berlin, utc);
        assert_eq!(at("2026-08-21T07:30:00-0700"), utc);
    }

    /// The form every tool in this workspace reports a time in.
    #[test]
    fn an_instant_writes_as_the_wall_clock_at_an_offset() {
        let instant = at("2026-08-21T14:30:00Z");
        assert_eq!(instant.iso_at(2 * 3600), "2026-08-21T16:30:00+02:00");
        assert_eq!(instant.iso_at(-7 * 3600), "2026-08-21T07:30:00-07:00");
        // A zone that is not a whole number of hours ahead, which several are.
        assert_eq!(instant.iso_at(5 * 3600 + 1800), "2026-08-21T20:00:00+05:30");
        // Zero writes `+00:00`, not `Z`, so every timestamp on the wire has one shape.
        assert_eq!(instant.iso_at(0), "2026-08-21T14:30:00+00:00");
    }

    /// Whatever is written with an offset reads back as the instant it came from.
    #[test]
    fn writing_an_offset_and_reading_it_back_is_the_same_instant() {
        let instant = at("2026-08-21T14:30:00Z");
        for offset in [
            0,
            3600,
            2 * 3600,
            -7 * 3600,
            5 * 3600 + 1800,
            -3 * 3600 - 1800,
        ] {
            let written = instant.iso_at(offset);
            assert_eq!(
                parse_iso(&written).expect(&written),
                When::At(instant),
                "{written}"
            );
        }
    }

    /// A date-time carrying neither `Z` nor an offset is a wall clock with no zone. It is left where
    /// it is; the caller is the one that knows which zone to read it in.
    #[test]
    fn a_time_with_no_zone_is_left_as_the_wall_clock_it_is() {
        assert_eq!(at("2026-08-21T16:30:00").iso(), "2026-08-21T16:30:00Z");
    }

    #[test]
    fn fractional_seconds_are_read_and_dropped() {
        assert_eq!(
            at("2026-08-21T14:30:00.123456Z").iso(),
            "2026-08-21T14:30:00Z"
        );
    }

    /// A date-time with a separator and no time is malformed, but it must fail with a message rather
    /// than panic: the time part is then empty, and the offset search once sliced it at byte one.
    #[test]
    fn a_separator_with_no_time_after_it_is_an_error_not_a_panic() {
        assert!(parse_iso("2026-08-21T").is_err());
        assert!(parse_iso("2026-08-21T ").is_err());
        // A multi-byte first character would also have panicked on a byte-one slice.
        assert!(parse_iso("2026-08-21Té").is_err());
    }

    #[test]
    fn a_mail_date_header_reads_with_or_without_its_day_name() {
        let want = at("2026-08-21T12:30:00Z");
        assert_eq!(
            parse_rfc5322("Thu, 21 Aug 2026 14:30:00 +0200").expect("named"),
            want
        );
        assert_eq!(
            parse_rfc5322("21 Aug 2026 14:30:00 +0200").expect("bare"),
            want
        );
        assert_eq!(
            parse_rfc5322("Thu, 21 Aug 2026 14:30:00 +0200 (CEST)").expect("commented"),
            want
        );
    }

    /// RFC 5322 section 4.3: an obsolete alphabetic zone reads as UTC rather than failing the parse.
    #[test]
    fn an_obsolete_alphabetic_zone_reads_as_utc() {
        assert_eq!(
            parse_rfc5322("Thu, 21 Aug 2026 14:30:00 GMT")
                .expect("gmt")
                .iso(),
            "2026-08-21T14:30:00Z"
        );
    }

    #[test]
    fn a_two_digit_year_follows_the_rfc_rule() {
        assert_eq!(
            parse_rfc5322("21 Aug 26 00:00:00 +0000").expect("26").year,
            2026
        );
        assert_eq!(
            parse_rfc5322("21 Aug 99 00:00:00 +0000").expect("99").year,
            1999
        );
    }

    #[test]
    fn an_internaldate_reads_with_its_offset() {
        assert_eq!(
            parse_internaldate("\"21-Aug-2026 14:30:00 +0200\"")
                .expect("quoted")
                .iso(),
            "2026-08-21T12:30:00Z"
        );
    }

    #[test]
    fn an_icalendar_date_is_told_from_a_date_time() {
        let When::Day(date) = parse_ical("20260821").expect("a date") else {
            panic!("a DATE is a day");
        };
        assert_eq!(date.iso(), "2026-08-21");

        let When::At(stamp) = parse_ical("20260821T143000Z").expect("a date-time") else {
            panic!("a DATE-TIME is an instant");
        };
        assert_eq!(stamp.ical(), "20260821T143000Z");
    }

    /// A bare date is a day, never midnight of some zone, so it is the same day on every machine.
    #[test]
    fn a_bare_iso_date_is_a_day() {
        let When::Day(date) = parse_iso("2026-08-21").expect("a date") else {
            panic!("a bare date is a day");
        };
        assert_eq!(date.imap(), "21-Aug-2026");
        assert_eq!(date.ical(), "20260821");
        assert_eq!(date.plus_days(11).iso(), "2026-09-01");
    }

    /// A time with a character the slice would cut in half is refused, never a panic.
    #[test]
    fn a_time_with_a_multi_byte_character_is_refused() {
        assert!(parse_ical("20260821T1\u{e9}").is_err());
        assert!(parse_ical("20260821T\u{e9}\u{e9}").is_err());
    }

    #[test]
    fn a_date_that_is_not_one_says_so_and_repeats_what_it_was_given() {
        assert!(
            parse_iso("last tuesday")
                .unwrap_err()
                .contains("last tuesday")
        );
        assert!(parse_ical("2026-08-21").unwrap_err().contains("2026-08-21"));
        assert!(
            parse_rfc5322("21 Foo 2026 00:00:00 +0000")
                .unwrap_err()
                .contains("Foo")
        );
    }
}
