//! How an event that exists repeats: read as its provider has it, and changed. A rule that
//! cannot be said here exactly is one that is kept (`Series::repeat` is `None`): it is never
//! shown nor written as something close to it.
//!
//! Which request that comes to is worked out here for every provider (`plan`), so the days
//! the user reads before saving (`planned`) are those that are asked for.

use std::collections::BTreeSet;

use anyhow::Result;
use chrono::{DateTime, Datelike as _, Duration, Local, NaiveDate, TimeZone as _, Weekday};
use chrono_tz::Tz;

use super::repeat::{Ends, LAST_DATE, LAST_WEEK, MOST_EVERY, MOST_TIMES, On, week_of, weekday};
use super::series::{self, DAYS, Refused, Rule, Shift, clock, read_until};
use super::{
    Changed, Changes, Draft, Event, NotAllowed, Repeat, Service, Times, When, knows_who_hears,
};

/// How an event repeats at its provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Repeats {
    /// It is there once.
    Once,
    Series(Series),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Series {
    /// `None` when it is not one that can be said here exactly.
    pub repeat: Option<Repeat>,
    /// Its first time.
    pub first: When,
    /// As its provider writes it: another text is another rule.
    written: String,
}

impl Series {
    /// `repeat` is left aside unless it has a time on `first`, and its provider can keep it.
    pub fn new(repeat: Option<Repeat>, first: When, written: String, service: Service) -> Self {
        let day = first.moment().date_naive();
        let is_exact =
            |repeat: &Repeat| repeat.fits(service) && repeat.days(day, service).next() == Some(day);
        Series {
            repeat: repeat.filter(is_exact),
            first,
            written,
        }
    }

    /// How many times there are before the one on `day`.
    fn before(&self, day: NaiveDate, service: Service) -> Option<u32> {
        let first = self.first.moment().date_naive();
        let mut days = self.repeat.as_ref()?.days(first, service);
        let at = days.position(|one| one >= day)?;
        let mut days = self.repeat.as_ref()?.days(first, service);
        (days.nth(at) == Some(day)).then_some(at as u32)
    }
}

/// Whether what is written changes more of `event` than how it repeats.
fn has_more(event: &Event, draft: &Draft) -> bool {
    !Changes::between(event, draft, event).is_ok_and(|changes| changes.is_none())
}

/// When it stops is all that changes: the series stays the same one.
pub(super) fn is_only_its_end(event: &Event, draft: &Draft) -> bool {
    let (Some(Repeats::Series(was)), Some(repeat)) = (&draft.was, &draft.repeat) else {
        return false;
    };
    let is_same = |was: &Repeat| {
        let was = Repeat {
            ends: repeat.ends,
            ..was.clone()
        };
        was.is_like(repeat)
    };
    was.repeat.as_ref().is_some_and(is_same) && !has_more(event, draft)
}

/// Whether `draft` ends the series before `event` and puts something else in its place, when
/// it is for that time and the following: the guests hear of both.
pub fn is_split(event: &Event, draft: &Draft) -> bool {
    match (&draft.was, &draft.repeat) {
        (Some(Repeats::Series(was)), _) if event.original == Some(was.first) => false,
        (_, None) => has_more(event, draft),
        (_, Some(_)) => !is_only_its_end(event, draft),
    }
}

