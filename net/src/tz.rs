//! Turning a local time into the instant it names, by reading the machine's own zone files.
//!
//! A calendar entry written on a phone says `DTSTART;TZID=Europe/Berlin:20260821T143000`. That is a
//! wall clock, not an instant: which instant it is depends on whether summer time was in force. Get it
//! wrong and every event in half the year is reported an hour out.
//!
//! So this reads `/usr/share/zoneinfo`, in the TZif format `tzdata` ships and every C library already
//! uses. The alternative was to carry the rules in the binary, which then go stale when a country
//! changes its mind, or to report the wall clock and let the reader guess.
//!
//! Both directions are here. [`to_utc`] reads the wall clock a server sent, and [`offset_at`] gives the
//! offset to write one back out with, which is how a tool reports a time as the clock on somebody's
//! wall rather than as UTC.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use crate::Stamp;
use crate::date::{Date, When};

/// The transitions of one zone: when the offset last changed, and what it changed to.
struct Zone {
    /// Transition instants, in seconds since the epoch, ascending.
    at: Vec<i64>,
    /// The offset from UTC in force from `at[i]` until `at[i + 1]`.
    offset: Vec<i32>,
    /// The offset before the first transition.
    first: i32,
}

impl Zone {
    /// The offset from UTC in force at an instant.
    fn offset_at(&self, instant: i64) -> i32 {
        // `partition_point` gives the count of transitions at or before this instant, so subtracting
        // one indexes the one in force. Zero means the instant is before the first transition.
        match self.at.partition_point(|when| *when <= instant) {
            0 => self.first,
            n => self.offset[n - 1],
        }
    }
}

static ZONES: Mutex<Option<HashMap<String, Option<Zone>>>> = Mutex::new(None);

fn zones() -> MutexGuard<'static, Option<HashMap<String, Option<Zone>>>> {
    // A poisoned cache here costs one file read to rebuild, so it is cleared rather than fatal.
    // `mcp::lock` is the other case: backend state that a panic left half-written cannot be rebuilt,
    // so that one stops the daemon.
    ZONES.lock().unwrap_or_else(|poisoned| {
        let mut guard = poisoned.into_inner();
        *guard = None;
        guard
    })
}

/// The instant a wall clock in `zone` names.
///
/// `None` when the zone is not one this machine has. The caller then reports the wall clock as it was
/// written, which is wrong by an offset but is at least the sender's own text.
///
/// An hour that summer time skips has no instant, and an hour it repeats has two. The lookup below
/// takes one refining step and stops, which settles both: a skipped wall clock lands just after the
/// gap, and a repeated one lands on the second of its two. The standard settles neither, so every
/// client picks, and these are the picks that need no rule of their own.
pub fn to_utc(zone: &str, local: Stamp) -> Option<Stamp> {
    let mut cache = zones();
    let cache = cache.get_or_insert_with(HashMap::new);
    let loaded = cache.entry(zone.to_owned()).or_insert_with(|| load(zone));
    let loaded = loaded.as_ref()?;

    // The wall clock read as if it were already UTC. That is wrong by the offset, which is at most a
    // day, so it lands in the right neighbourhood for the lookup below.
    let guess = local.unix();
    let offset = loaded.offset_at(guess - i64::from(loaded.offset_at(guess)));
    Some(Stamp::from_unix(guess - i64::from(offset)))
}

/// How far ahead of UTC `zone` is at an instant, in seconds. `None` when the machine lacks the zone.
///
/// This is what turns a stored instant back into the clock on somebody's wall. It is the inverse of
/// [`to_utc`], and unlike that one it needs no refining step: an instant names exactly one offset,
/// where a wall clock may name two or none.
pub fn offset_at(zone: &str, instant: Stamp) -> Option<i32> {
    let mut cache = zones();
    let cache = cache.get_or_insert_with(HashMap::new);
    let loaded = cache.entry(zone.to_owned()).or_insert_with(|| load(zone));
    Some(loaded.as_ref()?.offset_at(instant.unix()))
}

