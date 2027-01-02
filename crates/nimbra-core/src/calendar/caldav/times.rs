//! When the events of a file are: the time zones it names, and each time of one that repeats.
//! A CalDAV server gives a series as its rule. The times are counted here as RFC 5545 has
//! them, for any rule and not only those that can be chosen in Nimbra.

use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::{
    DateTime, Datelike as _, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime,
    Offset as _, TimeZone as _, Timelike as _, Utc, Weekday,
};
use chrono_tz::Tz;

use super::super::When;
use super::super::series::{self, DAYS, Rule};
use super::ical::{Component, Line};

/// How many days, weeks... a rule is followed for: past any series anyone has, and what stops
/// one made to go on for ever.
const MOST_TURNS: i64 = 200_000;
/// The most times of one series in what is asked for at once.
const MOST_TIMES: usize = 5_000;
/// The most days and hours tried for them, and the most hours a rule has in one day: one for
/// each minute.
const MOST_TRIED: usize = 5_000_000;
const MOST_HOURS: usize = 1_440;

/// The time zones a file names.
#[derive(Debug, Default)]
pub(super) struct Zones(HashMap<String, Tz>);

impl Zones {
    pub fn of(calendar: &Component) -> Self {
        let described = calendar.children("VTIMEZONE").filter_map(|zone| {
            let name = zone.said("TZID");
            let known = by_name(&name)
                .or_else(|| by_name(&zone.said("X-LIC-LOCATION")))
                .or_else(|| like(zone))?;
            Some((name, known))
        });
        Zones(described.collect())
    }

    /// `None` for one that nobody knows and the file does not describe.
    pub fn named(&self, name: &str) -> Option<Tz> {
        self.0.get(name).copied().or_else(|| by_name(name))
    }

    /// The zone `line` says its hour in. `None` when it says none, or one that is not known.
    pub fn at(&self, line: &Line) -> Option<Tz> {
        match line.value.trim().ends_with('Z') {
            true => Some(Tz::UTC),
            false => self.named(&line.param("TZID")?),
        }
    }

    /// The first of the times `line` has.
    pub fn when(&self, line: &Line) -> Option<When> {
        self.whens(line).next()
    }

    pub fn whens<'a>(&self, line: &'a Line) -> impl Iterator<Item = When> + 'a {
        let zone = self.at(line).unwrap_or_else(here);
        let values = line.value.split(',');
        // A period is known by its start.
        values.filter_map(move |value| read(value.split('/').next()?.trim(), zone))
    }
}

/// The time zone here: an hour without any is on the clock of whoever reads it.
pub(super) fn here() -> Tz {
    super::super::zone().parse().unwrap_or(Tz::UTC)
}

/// By its own name, by Windows', or at the end of a longer one, as some apps write it
/// ("/mozilla.org/20050126_1/Europe/Paris").
fn by_name(name: &str) -> Option<Tz> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let mut tail = name;
    loop {
        if let Ok(zone) = series::zone(tail) {
            return Some(zone);
        }
        tail = tail.split_once('/')?.1;
    }
}

/// A zone that keeps the clock `described`: the one here when it does, else any.
fn like(described: &Component) -> Option<Tz> {
    let latest = |name: &'static str| {
        let of_name = described.children(name);
        of_name.max_by_key(|part| part.said("DTSTART"))
    };
    let offset = |part: &Component| seconds(&part.said("TZOFFSETTO"));
    let standard = offset(latest("STANDARD")?)?;
    let (january, july) = match latest("DAYLIGHT") {
        None => (standard, standard),
        Some(part) => {
            let month: u32 = part.said("DTSTART").get(4..6)?.parse().ok()?;
            match (2..=7).contains(&month) {
                true => (standard, offset(part)?),
                false => (offset(part)?, standard),
            }
        }
    };
    let year = Utc::now().year();
    let keeps = |zone: &Tz| {
        [(1, january), (7, july)]
            .into_iter()
            .all(|(month, offset)| {
                let day = Utc.with_ymd_and_hms(year, month, 15, 12, 0, 0).single();
                day.is_some_and(|day| offset_of(day, *zone) == offset)
            })
    };
    std::iter::once(here())
        .chain(chrono_tz::TZ_VARIANTS)
        .find(keeps)
}