/// The rule that `draft` gives these `times` of `event`, and the day it counts from. `None`
/// when there is none, or when it cannot be known. "After 10 times" is ten in all for the
/// whole series, and ten more from this time on; left as it was, it is those that are left.
pub fn planned(
    event: &Event,
    draft: &Draft,
    times: Times,
    service: Service,
) -> Option<(Repeat, NaiveDate)> {
    let day = |when: When| when.moment().date_naive();
    let repeat = draft.repeat.clone()?;
    let Some(Repeats::Series(was)) = &draft.was else {
        return Some((repeat, day(draft.start)));
    };
    let at = event.original.unwrap_or(event.start);
    let is_moved = (event.start, event.end) != (draft.start, draft.end);
    let here = day(if is_moved { draft.start } else { at });
    if at == was.first {
        return Some((repeat, here));
    }
    if times == Times::All {
        return Some((repeat, day(was.first)));
    }
    let ending = |ends| Repeat {
        ends,
        ..repeat.clone()
    };
    if is_only_its_end(event, draft) {
        let ends = match repeat.ends {
            Ends::After(times) => Ends::After(was.before(day(at), service)? + times),
            ends => ends,
        };
        return Some((ending(ends), day(was.first)));
    }
    let ends = match repeat.ends {
        Ends::After(times) if was.repeat.as_ref().is_some_and(|r| r.ends == repeat.ends) => {
            let left = times.checked_sub(was.before(day(at), service)?);
            Ends::After(left.filter(|left| *left > 0)?)
        }
        ends => ends,
    };
    Some((ending(ends), here))
}

/// What is asked of a provider for it.
#[derive(Debug, PartialEq)]
pub(super) enum Anew {
    /// It is so already: the answer that says it got lost.
    Done,
    /// The series ends before this: the time chosen is its last.
    EndsBefore(When),
    /// The whole of it repeats so, or is one event.
    Whole(Option<Repeat>),
    /// The series ends before this time, and a new one, or one event, is made in its place.
    New(Option<Repeat>),
}

#[derive(Debug)]
pub(super) struct Plan {
    pub anew: Anew,
    /// When the whole of it, or the new one, first is.
    pub times: (When, When),
    pub is_moved: bool,
}

/// How `draft` changes `event`, one time of the series `whole`, for these `times`: `known` is
/// that time as it is by now, and `now` how the series repeats. `Changed` when it was changed
/// elsewhere, or someone is invited since: ending a series writes to them all.
pub(super) fn plan(
    (event, draft, times): (&Event, &Draft, Times),
    (known, whole): (&Event, &Event),
    now: &Repeats,
    zone: Tz,
    service: Service,
) -> Result<Plan> {
    knows_who_hears(event, &draft.guests, &known.guests)?;
    let has_more = !Changes::between(event, draft, known)?.is_none();
    let (Some(was), Repeats::Series(series)) = (&draft.was, now) else {
        return Err(Changed.into());
    };
    let at = event.original.ok_or(Refused::Rule)?;
    let done = Plan {
        anew: Anew::Done,
        times: (draft.start, draft.end),
        is_moved: false,
    };
    if was != now {
        let is_done = match (&series.repeat, &draft.repeat) {
            (Some(now), Some(asked)) => now.is_like(asked),
            _ => false,
        };
        return match is_done && times == Times::All && !has_more {
            true => Ok(done),
            false => Err(Changed.into()),
        };
    }
    let shift = series::shift(event, draft, known, zone)?;
    let old = (whole.start, whole.end);
    let hours = match shift {
        Some(shift) => shift,
        None => Shift::between(old, old, zone)?,
    };
    let is_all = times == Times::All || at == whole.start;
    let (anew, day) = match &draft.repeat {
        None => {
            let day = if shift.is_some() { draft.start } else { at };
            let anew = match (at == whole.start, has_more) {
                (true, _) => Anew::Whole(None),
                (false, true) => Anew::New(None),
                (false, false) => Anew::EndsBefore(just_after(at)),
            };
            (anew, clock(day, zone).date())
        }
        Some(repeat) => {
            if !repeat.fits(service) {
                return Err(NotAllowed.into());
            }
            let is_moved = shift.is_some() && !is_same_day_here(draft.start, zone);
            if is_moved || !is_same_day_here(whole.start, zone) {
                return Err(Refused::Rule.into());
            }
            let (repeat, from) = planned(event, draft, times, service).ok_or(Refused::Rule)?;
            let day = repeat.days(from, service).next().ok_or(NotAllowed)?;
            let is_whole = is_all || is_only_its_end(event, draft);
            let anew = match is_whole {
                true => Anew::Whole(Some(repeat)),
                false => Anew::New(Some(repeat)),
            };
            (anew, day)
        }
    };
    Ok(Plan {
        anew,
        times: hours.on_day(whole.start, day)?,
        is_moved: shift.is_some(),
    })
}