/// The zone this machine keeps its clocks in, such as `Europe/Berlin`.
///
/// `None` when there is nothing to read, which is a container with no `tzdata`. A caller then reports
/// UTC and says so, rather than reporting a local time it cannot work out.
///
/// Three places, in the order a C library reads them: `TZ` if somebody set it, then `/etc/localtime`,
/// which is a symlink into the zone directory, then Debian's `/etc/timezone`.
pub fn local_zone() -> Option<String> {
    if let Some(named) = std::env::var_os("TZ") {
        let named = named
            .to_string_lossy()
            .trim()
            .trim_start_matches(':')
            .to_owned();
        if !named.is_empty() {
            return Some(named);
        }
    }

    // The symlink is `/usr/share/zoneinfo/Europe/Berlin` on some machines and the relative
    // `../usr/share/zoneinfo/Europe/Berlin` on others, so the marker is what to cut on, not a prefix.
    if let Ok(target) = std::fs::read_link("/etc/localtime") {
        let target = target.to_string_lossy();
        if let Some((_, zone)) = target.rsplit_once("zoneinfo/") {
            let zone = zone.trim();
            if !zone.is_empty() {
                return Some(zone.to_owned());
            }
        }
    }

    if let Ok(named) = std::fs::read_to_string("/etc/timezone") {
        let named = named.trim();
        if !named.is_empty() {
            return Some(named.to_owned());
        }
    }
    None
}

/// The zone this machine keeps, and how far ahead of UTC it is at an instant.
///
/// Falls back to `("UTC", 0)` when there is no zone to read, which says plainly what it did rather
/// than reporting a local time it could not work out.
pub fn here(instant: Stamp) -> (String, i32) {
    match local_zone().and_then(|zone| offset_at(&zone, instant).map(|offset| (zone, offset))) {
        Some(found) => found,
        None => ("UTC".to_owned(), 0),
    }
}

/// Read a time somebody here wrote: `2026-08-21T16:30:00`, `...+02:00`, `...Z`, or a bare
/// `2026-08-21`.
///
/// A time that names its zone is taken at its word. One that does not is a wall clock, and it is read
/// as this machine's, because that is what a person writing it meant. A bare date is a day, not a
/// midnight: [`When::instant`] and [`When::date`] are how a caller that needs the other kind gets it.
///
/// This is the one place a tool argument becomes an instant, so it is the one place that rule lives.
///
/// It shares its name with [`crate::date::parse_iso`] and the other parsers next door, and the
/// difference between them is the whole reason this one exists: `date::parse_iso` leaves a time that
/// names no zone exactly where it is, and this reads that same time as the clock on this machine's
/// wall. Reach for the wrong one and every zoneless timestamp is silently out by an offset.
pub fn parse(text: &str) -> Result<When, String> {
    match crate::date::parse_iso(text)? {
        When::At(wall) if !names_a_zone(text) => Ok(When::At(here_to_utc(wall))),
        read => Ok(read),
    }
}

/// Write a day as `2026-08-21`, or an instant as the clock on this machine's wall with the offset
/// that says which wall.
///
/// The inverse of [`parse`], and the form every tool in this workspace reports a time in. A `Stamp`
/// is accepted directly, so `format(Stamp::now())` needs no wrapping.
pub fn format(when: impl Into<When>) -> String {
    match when.into() {
        When::Day(date) => date.iso(),
        When::At(instant) => instant.iso_at(here(instant).1),
    }
}

impl When {
    /// The instant this names. A day begins at midnight on this machine's wall, which is what a
    /// person asking for events "from the 21st" means.
    pub fn instant(self) -> Stamp {
        match self {
            When::At(instant) => instant,
            When::Day(date) => here_to_utc(date.midnight()),
        }
    }

    /// The day this falls on. An instant is placed on this machine's wall first, so a time late in the
    /// evening here is today, whatever day UTC has reached.
    pub fn date(self) -> Date {
        match self {
            When::Day(date) => date,
            When::At(instant) => instant.at(here(instant).1).date(),
        }
    }
}