fn offset_of(at: DateTime<Utc>, zone: Tz) -> i32 {
    at.with_timezone(&zone).offset().fix().local_minus_utc()
}

/// `+0130` in seconds.
fn seconds(offset: &str) -> Option<i32> {
    let (sign, digits) = match offset.trim().split_at_checked(1)? {
        ("+", digits) => (1, digits),
        ("-", digits) => (-1, digits),
        _ => return None,
    };
    let part = |from: usize| digits.get(from..from + 2)?.parse::<i32>().ok();
    Some(sign * (part(0)? * 3600 + part(2)? * 60 + part(4).unwrap_or(0)))
}

fn read(value: &str, zone: Tz) -> Option<When> {
    if value.len() == 8 {
        let day = NaiveDate::parse_from_str(value, "%Y%m%d").ok()?;
        return Some(When::Day(day));
    }
    let clock = value.strip_suffix('Z').unwrap_or(value);
    let clock = NaiveDateTime::parse_from_str(clock, "%Y%m%dT%H%M%S").ok()?;
    match value.ends_with('Z') {
        true => Some(When::At(clock.and_utc())),
        false => Some(When::At(at_clock(clock, zone))),
    }
}

/// The moment a clock in `zone` shows `clock`: the first of two, and an hour later for one
/// that is skipped.
fn at_clock(clock: NaiveDateTime, zone: Tz) -> DateTime<Utc> {
    match zone.from_local_datetime(&clock) {
        LocalResult::Single(at) | LocalResult::Ambiguous(at, _) => at.to_utc(),
        LocalResult::None => {
            let after = zone.from_local_datetime(&(clock + Duration::hours(1)));
            after.earliest().map_or(clock.and_utc(), |at| at.to_utc())
        }
    }
}

/// `name` at `when`, on the clock of `zone` where that says which moment it is.
pub(super) fn line(name: &str, when: When, zone: Tz) -> Line {
    match when {
        When::Day(day) => Line::new(name, day.format("%Y%m%d").to_string()).with("VALUE", "DATE"),
        When::At(at) => {
            let clock = at.with_timezone(&zone).naive_local();
            if zone == Tz::UTC || at_clock(clock, zone) != at {
                return Line::new(name, stamp(at));
            }
            Line::new(name, clock.format("%Y%m%dT%H%M%S").to_string()).with("TZID", zone.name())
        }
    }
}

pub(super) fn stamp(at: DateTime<Utc>) -> String {
    at.format("%Y%m%dT%H%M%SZ").to_string()
}

/// `-PT15M`: how long, below zero for before.
pub(super) fn duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    let (is_before, text) = match text.strip_prefix('-') {
        Some(text) => (true, text),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let mut total: i64 = 0;
    let mut number = String::new();
    let mut is_empty = true;
    for c in text.strip_prefix('P')?.chars() {
        let unit = match c {
            'T' if number.is_empty() => continue,
            '0'..='9' => {
                number.push(c);
                continue;
            }
            'W' => 7 * 86_400,
            'D' => 86_400,
            'H' => 3_600,
            'M' => 60,
            'S' => 1,
            _ => return None,
        };
        let count: i64 = std::mem::take(&mut number).parse().ok()?;
        total = total.checked_add(count.checked_mul(unit)?)?;
        is_empty = false;
    }
    if is_empty || !number.is_empty() {
        return None;
    }
    Duration::try_seconds(if is_before { -total } else { total })
}