/// Right after a time of a series starts: ended before it, that one is the last.
fn just_after(at: When) -> When {
    match at {
        When::At(at) => When::At(at + Duration::seconds(1)),
        When::Day(day) => When::Day(day + Duration::days(1)),
    }
}

/// What starts at this hour in `zone` is on the same day here, all year long: its days are
/// said here as the provider counts them there.
pub(super) fn is_same_day_here(start: When, zone: Tz) -> bool {
    let When::At(at) = start else {
        return true;
    };
    let clock = at.with_timezone(&zone).naive_local();
    (0..=366).all(|days| {
        let there = clock + Duration::days(days);
        let at = zone.from_local_datetime(&there).earliest();
        at.is_none_or(|at| at.with_timezone(&Local).date_naive() == there.date())
    })
}

/// How a series that starts at `first` in `zone` repeats, from its iCalendar rule.
pub(super) fn read_rule(rule: &Rule, first: When, zone: Tz) -> Option<Repeat> {
    const KNOWN: [&str; 9] = [
        "FREQ",
        "INTERVAL",
        "COUNT",
        "UNTIL",
        "WKST",
        "BYDAY",
        "BYMONTHDAY",
        "BYMONTH",
        "BYSETPOS",
    ];
    if !rule.names().all(|name| KNOWN.contains(&name)) || !is_same_day_here(first, zone) {
        return None;
    }
    let day = clock(first, zone).date();
    let every = match rule.get("INTERVAL") {
        Some(every) => every.parse().ok()?,
        None => 1,
    };
    let named = |name: &str| {
        let day = DAYS.iter().find(|(known, _)| *known == name);
        day.map(|(_, day)| day.num_days_from_monday() as u8)
    };
    // "2TU": which of them, and which day.
    let one = |text: &str| -> Option<(Option<u8>, u8)> {
        let (nth, name) = text.split_at_checked(text.len().checked_sub(2)?)?;
        let nth = match nth {
            "" => None,
            nth => Some(week_from(nth)?),
        };
        Some((nth, named(name)?))
    };
    let days: Option<Vec<(Option<u8>, u8)>> = match rule.get("BYDAY") {
        Some(days) => Some(days.split(',').map(one).collect::<Option<_>>()?),
        None => None,
    };
    let places: Option<BTreeSet<u8>> = match rule.get("BYSETPOS") {
        Some(places) => Some(places.split(',').map(week_from).collect::<Option<_>>()?),
        None => None,
    };
    let dates: Option<BTreeSet<u8>> = match rule.get("BYMONTHDAY") {
        Some(dates) => Some(dates.split(',').map(date_from).collect::<Option<_>>()?),
        None => None,
    };
    let month = match rule.get("BYMONTH") {
        Some(month) => Some(month.parse::<u32>().ok()?),
        None => None,
    };
    // The days of the week without a place in the month.
    let plain = |days: &[(Option<u8>, u8)]| -> Option<BTreeSet<u8>> {
        days.iter()
            .map(|(nth, day)| nth.is_none().then_some(*day))
            .collect()
    };
    // The first and third Tuesday: each week with each day, or the place of a single day.
    let in_month = |days: &[(Option<u8>, u8)]| -> Option<(BTreeSet<u8>, BTreeSet<u8>)> {
        if let Some(places) = &places {
            let days = plain(days).filter(|days| days.len() == 1)?;
            return Some((places.clone(), days));
        }
        let weeks: BTreeSet<u8> = days.iter().map(|(nth, _)| *nth).collect::<Option<_>>()?;
        let all: BTreeSet<_> = days.iter().collect();
        let days: BTreeSet<u8> = days.iter().map(|(_, day)| *day).collect();
        (all.len() == weeks.len() * days.len()).then_some((weeks, days))
    };
    let on = match (rule.get("FREQ")?, days, dates, month) {
        ("DAILY", None, None, None) if places.is_none() => On::Days,
        // Every day that is one of these, as Zoho says every weekday.
        ("DAILY", Some(days), None, None) if places.is_none() && every == 1 => {
            On::Weeks(plain(&days)?)
        }
        ("WEEKLY", None, None, None) if places.is_none() => On::Weeks([weekday(day)].into()),
        ("WEEKLY", Some(days), None, None) if places.is_none() => On::Weeks(plain(&days)?),
        ("MONTHLY", None, dates, None) if places.is_none() => {
            On::MonthDates(dates.unwrap_or_else(|| [day.day() as u8].into()))
        }
        ("MONTHLY", Some(days), None, None) => {
            let (weeks, days) = in_month(&days)?;
            On::MonthDays { weeks, days }
        }
        ("YEARLY", None, None, None) if places.is_none() => On::YearDate,
        ("YEARLY", None, Some(dates), Some(month)) if places.is_none() => {
            let is_its = month == day.month() && dates == [day.day() as u8].into();
            is_its.then_some(On::YearDate)?
        }
        ("YEARLY", Some(days), None, Some(month)) => {
            let its = ([week_of(day)].into(), [weekday(day)].into());
            (month == day.month() && in_month(&days)? == its).then_some(On::YearDay)?
        }
        _ => return None,
    };
    let ends = match (rule.get("COUNT"), rule.get("UNTIL")) {
        (None, None) => Ends::Never,
        (Some(times), None) => Ends::After(times.parse().ok()?),
        (None, Some(until)) => Ends::On(last_day(read_until(until)?, first, zone)?),
        _ => return None,
    };
    let week_start = match rule.get("WKST") {
        Some(name) => DAYS.iter().find(|(known, _)| *known == name)?.1,
        None => Weekday::Mon,
    };
    read(every, on, ends, week_start)
}