/// A wall clock on this machine's wall, as the instant it names. With no zone files to read, the
/// wall clock is left as it is, which is wrong by the offset and is at least the text as written.
pub fn here_to_utc(wall: Stamp) -> Stamp {
    local_zone()
        .and_then(|zone| to_utc(&zone, wall))
        .unwrap_or(wall)
}

/// Whether an ISO 8601 string carries `Z` or a UTC offset.
///
/// The date's own hyphens are not offsets, so only what follows the `T` is looked at. A bare date has
/// no time and so no zone.
fn names_a_zone(text: &str) -> bool {
    let text = text.trim();
    let Some((_, time)) = text.split_once(['T', 't', ' ']) else {
        return false;
    };
    // A time carries no `-` of its own, so any `-` after the `T` is a negative offset. Looking at the
    // whole of `time` rather than `time[1..]` never panics on an empty time part such as `2026-08-21T`.
    time.ends_with(['Z', 'z']) || time.contains('+') || time.contains('-')
}

/// Read one zone file. Only the 64-bit block of a version 2 or 3 file is used; a version 1 file has
/// not been shipped by any distribution this century.
fn load(zone: &str) -> Option<Zone> {
    // A TZID arrives from the server, so it must not be able to name a file outside the zone directory.
    if zone.is_empty()
        || zone.starts_with('/')
        || zone
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || !zone
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_+-".contains(&b))
    {
        return None;
    }

    let bytes = std::fs::read(format!("/usr/share/zoneinfo/{zone}")).ok()?;
    if bytes.len() < 44 || &bytes[..4] != b"TZif" {
        return None;
    }
    let version = bytes[4];
    if version != b'2' && version != b'3' && version != b'4' {
        return None;
    }

    // Skip the version 1 block, whose only purpose now is to be skipped, and read the header of the
    // 64-bit block that follows it.
    let after_v1 = block_end(&bytes, 20, 4)?;
    let second = after_v1 + 20;
    read_block(&bytes, second, 8)
}

/// Where the data block whose header starts at `header` ends. `width` is 4 or 8 bytes per time.
fn block_end(bytes: &[u8], header: usize, width: usize) -> Option<usize> {
    let counts = counts(bytes, header)?;
    let (isut, isstd, leap, times, types, chars) = counts;
    let start = header + 24;
    Some(start + times * (width + 1) + types * 6 + chars + leap * (width + 4) + isstd + isut)
}

/// The six counts every TZif header carries, in the order the format defines.
fn counts(bytes: &[u8], header: usize) -> Option<(usize, usize, usize, usize, usize, usize)> {
    let field = |i: usize| -> Option<usize> {
        let at = header + i * 4;
        let four: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
        Some(u32::from_be_bytes(four) as usize)
    };
    Some((
        field(0)?,
        field(1)?,
        field(2)?,
        field(3)?,
        field(4)?,
        field(5)?,
    ))
}