/// When an event is, once.
pub(super) fn span(event: &Component, zones: &Zones) -> Option<(When, When)> {
    let start = zones.when(event.get("DTSTART")?)?;
    let lasts = event.get("DURATION").and_then(|line| duration(&line.value));
    let end = match (event.get("DTEND").and_then(|line| zones.when(line)), lasts) {
        (Some(end), _) => end,
        (None, Some(lasts)) => after(start, lasts),
        (None, None) if start.is_day() => after(start, Duration::days(1)),
        (None, None) => start,
    };
    let is_whole = start.is_day() == end.is_day() && start <= end;
    match (is_whole, start == end && start.is_day()) {
        (true, false) => Some((start, end)),
        // Some apps end a whole day on itself.
        (true, true) => Some((start, after(start, Duration::days(1)))),
        (false, _) => None,
    }
}

pub(super) fn after(when: When, lasts: Duration) -> When {
    match when {
        When::At(at) => When::At(at.checked_add_signed(lasts).unwrap_or(at)),
        When::Day(day) => When::Day(day.checked_add_signed(lasts).unwrap_or(day)),
    }
}

/// How long one time of it is.
pub(super) fn length((start, end): (When, When)) -> Duration {
    match (start, end) {
        (When::At(start), When::At(end)) => end - start,
        (When::Day(start), When::Day(end)) => end - start,
        _ => Duration::zero(),
    }
}

/// The same time of a series: some apps name one that has an hour by its day.
pub(super) fn is_same(one: When, other: When, zone: Tz) -> bool {
    match (one, other) {
        (When::At(at), When::Day(day)) | (When::Day(day), When::At(at)) => {
            at.with_timezone(&zone).date_naive() == day
        }
        (one, other) => one == other,
    }
}

/// Some times of a series, to tell whether one is among them (`is_same`).
pub(super) struct Among {
    whens: HashSet<When>,
    days: HashSet<NaiveDate>,
    zone: Tz,
}

impl Among {
    pub fn new(whens: impl IntoIterator<Item = When>, zone: Tz) -> Self {
        let whens: HashSet<When> = whens.into_iter().collect();
        let day = |when: &When| match when {
            When::At(at) => Some(at.with_timezone(&zone).date_naive()),
            When::Day(_) => None,
        };
        Among {
            days: whens.iter().filter_map(day).collect(),
            whens,
            zone,
        }
    }

    pub fn has(&self, when: When) -> bool {
        self.whens.contains(&when)
            || match when {
                When::At(at) => {
                    let day = at.with_timezone(&self.zone).date_naive();
                    self.whens.contains(&When::Day(day))
                }
                When::Day(day) => self.days.contains(&day),
            }
    }
}

/// Every time a series has, before any was changed by itself.
pub(super) struct Times {
    first: When,
    pub zone: Tz,
    /// All that says when it is was understood.
    is_sure: bool,
    rules: Vec<Rule>,
    added: Vec<When>,
    left_out: Vec<When>,
}

impl Times {
    /// Of an event that repeats.
    pub fn of(event: &Component, zones: &Zones) -> Option<Self> {
        let start = event.get("DTSTART")?;
        let first = zones.when(start)?;
        let whens = |name: &str| {
            let lines = event.lines.iter().filter(|line| line.name == name);
            lines.flat_map(|line| zones.whens(line)).collect::<Vec<_>>()
        };
        let added = whens("RDATE");
        let is_read = |line: &Line| Rule::parse(&line.value).is_ok_and(|rule| is_known(&rule));
        let said = event.all("RDATE").flat_map(|line| line.value.split(','));
        let is_sure = event.get("EXRULE").is_none()
            && event.all("RRULE").all(is_read)
            && said.count() == added.len()
            && (start.param("TZID").is_none() || zones.at(start).is_some());
        // A rule that cannot be read leaves the times that are sure.
        let rules = event
            .all("RRULE")
            .filter_map(|line| Rule::parse(&line.value).ok());
        Some(Times {
            first,
            zone: match first.is_day() {
                true => Tz::UTC,
                false => zones.at(start).unwrap_or_else(here),
            },
            is_sure,
            rules: rules.collect(),
            added,
            left_out: whens("EXDATE"),
        })
    }

    pub fn left_out(&self) -> &[When] {
        &self.left_out
    }