/// A repeat as it was read, within what can be chosen here.
pub(super) fn read(every: u32, on: On, ends: Ends, week_start: Weekday) -> Option<Repeat> {
    let is_known = (1..=MOST_EVERY).contains(&every)
        && !matches!(ends, Ends::After(times) if !(1..=MOST_TIMES).contains(&times));
    is_known.then(|| Repeat {
        ends,
        week_start,
        ..Repeat::new(every, on)
    })
}

/// The last day a time can be on when the rule goes on until this moment.
fn last_day(until: When, first: When, zone: Tz) -> Option<NaiveDate> {
    match (until, first) {
        (When::Day(until), When::Day(_)) => Some(until),
        (When::At(until), When::At(_)) => {
            let day = until.with_timezone(&zone).date_naive();
            let at: DateTime<Tz> = zone
                .from_local_datetime(&day.and_time(clock(first, zone).time()))
                .earliest()?;
            match at.to_utc() <= until {
                true => Some(day),
                false => day.pred_opt(),
            }
        }
        // An end said as a day, for one with hours, can be read two ways.
        _ => None,
    }
}

/// "1" to "4", or "-1" for the last.
fn week_from(text: &str) -> Option<u8> {
    match text.parse::<i8>().ok()? {
        -1 => Some(LAST_WEEK),
        nth @ 1..=4 => Some(nth as u8),
        _ => None,
    }
}

fn date_from(text: &str) -> Option<u8> {
    match text.parse::<i8>().ok()? {
        -1 => Some(LAST_DATE),
        date @ 1..=31 => Some(date as u8),
        _ => None,
    }
}

#[cfg(test)]
#[path = "anew_tests.rs"]
mod tests;