/// Read the transitions and offsets out of one data block.
fn read_block(bytes: &[u8], header: usize, width: usize) -> Option<Zone> {
    let (_, _, _, times, types, _) = counts(bytes, header)?;
    if types == 0 {
        return None;
    }
    let mut at = header + 24;

    let mut transitions = Vec::with_capacity(times);
    for _ in 0..times {
        let eight: [u8; 8] = bytes.get(at..at + width)?.try_into().ok()?;
        transitions.push(i64::from_be_bytes(eight));
        at += width;
    }

    let indices = bytes.get(at..at + times)?.to_vec();
    at += times;

    // Each type is a 4-byte offset, a one-byte summer-time flag, and a one-byte name index.
    let mut offsets = Vec::with_capacity(types);
    let mut standard = Vec::with_capacity(types);
    for _ in 0..types {
        let four: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
        offsets.push(i32::from_be_bytes(four));
        standard.push(bytes.get(at + 4)? == &0);
        at += 6;
    }

    // Before the first transition the format says to use the first type that is not summer time, and
    // type zero if every type is.
    let first = standard
        .iter()
        .position(|is_standard| *is_standard)
        .map_or(offsets[0], |i| offsets[i]);

    Some(Zone {
        at: transitions,
        offset: indices
            .iter()
            .map(|i| *offsets.get(*i as usize).unwrap_or(&first))
            .collect(),
        first,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The instant an ISO date-time names, with no zone applied. What `to_utc` takes as a wall clock.
    fn wall(text: &str) -> Stamp {
        match crate::date::parse_iso(text).expect(text) {
            When::At(instant) => instant,
            When::Day(_) => panic!("{text} is a date, not a time"),
        }
    }

    /// The instant `parse` reads from a time.
    fn read(text: &str) -> Stamp {
        match parse(text).expect(text) {
            When::At(instant) => instant,
            When::Day(_) => panic!("{text} is a date, not a time"),
        }
    }

    /// Whether this machine has the zone files at all. A container without `tzdata` has none, and a
    /// test that then failed would be reporting the container, not the code.
    fn have_zones() -> bool {
        std::path::Path::new("/usr/share/zoneinfo/Europe/Berlin").exists()
    }

    /// Summer and winter in one zone, which is the whole reason this file exists. Berlin is UTC+2 in
    /// August and UTC+1 in January.
    #[test]
    fn a_wall_clock_becomes_the_right_instant_in_both_halves_of_the_year() {
        if !have_zones() {
            return;
        }
        let summer = wall("2026-08-21T14:30:00Z");
        assert_eq!(
            to_utc("Europe/Berlin", summer).expect("berlin").iso(),
            "2026-08-21T12:30:00Z"
        );
        let winter = wall("2026-01-21T14:30:00Z");
        assert_eq!(
            to_utc("Europe/Berlin", winter).expect("berlin").iso(),
            "2026-01-21T13:30:00Z"
        );
    }

    /// The hours either side of a transition, where an off-by-one in the search shows up. Central
    /// European summer time ended at 03:00 local on 2026-10-25, so 01:00 is still +2 and 04:00 is +1.
    #[test]
    fn the_hours_around_a_summer_time_change_land_correctly() {
        if !have_zones() {
            return;
        }
        let before = wall("2026-10-25T01:00:00Z");
        let after = wall("2026-10-25T04:00:00Z");
        assert_eq!(
            to_utc("Europe/Berlin", before).expect("before").iso(),
            "2026-10-24T23:00:00Z"
        );
        assert_eq!(
            to_utc("Europe/Berlin", after).expect("after").iso(),
            "2026-10-25T03:00:00Z"
        );
    }

    /// The two wall clocks that name no instant, or two. Pinned so a later change to the search cannot
    /// move them without somebody deciding to.
    #[test]
    fn a_repeated_hour_takes_the_later_offset_and_a_skipped_one_moves_forward() {
        if !have_zones() {
            return;
        }
        // 02:00 on 2026-10-25 in Berlin happens twice. The second one, +1, is 01:00 UTC.
        let repeated = wall("2026-10-25T02:00:00Z");
        assert_eq!(
            to_utc("Europe/Berlin", repeated).expect("berlin").iso(),
            "2026-10-25T01:00:00Z"
        );

        // 02:30 on 2026-03-29 in Berlin never happens: the clock jumps 02:00 to 03:00. It lands just
        // past the gap, at 01:30 UTC, which is 03:30 local.
        let skipped = wall("2026-03-29T02:30:00Z");
        assert_eq!(
            to_utc("Europe/Berlin", skipped).expect("berlin").iso(),
            "2026-03-29T01:30:00Z"
        );
    }

    #[test]
    fn utc_and_a_zone_that_never_changes_come_back_unchanged() {
        if !have_zones() {
            return;
        }
        let noon = wall("2026-08-21T12:00:00Z");
        assert_eq!(to_utc("UTC", noon).expect("utc"), noon);
    }

    /// A zone the machine does not have, so the caller can fall back rather than report a wrong time.
    #[test]
    fn an_unknown_zone_is_none() {
        assert_eq!(to_utc("Mars/Olympus_Mons", Stamp::now()), None);
        assert_eq!(offset_at("Mars/Olympus_Mons", Stamp::now()), None);
    }

    /// The offset a tool writes a time back out with. Berlin is two hours ahead in August and one in
    /// January, which is the pair that catches a lookup ignoring the transitions.
    #[test]
    fn the_offset_at_an_instant_follows_summer_time() {
        if !have_zones() {
            return;
        }
        let august = wall("2026-08-21T12:30:00Z");
        let january = wall("2026-01-21T12:30:00Z");
        assert_eq!(offset_at("Europe/Berlin", august), Some(2 * 3600));
        assert_eq!(offset_at("Europe/Berlin", january), Some(3600));
        assert_eq!(offset_at("UTC", august), Some(0));
    }

    /// Reading a wall clock and writing one are inverses, which is the property every timestamp in
    /// both backends now depends on.
    #[test]
    fn reading_a_wall_clock_and_writing_one_are_inverses() {
        if !have_zones() {
            return;
        }
        for iso in [
            "2026-08-21T14:30:00Z",
            "2026-01-21T14:30:00Z",
            // Either side of both transitions, but not inside the repeated hour: see below.
            "2026-03-29T00:30:00Z",
            "2026-03-29T01:30:00Z",
            "2026-10-24T23:30:00Z",
            "2026-10-25T01:30:00Z",
        ] {
            let instant = wall(iso);
            let offset = offset_at("Europe/Berlin", instant).expect("an offset");
            // The wall clock in Berlin at that instant, read back as an instant, is where we started.
            let wall = Stamp::from_unix(instant.unix() + i64::from(offset));
            assert_eq!(to_utc("Europe/Berlin", wall), Some(instant), "{iso}");
        }
    }

    /// The one hour where the round trip above cannot hold, and why that is not a fault.
    ///
    /// When summer time ends, one wall clock names two instants. Writing either one out gives the
    /// same clock, so reading it back can only return one of them - [`to_utc`] returns the second, as
    /// its own documentation says. A timestamp this backend reports carries its offset, so the two are
    /// still told apart on the wire; it is only the bare wall clock that cannot be.
    #[test]
    fn the_repeated_hour_is_the_one_place_the_round_trip_cannot_hold() {
        if !have_zones() {
            return;
        }
        let first = wall("2026-10-25T00:30:00Z");
        let second = wall("2026-10-25T01:30:00Z");

        // Two instants, one hour apart, two different offsets, and the same clock on the wall.
        assert_eq!(offset_at("Europe/Berlin", first), Some(2 * 3600));
        assert_eq!(offset_at("Europe/Berlin", second), Some(3600));
        let wall_of = |instant: Stamp| {
            Stamp::from_unix(
                instant.unix() + i64::from(offset_at("Europe/Berlin", instant).expect("offset")),
            )
        };
        assert_eq!(
            wall_of(first),
            wall_of(second),
            "the hour repeats, so the clocks match"
        );

        // Reading that clock back gives the second of the two, for both.
        assert_eq!(to_utc("Europe/Berlin", wall_of(first)), Some(second));
        assert_eq!(to_utc("Europe/Berlin", wall_of(second)), Some(second));
    }

    /// Which spellings carry a zone and which are a bare wall clock. Getting this wrong would read
    /// every `Z` timestamp a server sent as a local one, shifting it by the offset.
    #[test]
    fn a_time_that_names_its_zone_is_told_from_one_that_does_not() {
        for zoned in [
            "2026-08-21T14:30:00Z",
            "2026-08-21T14:30:00z",
            "2026-08-21T16:30:00+02:00",
            "2026-08-21T07:30:00-07:00",
            "2026-08-21T16:30:00+0200",
        ] {
            assert!(names_a_zone(zoned), "{zoned} was read as having no zone");
        }
        for floating in ["2026-08-21T16:30:00", "2026-08-21", "2026-08-21T16:30"] {
            assert!(
                !names_a_zone(floating),
                "{floating} was read as naming a zone"
            );
        }
        // A separator with an empty time part named no zone, and must not panic looking: this once
        // sliced the time at byte one.
        assert!(!names_a_zone("2026-08-21T"));
    }

    /// A tool argument becomes an instant here, and this is the rule: say the zone and it is taken at
    /// its word; say nothing and it is this machine's wall clock.
    #[test]
    fn a_tool_argument_with_no_zone_is_read_as_the_local_wall_clock() {
        assert_eq!(
            read("2026-08-21T14:30:00Z").iso(),
            "2026-08-21T14:30:00Z",
            "a stated zone is left alone"
        );
        assert_eq!(
            read("2026-08-21T16:30:00+02:00").iso(),
            "2026-08-21T14:30:00Z"
        );

        if !have_zones() || local_zone().as_deref() != Some("Europe/Berlin") {
            return;
        }
        // On a machine set to Berlin, a bare 16:30 in August is 14:30 UTC.
        assert_eq!(read("2026-08-21T16:30:00").iso(), "2026-08-21T14:30:00Z");
    }

    /// What a tool reports, and that it survives being sent back.
    #[test]
    fn an_instant_shows_as_a_wall_clock_that_reads_back_the_same() {
        let instant = wall("2026-08-21T14:30:00Z");
        let shown = format(instant);
        assert!(
            shown.contains('+') || shown.contains('-'),
            "{shown} carries no offset"
        );
        assert_eq!(
            parse(&shown).expect(&shown),
            When::At(instant),
            "{shown} did not read back"
        );
    }

    /// A machine with no zone at all says UTC rather than guessing.
    #[test]
    fn with_no_zone_to_read_the_answer_is_utc_and_says_so() {
        let (zone, offset) = here(Stamp::now());
        if local_zone().is_none() {
            assert_eq!((zone.as_str(), offset), ("UTC", 0));
        } else {
            assert!(!zone.is_empty());
        }
    }

    /// The machine running this has a zone, and it is one the zone reader can load. If this fails,
    /// every timestamp both backends report falls back to UTC.
    #[test]
    fn this_machine_names_a_zone_that_can_be_read() {
        if !have_zones() {
            return;
        }
        let zone = local_zone().expect("a local zone");
        assert!(
            zone.contains('/') || zone == "UTC",
            "{zone} is not a zone name"
        );
        assert!(
            offset_at(&zone, Stamp::now()).is_some(),
            "{zone} could not be loaded"
        );
    }

    /// The TZID comes off the wire, so it must not be able to name a file elsewhere.
    #[test]
    fn a_tzid_cannot_escape_the_zone_directory() {
        for hostile in [
            "../../etc/passwd",
            "/etc/passwd",
            "Europe/../../etc/passwd",
            "",
        ] {
            assert!(load(hostile).is_none(), "{hostile} was read");
        }
    }

    /// A bare date stays a day through `parse`, and becomes midnight here only when asked for an
    /// instant. On this machine, east of UTC, that instant is the evening before in UTC, and the day
    /// read back from it is still the same day.
    #[test]
    fn a_day_is_the_same_day_here_and_back() {
        let When::Day(day) = parse("2026-08-21").expect("a day") else {
            panic!("a bare date must stay a day");
        };
        assert_eq!(day.iso(), "2026-08-21");
        assert_eq!(format(When::Day(day)), "2026-08-21");

        let midnight = When::Day(day).instant();
        assert_eq!(When::At(midnight).date().iso(), "2026-08-21");
        if have_zones() && local_zone().as_deref() == Some("Europe/Berlin") {
            assert_eq!(midnight.iso(), "2026-08-20T22:00:00Z");
        }
    }
}