    fn clock(&self, when: When) -> NaiveDateTime {
        series::clock(when, self.zone)
    }

    /// Those that start from `from` until before `to`, in order, without those left out.
    pub fn between(&self, from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<When> {
        self.around(from, to).0
    }

    /// Every one there is, without those left out. `None` when that is not certain: it goes
    /// on without end, or for too long, or something of it is not understood.
    pub fn every(&self) -> Option<Vec<When>> {
        const FAR: i64 = 366 * 200;
        let far = Duration::days(FAR);
        let added = self.added.iter().map(|when| when.moment().to_utc());
        let first = self.first.moment().to_utc();
        let from = added.clone().chain([first]).min()?;
        let to = added.chain([first]).max()?.checked_add_signed(far)?;
        let (all, is_over) = self.around(from, to);
        (self.is_sure && is_over && all.len() < MOST_TIMES).then_some(all)
    }

    /// The same, and whether every rule is known to its end.
    fn around(&self, from: DateTime<Utc>, to: DateTime<Utc>) -> (Vec<When>, bool) {
        let day = Duration::days(1);
        let (first, last) = (
            from.checked_sub_signed(day).unwrap_or(from).naive_utc(),
            to.checked_add_signed(day).unwrap_or(to).naive_utc(),
        );
        let mut times: BTreeSet<When> = BTreeSet::from([self.first]);
        times.extend(&self.added);
        let mut are_over = true;
        for rule in &self.rules {
            let (starts, is_over) = starts(rule, self.clock(self.first), self.zone, first, last);
            are_over &= is_over;
            times.extend(starts.into_iter().map(|clock| match self.first {
                When::Day(_) => When::Day(clock.date()),
                When::At(_) => When::At(at_clock(clock, self.zone)),
            }));
        }
        let left_out = Among::new(self.left_out.iter().copied(), self.zone);
        times.retain(|time| {
            let at = time.moment().to_utc();
            (from..to).contains(&at) && !left_out.has(*time)
        });
        (times.into_iter().take(MOST_TIMES).collect(), are_over)
    }
}

/// Whether nothing in `rule` is new here.
fn is_known(rule: &Rule) -> bool {
    const KNOWN: [&str; 14] = [
        "FREQ",
        "INTERVAL",
        "COUNT",
        "UNTIL",
        "WKST",
        "BYMONTH",
        "BYWEEKNO",
        "BYYEARDAY",
        "BYMONTHDAY",
        "BYDAY",
        "BYSETPOS",
        "BYHOUR",
        "BYMINUTE",
        "BYSECOND",
    ];
    let is_number = |text: &str| text.parse::<i64>().is_ok_and(|number| number > 0);
    rule.names().all(|name| KNOWN.contains(&name)) && rule.get("INTERVAL").is_none_or(is_number)
}

/// The parts of a rule that say which days and hours it is on.
struct Parts {
    months: Vec<i32>,
    weeks: Vec<i32>,
    year_days: Vec<i32>,
    dates: Vec<i32>,
    /// `2TU`: which of them, 0 for all, and which day.
    days: Vec<(i32, Weekday)>,
    places: Vec<i32>,
    hours: Vec<i32>,
    minutes: Vec<i32>,
    seconds: Vec<i32>,
}

impl Parts {
    fn of(rule: &Rule) -> Option<Self> {
        let numbers = |name: &str| -> Option<Vec<i32>> {
            let said = rule.get(name).unwrap_or_default().split(',');
            let said = said.map(str::trim).filter(|number| !number.is_empty());
            said.map(|number| number.parse().ok()).collect()
        };
        let days = rule.get("BYDAY").unwrap_or_default().split(',');
        let days = days.map(str::trim).filter(|day| !day.is_empty());
        let days = days.map(|text| {
            let (nth, name) = text.split_at_checked(text.len().checked_sub(2)?)?;
            let (_, day) = DAYS.iter().find(|(known, _)| *known == name)?;
            let nth = if nth.is_empty() { 0 } else { nth.parse().ok()? };
            Some((nth, *day))
        });
        Some(Parts {
            months: numbers("BYMONTH")?,
            weeks: numbers("BYWEEKNO")?,
            year_days: numbers("BYYEARDAY")?,
            dates: numbers("BYMONTHDAY")?,
            days: days.collect::<Option<_>>()?,
            places: numbers("BYSETPOS")?,
            hours: numbers("BYHOUR")?,
            minutes: numbers("BYMINUTE")?,
            seconds: numbers("BYSECOND")?,
        })
    }

    /// Whether it is on `day`, in a rule that counts in `unit`.
    fn is_on(&self, day: NaiveDate, unit: Unit) -> bool {
        let is_in = |all: &[i32], at: i32, of: i32| {
            all.is_empty() || all.contains(&at) || all.contains(&(at - of - 1))
        };
        let in_month = i32::from(day.num_days_in_month());
        let in_year = if day.leap_year() { 366 } else { 365 };
        let nth = |at: i32, of: i32, nth: i32| match nth {
            0 => true,
            1.. => (at - 1) / 7 + 1 == nth,
            _ => (of - at) / 7 + 1 == -nth,
        };
        let is_named = self.days.is_empty()
            || self.days.iter().any(|(which, name)| {
                *name == day.weekday()
                    && match unit {
                        Unit::Year if self.months.is_empty() => {
                            nth(day.ordinal() as i32, in_year, *which)
                        }
                        Unit::Year | Unit::Month => nth(day.day() as i32, in_month, *which),
                        _ => true,
                    }
            });
        is_named
            && (self.months.is_empty() || self.months.contains(&(day.month() as i32)))
            && (self.weeks.is_empty() || {
                let week = day.iso_week();
                let last = NaiveDate::from_ymd_opt(week.year(), 12, 28);
                let last = last.map_or(52, |day| day.iso_week().week() as i32);
                is_in(&self.weeks, week.week() as i32, last)
            })
            && is_in(&self.year_days, day.ordinal() as i32, in_year)
            && is_in(&self.dates, day.day() as i32, in_month)
    }

    /// Whether a turn of so many seconds that starts at `clock` is one of its hours, minutes...
    fn is_at(&self, clock: NaiveDateTime, seconds: i64) -> bool {
        let is_in = |all: &[i32], at: u32| all.is_empty() || all.contains(&(at as i32));
        is_in(&self.hours, clock.hour())
            && (seconds >= 3_600 || is_in(&self.minutes, clock.minute()))
            && (seconds >= 60 || is_in(&self.seconds, clock.second()))
    }

    /// The hours it has in each day, or how far into each turn that is shorter. `None` when
    /// they are too many.
    fn clocks(&self, first: NaiveTime, unit: Unit) -> Option<Vec<NaiveTime>> {
        let turn = match unit {
            Unit::Less(seconds) => seconds,
            _ => 86_400,
        };
        let or = |all: &[i32], usual: u32, most: u32, longer: i64| -> BTreeSet<u32> {
            if turn <= longer {
                return [0].into();
            }
            let known = all.iter().filter_map(|part| u32::try_from(*part).ok());
            match all.is_empty() {
                true => [usual].into(),
                false => known.filter(|part| *part < most).collect(),
            }
        };
        let hours = or(&self.hours, first.hour(), 24, 3_600);
        let minutes = or(&self.minutes, first.minute(), 60, 60);
        let seconds = or(&self.seconds, first.second(), 60, 1);
        if hours.len() * minutes.len() * seconds.len() > MOST_HOURS {
            return None;
        }
        let mut clocks = Vec::new();
        for hour in &hours {
            for minute in &minutes {
                let of = |second| NaiveTime::from_hms_opt(*hour, *minute, second);
                clocks.extend(seconds.iter().filter_map(|second| of(*second)));
            }
        }
        Some(clocks)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Unit {
    Year,
    Month,
    Week,
    Day,
    /// So many seconds.
    Less(i64),
}

/// The starts `rule` gives a series first at `first`, on its own clock, between `from` and
/// `to`, and whether it gives none after those. More can be given before `from`.
fn starts(
    rule: &Rule,
    first: NaiveDateTime,
    zone: Tz,
    from: NaiveDateTime,
    to: NaiveDateTime,
) -> (Vec<NaiveDateTime>, bool) {
    let nothing = || (Vec::new(), false);
    let unit = match rule.get("FREQ") {
        Some("YEARLY") => Unit::Year,
        Some("MONTHLY") => Unit::Month,
        Some("WEEKLY") => Unit::Week,
        Some("DAILY") => Unit::Day,
        Some("HOURLY") => Unit::Less(3_600),
        Some("MINUTELY") => Unit::Less(60),
        Some("SECONDLY") => Unit::Less(1),
        _ => return nothing(),
    };
    let number = |name: &str| rule.get(name).map(|text| text.parse::<i64>().ok());
    let (Some(mut parts), every, count) = (
        Parts::of(rule),
        number("INTERVAL").flatten().unwrap_or(1).max(1),
        number("COUNT"),
    ) else {
        return nothing();
    };
    if count == Some(None) {
        return nothing();
    }
    let count = count.flatten();
    let until = match rule.get("UNTIL").map(|until| until_of(until, zone)) {
        Some(Some(until)) => until,
        // Until when is not known: only what is sure is.
        Some(None) => return nothing(),
        None => NaiveDateTime::MAX,
    };
    let until = until
        .checked_add_signed(Duration::seconds(1))
        .unwrap_or(until);
    let to = to.min(until);
    // What it does not say is as its first time.
    let has_days = !parts.days.is_empty();
    let has_dates = !parts.dates.is_empty() || !parts.year_days.is_empty();
    match unit {
        Unit::Week if !has_days => parts.days.push((0, first.weekday())),
        Unit::Month if !has_days && !has_dates => parts.dates.push(first.day() as i32),
        Unit::Year if !has_days && !has_dates && !parts.weeks.is_empty() => {
            parts.days.push((0, first.weekday()));
        }
        Unit::Year if !has_days && !has_dates => {
            parts.dates.push(first.day() as i32);
            if parts.months.is_empty() {
                parts.months.push(first.month() as i32);
            }
        }
        _ => {}
    }
    let week_start = DAYS
        .iter()
        .find(|(name, _)| Some(*name) == rule.get("WKST"));
    let week_start = week_start.map_or(Weekday::Mon, |(_, day)| *day);
    let turn = |number: i64| turn_of(unit, first, number * every, week_start);
    // Without a count, nothing before what is asked for has to be known.
    let mut number = 0;
    if count.is_none() && from > first {
        let gone = (from - first).num_seconds();
        let longest = match unit {
            Unit::Year => 366 * 86_400,
            Unit::Month => 31 * 86_400,
            Unit::Week => 7 * 86_400,
            Unit::Day => 86_400,
            Unit::Less(seconds) => seconds,
        };
        number = (gone / longest / every - 1).max(0);
    }
    let Some(clocks) = parts.clocks(first.time(), unit) else {
        return nothing();
    };
    let (mut found, mut told, mut tried) = (Vec::new(), 0, 0);
    for number in number..number.saturating_add(MOST_TURNS) {
        let Some((start, days)) = turn(number) else {
            break;
        };
        if count.is_some_and(|count| told >= count) || start >= until {
            return (found, true);
        }
        if start >= to || found.len() > MOST_TIMES || tried > MOST_TRIED {
            break;
        }
        tried += days;
        let mut turn: Vec<NaiveDateTime> = match unit {
            Unit::Less(seconds) => {
                let is_on = parts.is_on(start.date(), unit) && parts.is_at(start, seconds);
                let clocks = clocks.iter().filter(|_| is_on);
                let into = clocks.map(|into| *into - NaiveTime::MIN);
                into.filter_map(|into| start.checked_add_signed(into))
                    .collect()
            }
            _ => start
                .date()
                .iter_days()
                .take(days)
                .filter(|day| parts.is_on(*day, unit))
                .flat_map(|day| clocks.iter().map(move |hour| day.and_time(*hour)))
                .collect(),
        };
        tried += turn.len();
        if !parts.places.is_empty() {
            let last = turn.len() as i32;
            let mut at = 0;
            turn.retain(|_| {
                at += 1;
                parts.places.contains(&at) || parts.places.contains(&(at - last - 1))
            });
        }
        for start in turn {
            if start < first || start >= to || count.is_some_and(|count| told >= count) {
                continue;
            }
            told += 1;
            if start >= from {
                found.push(start);
            }
        }
    }
    (found, false)
}

/// Where the turn that comes `number` days, weeks... after the first starts, and how many
/// days it has.
fn turn_of(
    unit: Unit,
    first: NaiveDateTime,
    number: i64,
    week_start: Weekday,
) -> Option<(NaiveDateTime, usize)> {
    let day = first.date();
    let days = |days: i64| Duration::try_days(days);
    let (start, count) = match unit {
        Unit::Day => (day.checked_add_signed(days(number)?)?, 1),
        Unit::Week => {
            let into = i64::from(day.weekday().days_since(week_start));
            let start = day.checked_add_signed(days(number.checked_mul(7)? - into)?)?;
            (start, 7)
        }
        Unit::Month => {
            let months = i64::from(day.year()) * 12 + i64::from(day.month0()) + number;
            let year = i32::try_from(months.div_euclid(12)).ok()?;
            let start = NaiveDate::from_ymd_opt(year, months.rem_euclid(12) as u32 + 1, 1)?;
            (start, start.num_days_in_month().into())
        }
        Unit::Year => {
            let year = i32::try_from(i64::from(day.year()) + number).ok()?;
            let start = NaiveDate::from_ymd_opt(year, 1, 1)?;
            (start, if start.leap_year() { 366 } else { 365 })
        }
        Unit::Less(seconds) => {
            // From the start of its hour, or of its minute.
            let into = i64::from(first.time().num_seconds_from_midnight()) % seconds;
            let gone = Duration::try_seconds(number.checked_mul(seconds)? - into)?;
            return Some((first.checked_add_signed(gone)?, 1));
        }
    };
    Some((start.and_time(NaiveTime::MIN), count))
}

/// The last moment a rule goes on until, on the clock of its series: all of a day it names.
fn until_of(text: &str, zone: Tz) -> Option<NaiveDateTime> {
    if text.len() == 8 {
        let day = NaiveDate::parse_from_str(text, "%Y%m%d").ok()?;
        return day.and_hms_opt(23, 59, 59);
    }
    let clock = text.strip_suffix('Z').unwrap_or(text);
    let clock = NaiveDateTime::parse_from_str(clock, "%Y%m%dT%H%M%S").ok()?;
    match text.ends_with('Z') {
        true => Some(clock.and_utc().with_timezone(&zone).naive_local()),
        false => Some(clock),
    }
}

/// `zone` described as a file has to (`VTIMEZONE`), with its clock changes from `year` on.
pub(super) fn described(zone: Tz, year: i32) -> Component {
    /// How long a rule has to hold to be written as one.
    const YEARS: i32 = 6;
    let mut said = Component::new("VTIMEZONE");
    said.lines.push(Line::new("TZID", zone.name()));
    let by_year: Vec<Vec<(DateTime<Utc>, i32, i32)>> = (year..year + YEARS)
        .map(|year| changes(zone, year))
        .collect();
    let part = |(at, from, to): (DateTime<Utc>, i32, i32), rule: Option<String>| {
        // Told apart by which way the clock goes: what no reader minds.
        let mut part = Component::new(if to > from { "DAYLIGHT" } else { "STANDARD" });
        // The clock as it was before it changed.
        let clock = at.naive_utc() + Duration::seconds(from.into());
        let start = clock.format("%Y%m%dT%H%M%S").to_string();
        part.lines.push(Line::new("DTSTART", start));
        part.lines.push(Line::new("TZOFFSETFROM", offset(from)));
        part.lines.push(Line::new("TZOFFSETTO", offset(to)));
        part.lines.extend(rule.map(|rule| Line::new("RRULE", rule)));
        part
    };
    let clock = |(at, from, _): &(DateTime<Utc>, i32, i32)| {
        at.naive_utc() + Duration::seconds((*from).into())
    };
    let is_regular = by_year
        .iter()
        .all(|changes| changes.len() == by_year[0].len());
    let rules: Option<Vec<String>> = (0..by_year[0].len())
        .map(|i| {
            if !is_regular {
                return None;
            }
            let days: Vec<NaiveDateTime> = by_year.iter().map(|all| clock(&all[i])).collect();
            let is_like = |all: &Vec<(DateTime<Utc>, i32, i32)>| {
                (all[i].1, all[i].2) == (by_year[0][i].1, by_year[0][i].2)
            };
            by_year.iter().all(is_like).then(|| yearly(&days))?
        })
        .collect();
    match rules {
        Some(rules) if !rules.is_empty() => {
            let parts = by_year[0].iter().zip(rules);
            said.inside
                .extend(parts.map(|(change, rule)| part(*change, Some(rule))));
        }
        _ => {
            // The clock it starts with, then each change by itself.
            let start = Utc.with_ymd_and_hms(year, 1, 1, 0, 0, 0).single();
            let before = start.map_or(0, |start| offset_of(start, zone));
            if let Some(start) = start {
                let mut first = part((start, before, before), None);
                first.name = "STANDARD".into();
                said.inside.push(first);
            }
            let all = by_year.into_iter().flatten();
            said.inside.extend(all.map(|change| part(change, None)));
        }
    }
    said
}

fn offset(seconds: i32) -> String {
    let sign = if seconds < 0 { '-' } else { '+' };
    let minutes = seconds.abs() / 60;
    format!("{sign}{:02}{:02}", minutes / 60, minutes % 60)
}

/// When the clocks of `zone` change in `year`, from which offset, and to which.
fn changes(zone: Tz, year: i32) -> Vec<(DateTime<Utc>, i32, i32)> {
    let Some(start) = Utc.with_ymd_and_hms(year, 1, 1, 0, 0, 0).single() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for day in 0..366 {
        let (mut from, mut to) = (start + Duration::days(day), start + Duration::days(day + 1));
        let (was, is) = (offset_of(from, zone), offset_of(to, zone));
        if was == is || from.year() != year {
            continue;
        }
        while to - from > Duration::minutes(1) {
            let middle = from + (to - from) / 2;
            match offset_of(middle, zone) == was {
                true => from = middle,
                false => to = middle,
            }
        }
        // It changes on a whole minute.
        let at = DateTime::from_timestamp(to.timestamp().div_euclid(60) * 60, 0);
        found.push((at.unwrap_or(to), was, is));
    }
    found
}

/// The rule that has all of these, one a year.
fn yearly(clocks: &[NaiveDateTime]) -> Option<String> {
    let first = clocks.first()?;
    let nth = |clock: &NaiveDateTime| clock.day0() / 7 + 1;
    let is_last =
        |clock: &NaiveDateTime| clock.day() + 7 > u32::from(clock.date().num_days_in_month());
    let is_like = |clock: &NaiveDateTime| {
        (clock.month(), clock.weekday(), clock.time())
            == (first.month(), first.weekday(), first.time())
    };
    if !clocks.iter().all(is_like) {
        return None;
    }
    let which = if clocks.iter().all(is_last) {
        "-1".to_string()
    } else if clocks.iter().all(|clock| nth(clock) == nth(first)) {
        nth(first).to_string()
    } else {
        return None;
    };
    let (day, _) = DAYS.iter().find(|(_, day)| *day == first.weekday())?;
    let month = first.month();
    Some(format!("FREQ=YEARLY;BYMONTH={month};BYDAY={which}{day}"))
}

#[cfg(test)]
#[path = "times_tests.rs"]
mod tests;
