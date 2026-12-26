//! Changing a repeating event as a whole, or from one of its times on: which of that each
//! provider can do, and how its rule is rewritten when its times move.
//!
//! Its rule is worked out exactly or not at all (`Refused`): everything moves by the same days
//! and hours on the clock of the event's own time zone, so what comes of it is each time it
//! had, moved. A rule for which that is another set of days ("the second Tuesday") is refused.
//!
//! "This one and the following" ends the series just before that time and makes a new one from
//! it. The new one is made first: refused, nothing has changed, and when what comes after
//! fails, an event is there twice rather than nowhere, which is said (`HalfDone`).

use anyhow::Result;
use chrono::{
    Datelike as _, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone as _, Weekday,
};
use chrono_tz::Tz;
use serde_json::Value;

use super::repeat::Ends;
use super::{Changed, Changes, Draft, Event, Gone, NotAllowed, Service, Times, Unsure, When};
use super::{anew, colors, same_address, zones};
use crate::mail::{Offline, RateLimited, SignedOut};

/// Why a series is not changed as a whole: another way has to be taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// How it would repeat then cannot be worked out with certainty.
    Rule,
    /// This time of it was moved by itself: its hours say nothing of the others'.
    Moved,
    /// This time of it has other guests than the series.
    Guests,
    /// A new series would not have all this one has: files, or its video call.
    Extras,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refused::Rule => "How this event would repeat then is not certain.",
            Refused::Moved => "This time of the event was moved by itself.",
            Refused::Guests => "This time of the event has other guests than the others.",
            Refused::Extras => "A new series would not have all that this one has.",
        })
    }
}

impl std::error::Error for Refused {}

/// Times changed or cancelled one by one would be again as the series has them, more of them
/// than the user agreed to (`Draft::agreed`). `None` where the provider does not say how many.
/// Nothing was changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loses(pub Option<usize>);

impl std::fmt::Display for Loses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Times of this event that were changed by themselves would be lost.")
    }
}

impl std::error::Error for Loses {}

/// What is left of "this one and the following" when only half of it could be done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HalfDone {
    /// The new series is made, or may be, and the old one may still go on beside it.
    Both,
    /// The old one could not be ended, so the new one was deleted: all is as before, but its
    /// guests were told of both.
    TakenBack,
}

impl std::fmt::Display for HalfDone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            HalfDone::Both => "This event may be in the calendar twice from that day on.",
            HalfDone::TakenBack => "The series is as it was, but its guests were written to.",
        })
    }
}

impl std::error::Error for HalfDone {}

/// Which times of `event` can be meant at `service`, to change it as `draft` says, or to
/// delete it. One alone is no question to ask.
pub fn choices(service: Service, event: &Event, draft: Option<&Draft>) -> &'static [Times] {
    const EVERY: &[Times] = &[Times::This, Times::Following, Times::All];
    const NOT_FOLLOWING: &[Times] = &[Times::This, Times::All];
    const ONE: &[Times] = &[Times::This];
    const NOT_THIS: &[Times] = &[Times::Following, Times::All];
    const ALL: &[Times] = &[Times::All];
    if event.series.is_none() {
        return ONE;
    }
    let Some(draft) = draft else {
        // Of someone else's, only the user's copy goes: there is no series of theirs to end.
        return match event.mine && event.original.is_some() {
            true => EVERY,
            false => NOT_FOLLOWING,
        };
    };
    if !event.mine {
        return ONE;
    }
    if draft.was.is_some() {
        return choices_anew(service, event, draft);
    }
    let is_teams = is_on_teams(event);
    let is_other_day = event.start.moment().date_naive() != draft.start.moment().date_naive();
    let is_unchanged = |rest: Draft| {
        rest == Draft {
            key: draft.key.clone(),
            repeat: draft.repeat.clone(),
            video: draft.video,
            agreed: draft.agreed,
            ..Draft::of(event)
        }
    };
    let is_all_theirs = is_own(event, draft);
    let is_all_but_color = is_unchanged(Draft {
        color: event.color,
        ..draft.clone()
    });
    // It would write to everyone of what only the user sees, or cut the series in two for a
    // colour its provider does not even keep.
    let is_own_change = is_all_theirs
        && (!event.guests.is_empty() || !colors::kept_by(service) && is_all_but_color);
    let can_follow = event.original.is_some()
        && !is_own_change
        && match service {
            Service::Google | Service::CalDav => true,
            Service::Microsoft => !is_teams,
            // It does the split itself, and does not say what becomes of the rule's day.
            Service::Zoho => !is_other_day,
        };
    // Google makes every time of a series private with one of them, and none public again.
    let is_whole = service == Service::Google && draft.marked_private != event.marked_private;
    match (can_follow, is_whole) {
        (true, false) => EVERY,
        (false, false) => NOT_FOLLOWING,
        (true, true) => NOT_THIS,
        (false, true) => ALL,
    }
}

/// Whether all that `draft` changes in `event` is the user's own: its reminder, its colour,
/// whether they stay available and whether it is private.
pub fn is_own(event: &Event, draft: &Draft) -> bool {
    // A field gives its text without the spaces around it.
    let rest = |draft: &Draft| Draft {
        key: String::new(),
        title: draft.title.trim().into(),
        place: draft.place.trim().into(),
        notes: draft.notes.trim().into(),
        repeat: None,
        reminder: None,
        color: None,
        free: event.free,
        marked_private: event.marked_private,
        video: false,
        agreed: 0,
        ..draft.clone()
    };
    rest(draft) == rest(&Draft::of(event))
}

/// Whether guests are written to when `event` is changed as `draft` says, for these `times` of
/// it. What is the user's own (`is_own`) nobody hears of, but at Zoho: it writes to the guests
/// of a series the first time one of its times is changed by itself, whatever that changes.
pub fn is_heard(service: Service, event: &Event, draft: &Draft, times: Times) -> bool {
    if event.guests.is_empty() && draft.guests.is_empty() {
        return false;
    }
    let is_told_anyway = service == Service::Zoho
        && times == Times::This
        && event.mine
        && event.series.is_some()
        && !event.changed_alone;
    // Its colour is not sent to Zoho.
    let is_sent = (draft.reminder, draft.free, draft.marked_private)
        != (event.reminder, event.free, event.marked_private);
    !is_own(event, draft) || (is_told_anyway && is_sent)
}

/// The same when how it repeats changes: never one time of it alone, which has no rule. One
/// that repeats no more is the last of its series, whose times before it stay.
fn choices_anew(service: Service, event: &Event, draft: &Draft) -> &'static [Times] {
    const BOTH: &[Times] = &[Times::Following, Times::All];
    const FOLLOWING: &[Times] = &[Times::Following];
    const ALL: &[Times] = &[Times::All];
    let Some(repeat) = &draft.repeat else {
        return FOLLOWING;
    };
    // Zoho parts a series on one of its days: it does not say what a first day after it does.
    let is_on_its_day = || {
        let day = event.original.unwrap_or(event.start).moment().date_naive();
        anew::planned(event, draft, Times::Following, service)
            .is_some_and(|(repeat, from)| repeat.days(from, service).next() == Some(day))
    };
    match anew::is_only_its_end(event, draft) {
        // Ten times in all, or ten more: any other end is the same one for both.
        true if matches!(repeat.ends, Ends::After(_)) => BOTH,
        true => ALL,
        false if event.original.is_none() => ALL,
        false if service == Service::Microsoft && is_on_teams(event) => ALL,
        false if service == Service::Zoho && !is_on_its_day() => ALL,
        false => BOTH,
    }
}

fn is_on_teams(event: &Event) -> bool {
    event.join.as_ref().is_some_and(|link| {
        let host = url::Url::parse(link).ok();
        let host = host.as_ref().and_then(|url| url.host_str()).unwrap_or("");
        ["teams.microsoft.com", "teams.live.com"].contains(&host)
    })
}

/// How many of the times changed `alone` go back to what the series has when `draft` is given
/// to `times` of `event`: `None` when nobody knows. `Some(0)` when nothing is lost.
pub fn lost(alone: Option<&[When]>, event: &Event, draft: &Draft, times: Times) -> Option<usize> {
    let is_moved = (event.start, event.end) != (draft.start, draft.end) || draft.was.is_some();
    match times {
        Times::This => Some(0),
        // Each keeps what is its own while the series stays at its hours.
        Times::All if !is_moved => Some(0),
        Times::All => alone.map(<[When]>::len),
        Times::Following => {
            let from = event.original.unwrap_or(event.start);
            alone.map(|alone| alone.iter().filter(|at| is_from(**at, from)).count())
        }
    }
}

/// Whether `at` is on the day of `from` or later. Some providers only say the day.
fn is_from(at: When, from: When) -> bool {
    match (at, from) {
        (When::At(at), When::At(from)) => at >= from,
        // The day where the event is, which can be the one before or after in UTC: one more
        // time said to be lost is better than one less.
        (When::Day(day), When::At(from)) => day >= (from - Duration::hours(12)).date_naive(),
        (at, from) => at >= from,
    }
}

pub(super) fn agrees(lost: Option<usize>, draft: &Draft) -> Result<()> {
    match lost {
        Some(lost) if lost <= draft.agreed => Ok(()),
        None if draft.agreed == usize::MAX => Ok(()),
        lost => Err(Loses(lost).into()),
    }
}

/// The time zone a provider names, by its own name or by Windows'.
pub(super) fn zone(name: &str) -> Result<Tz> {
    name.parse()
        .ok()
        .or_else(|| zones::known(name)?.parse().ok())
        .ok_or_else(|| Refused::Rule.into())
}

/// What a clock there shows: midnight for a whole day.
pub(super) fn clock(when: When, zone: Tz) -> NaiveDateTime {
    match when {
        When::At(at) => at.with_timezone(&zone).naive_local(),
        When::Day(day) => day.and_time(NaiveTime::MIN),
    }
}

/// How far every time of a series moves: on the clock, so an hour stays one all year.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Shift {
    zone: Tz,
    by: Duration,
    /// How many days of that change the date.
    pub days: i64,
    length: Duration,
}

impl Shift {
    /// From what one time of it has to what it gets. A whole day does not become hours, nor
    /// the other way: the end of its rule would be said in other words.
    pub fn between(before: (When, When), after: (When, When), zone: Tz) -> Result<Self> {
        if before.0.is_day() != after.0.is_day() || after.0.is_day() != after.1.is_day() {
            return Err(Refused::Rule.into());
        }
        let (was, is) = (clock(before.0, zone), clock(after.0, zone));
        Ok(Shift {
            zone,
            by: is - was,
            days: (is.date() - was.date()).num_days(),
            length: match after {
                (When::At(from), When::At(to)) => to - from,
                (from, to) => clock(to, zone) - clock(from, zone),
            },
        })
    }

    fn start(&self, start: When) -> Result<When> {
        let to = clock(start, self.zone) + self.by;
        Ok(match start {
            When::Day(_) => When::Day(to.date()),
            When::At(_) => {
                // In the hour the clocks skip, no two providers have it at the same one.
                let there = self.zone.from_local_datetime(&to).earliest();
                When::At(there.ok_or(Refused::Rule)?.to_utc())
            }
        })
    }

    /// A start and end on `day`, at the hour the time at `start` gets.
    pub fn on_day(&self, start: When, day: NaiveDate) -> Result<(When, When)> {
        let hour = (clock(start, self.zone) + self.by).time();
        let by = day.and_time(hour) - clock(start, self.zone);
        Shift { by, ..*self }.times(start)
    }

    /// A start and end of it, moved.
    pub fn times(&self, start: When) -> Result<(When, When)> {
        let start = self.start(start)?;
        let end = match start {
            When::At(at) => When::At(at + self.length),
            When::Day(day) => When::Day(day + self.length),
        };
        Ok((start, end))
    }
}

/// The days a rule is on, for the rules that are worked out here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum On {
    Days,
    Weeks(Vec<Weekday>),
    /// This day of the month.
    Months(u32),
    /// This month and day of it.
    Years(u32, u32),
    /// Any other: it stays as it is, or is refused.
    Other,
}

/// The last day every month has: after it, some skip the event or have it earlier.
const EVERY_MONTH_HAS: u32 = 28;

impl On {
    /// The same `days` later, for a rule that has a time on `from`.
    pub fn later(&self, from: NaiveDate, days: i64) -> Result<On> {
        if days == 0 {
            return Ok(self.clone());
        }
        let to = from + Duration::days(days);
        let is_same_month = (from.year(), from.month()) == (to.year(), to.month());
        let is_leap = |day: NaiveDate| (day.month(), day.day()) == (2, 29);
        Ok(match self {
            On::Days => On::Days,
            On::Weeks(on) if days % 7 == 0 => On::Weeks(on.clone()),
            On::Weeks(on) if *on == [from.weekday()] => On::Weeks(vec![to.weekday()]),
            On::Months(on)
                if *on == from.day()
                    && is_same_month
                    && from.day().max(to.day()) <= EVERY_MONTH_HAS =>
            {
                On::Months(to.day())
            }
            On::Years(month, day)
                if (*month, *day) == (from.month(), from.day())
                    && is_same_month
                    && !is_leap(from)
                    && !is_leap(to) =>
            {
                On::Years(to.month(), to.day())
            }
            _ => return Err(Refused::Rule.into()),
        })
    }

    /// How many times there are before the one on `cut`, for a series whose first is on
    /// `first`, `every` so many days, weeks, months or years.
    pub fn before(
        &self,
        first: NaiveDate,
        cut: NaiveDate,
        every: u32,
        week_start: Weekday,
    ) -> Result<u32> {
        /// Far past the longest series that ends after so many times.
        const LONGEST: i64 = 366 * 200;
        let every = i64::from(every.max(1));
        let is_known = match self {
            On::Days | On::Weeks(_) => true,
            On::Months(day) => *day <= EVERY_MONTH_HAS,
            On::Years(month, day) => (*month, *day) != (2, 29),
            On::Other => false,
        };
        let into_week = i64::from(first.weekday().days_since(week_start));
        let is_on = |day: NaiveDate| {
            let months = i64::from(day.year() - first.year()) * 12 + i64::from(day.month())
                - i64::from(first.month());
            let gone = (day - first).num_days();
            match self {
                On::Days => gone % every == 0,
                On::Weeks(on) => on.contains(&day.weekday()) && (gone + into_week) / 7 % every == 0,
                On::Months(on) => day.day() == *on && months % every == 0,
                On::Years(month, on) => {
                    (day.month(), day.day()) == (*month, *on)
                        && i64::from(day.year() - first.year()) % every == 0
                }
                On::Other => false,
            }
        };
        let days = (cut - first).num_days();
        if !is_known || !(0..=LONGEST).contains(&days) || !is_on(first) || !is_on(cut) {
            return Err(Refused::Rule.into());
        }
        let before = first.iter_days().take(days as usize);
        Ok(before.filter(|day| is_on(*day)).count() as u32)
    }
}

/// An iCalendar RRULE, part by part: those that are not understood stay as they are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Rule(Vec<(String, String)>);

pub(super) const DAYS: [(&str, Weekday); 7] = [
    ("MO", Weekday::Mon),
    ("TU", Weekday::Tue),
    ("WE", Weekday::Wed),
    ("TH", Weekday::Thu),
    ("FR", Weekday::Fri),
    ("SA", Weekday::Sat),
    ("SU", Weekday::Sun),
];

impl Rule {
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        let text = text.strip_prefix("RRULE:").unwrap_or(text);
        let parts = text.split(';').filter(|part| !part.is_empty());
        let parts: Option<Vec<_>> = parts
            .map(|part| {
                let (name, value) = part.split_once('=')?;
                Some((name.trim().to_uppercase(), value.trim().to_uppercase()))
            })
            .collect();
        let rule = Rule(parts.ok_or(Refused::Rule)?);
        let names = || rule.0.iter().map(|(name, _)| name);
        let is_twice = names().any(|name| names().filter(|other| *other == name).count() > 1);
        match rule.get("FREQ").is_none() || is_twice {
            true => Err(Refused::Rule.into()),
            false => Ok(rule),
        }
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(name, _)| name.as_str())
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        let part = self.0.iter().find(|(known, _)| known == name);
        part.map(|(_, value)| value.as_str())
    }

    fn set(&mut self, name: &str, value: String) {
        match self.0.iter_mut().find(|(known, _)| known == name) {
            Some(part) => part.1 = value,
            None => self.0.push((name.into(), value)),
        }
    }

    fn unset(&mut self, name: &str) {
        self.0.retain(|(known, _)| known != name);
    }

    /// The days it is on, for a series whose first time is on `first`.
    fn on(&self, first: NaiveDate) -> On {
        const KNOWN: [&str; 8] = [
            "FREQ",
            "INTERVAL",
            "COUNT",
            "UNTIL",
            "WKST",
            "BYDAY",
            "BYMONTHDAY",
            "BYMONTH",
        ];
        let is_known = self
            .0
            .iter()
            .all(|(name, _)| KNOWN.contains(&name.as_str()));
        let days = self.get("BYDAY").map(|days| {
            let day = |day: &str| DAYS.iter().find(|(name, _)| *name == day).map(|(_, d)| *d);
            days.split(',').map(day).collect::<Option<Vec<_>>>()
        });
        let number = |name| self.get(name).map(|text| text.parse::<u32>().ok());
        let (date, month) = (number("BYMONTHDAY"), number("BYMONTH"));
        let is_first = |date: Option<u32>, of: u32| date.is_none_or(|date| date == of);
        match (self.get("FREQ"), days, date, month) {
            _ if !is_known => On::Other,
            (Some("DAILY"), None, None, None) => On::Days,
            (Some("WEEKLY"), None, None, None) => On::Weeks(vec![first.weekday()]),
            (Some("WEEKLY"), Some(Some(days)), None, None) => On::Weeks(days),
            (Some("MONTHLY"), None, date, None)
                if date != Some(None) && is_first(date.flatten(), first.day()) =>
            {
                On::Months(first.day())
            }
            (Some("YEARLY"), None, date, month)
                if date != Some(None)
                    && month != Some(None)
                    && date.is_some() == month.is_some()
                    && is_first(date.flatten(), first.day())
                    && is_first(month.flatten(), first.month()) =>
            {
                On::Years(first.month(), first.day())
            }
            _ => On::Other,
        }
    }

    /// It with its times moved, for a series whose first is at `first`. `at` is where the rule
    /// has the time that says by how much.
    pub fn moved(&self, first: When, at: When, shift: &Shift) -> Result<Rule> {
        // Hours of its own are not where the event's start is.
        if ["BYHOUR", "BYMINUTE", "BYSECOND"]
            .iter()
            .any(|name| self.get(name).is_some())
        {
            return Err(Refused::Rule.into());
        }
        let mut rule = self.clone();
        let on = self.on(clock(first, shift.zone).date());
        // What the rule leaves unsaid is that of its first time, which moves as well.
        match on.later(clock(at, shift.zone).date(), shift.days)? {
            On::Weeks(days) if self.get("BYDAY").is_some() && shift.days % 7 != 0 => {
                let named = |day: &Weekday| DAYS[day.num_days_from_monday() as usize].0;
                let days: Vec<&str> = days.iter().map(named).collect();
                rule.set("BYDAY", days.join(","));
            }
            On::Months(day) if self.get("BYMONTHDAY").is_some() => {
                rule.set("BYMONTHDAY", day.to_string());
            }
            On::Years(month, day) if self.get("BYMONTHDAY").is_some() => {
                rule.set("BYMONTH", month.to_string());
                rule.set("BYMONTHDAY", day.to_string());
            }
            _ => {}
        }
        if let Some(until) = self.get("UNTIL") {
            let until = read_until(until).filter(|until| until.is_day() == first.is_day());
            rule.set("UNTIL", said(shift.start(until.ok_or(Refused::Rule)?)?));
        }
        Ok(rule)
    }

    /// It up to the time before the one at `cut`, which is not the first.
    pub fn ended_before(&self, cut: When) -> Rule {
        let mut rule = self.clone();
        rule.unset("COUNT");
        rule.set(
            "UNTIL",
            said(match cut {
                When::At(at) => When::At(at - Duration::seconds(1)),
                When::Day(day) => When::Day(day - Duration::days(1)),
            }),
        );
        rule
    }

    /// Whether it ends before `cut` already.
    pub fn is_over_before(&self, cut: When) -> bool {
        let until = self.get("UNTIL").and_then(read_until);
        until.is_some_and(|until| until.is_day() == cut.is_day() && until < cut)
    }

    /// It from the time at `cut` on, for a series whose first is at `first`: with as many
    /// times as are left when it says how many.
    pub fn from(&self, first: When, cut: When, zone: Tz) -> Result<Rule> {
        let mut rule = self.clone();
        if let Some(count) = self.get("COUNT") {
            let count: u32 = count.parse().map_err(|_| Refused::Rule)?;
            let every = self.get("INTERVAL").unwrap_or("1");
            let every = every.parse().map_err(|_| Refused::Rule)?;
            let week_start = self.get("WKST").unwrap_or("MO");
            let week_start = DAYS.iter().find(|(name, _)| *name == week_start);
            let (_, week_start) = week_start.ok_or(Refused::Rule)?;
            let (first, cut) = (clock(first, zone).date(), clock(cut, zone).date());
            let before = self.on(first).before(first, cut, every, *week_start)?;
            let left = count.checked_sub(before).filter(|left| *left > 0);
            rule.set("COUNT", left.ok_or(Refused::Rule)?.to_string());
        }
        Ok(rule)
    }

    /// The same parts, in any order.
    pub fn is_like(&self, other: &Rule) -> bool {
        let sorted = |rule: &Rule| {
            let mut parts = rule.0.clone();
            parts.sort();
            parts
        };
        sorted(self) == sorted(other)
    }
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let parts: Vec<String> = self.0.iter().map(|(n, v)| format!("{n}={v}")).collect();
        f.write_str(&parts.join(";"))
    }
}

pub(super) fn read_until(text: &str) -> Option<When> {
    match text.strip_suffix('Z') {
        Some(at) => NaiveDateTime::parse_from_str(at, "%Y%m%dT%H%M%S")
            .ok()
            .map(|at| When::At(at.and_utc())),
        None if text.len() == 8 => NaiveDate::parse_from_str(text, "%Y%m%d")
            .ok()
            .map(When::Day),
        None => None,
    }
}

fn said(until: When) -> String {
    match until {
        When::At(at) => at.format("%Y%m%dT%H%M%SZ").to_string(),
        When::Day(day) => day.format("%Y%m%d").to_string(),
    }
}

/// What the user changed in one time of a series, for the whole of it: `whole`, as its
/// provider has it. The times are its own still.
pub(super) fn for_whole(event: &Event, draft: &Draft, whole: &Event) -> Draft {
    fn pick<T: Clone + PartialEq>(before: &T, written: &T, whole: &T) -> T {
        if written == before { whole } else { written }.clone()
    }
    let has = |guests: &[super::Guest], email: &str| {
        let mut guests = guests.iter();
        guests.any(|guest| same_address(&guest.email, email))
    };
    let mut guests = whole.guests.clone();
    guests.retain(|guest| !has(&event.guests, &guest.email) || has(&draft.guests, &guest.email));
    for guest in &draft.guests {
        let before = event.guests.iter();
        let mut before = before.filter(|known| same_address(&known.email, &guest.email));
        if before
            .next()
            .is_some_and(|known| known.optional == guest.optional)
        {
            continue;
        }
        match guests
            .iter_mut()
            .find(|known| same_address(&known.email, &guest.email))
        {
            Some(known) => known.optional = guest.optional,
            None => guests.push(guest.clone()),
        }
    }
    Draft {
        title: pick(&event.title, &draft.title, &whole.title),
        place: pick(&event.place, &draft.place, &whole.place),
        notes: pick(&event.notes, &draft.notes, &whole.notes),
        reminder: pick(&event.reminder, &draft.reminder, &whole.reminder),
        color: pick(&event.color, &draft.color, &whole.color),
        free: pick(&event.free, &draft.free, &whole.free),
        marked_private: pick(
            &event.marked_private,
            &draft.marked_private,
            &whole.marked_private,
        ),
        guests,
        ..Draft::of(whole)
    }
}

/// `Refused` when `one` time of a series has not the guests of the `whole`: a change to the
/// others would go to people the user does not see on it, or leave out some they do.
pub(super) fn same_guests(one: &Event, whole: &Event) -> Result<()> {
    let all_in = |some: &Event, others: &Event| {
        some.guests.iter().all(|guest| {
            let mut others = others.guests.iter().chain(&others.organizer);
            others.any(|other| same_address(&other.email, &guest.email))
        })
    };
    match all_in(one, whole) && all_in(whole, one) {
        true => Ok(()),
        false => Err(Refused::Guests.into()),
    }
}

/// How the series moves when `event`, one time of it, does. `None` when it stays at its hours.
/// `known` is that time as it is by now.
pub(super) fn shift(
    event: &Event,
    draft: &Draft,
    known: &Event,
    zone: Tz,
) -> Result<Option<Shift>> {
    let (was, is) = ((event.start, event.end), (draft.start, draft.end));
    if was == is {
        return Ok(None);
    }
    if event.original != Some(known.start) {
        return Err(Refused::Moved.into());
    }
    Shift::between(was, is, zone).map(Some)
}

/// Whether `now` has all that `draft` changes in `before`.
pub(super) fn has_all(before: &Event, draft: &Draft, now: &Event) -> bool {
    Changes::between(before, draft, now).is_ok_and(|left| left.is_none())
}

/// Refused before anything was done.
fn is_refusal(error: &anyhow::Error) -> bool {
    error.is::<Changed>()
        || error.is::<NotAllowed>()
        || error.is::<Gone>()
        || error.is::<RateLimited>()
        || error.is::<Offline>()
        || error.is::<SignedOut>()
}

/// Changes what was read as `was`, and asks again only when it is known not to have been done:
/// `Unsure` is the one error that leaves that open, and any other means nothing changed.
pub(super) fn surely(
    was: &Value,
    version: impl Fn(&Value) -> Value,
    read: impl Fn() -> Result<Value>,
    is_done: impl Fn(&Value) -> bool,
    ask: impl Fn() -> Result<Value>,
) -> Result<()> {
    let Err(error) = ask() else {
        return Ok(());
    };
    if is_refusal(&error) {
        return Err(error);
    }
    let now = read().map_err(|_| Unsure)?;
    if is_done(&now) {
        return Ok(());
    }
    if version(&now).is_null() || version(&now) != version(was) {
        return Err(Unsure.into());
    }
    if !error.is::<Unsure>() {
        return Err(error);
    }
    // The first may still get there: refused now, it may be because of that.
    ask().map(drop).map_err(|_| Unsure.into())
}

/// "This one and the following", once the new series is asked for: ends the old one, or takes
/// the new one back. `made`: whether it was, with what is known of it.
pub(super) fn split<T>(
    made: Result<T>,
    has_guests: bool,
    end: impl FnOnce() -> Result<()>,
    take_back: impl FnOnce(&T) -> Result<()>,
) -> Result<T> {
    let new = match made {
        Err(error) if error.is::<Unsure>() => return Err(HalfDone::Both.into()),
        made => made?,
    };
    match end() {
        Ok(()) => Ok(new),
        // It may have ended: without the new one, there would be none.
        Err(error) if error.is::<Unsure>() => Err(HalfDone::Both.into()),
        Err(error) => match take_back(&new) {
            Ok(()) if has_guests => Err(HalfDone::TakenBack.into()),
            Ok(()) => Err(error),
            Err(_) => Err(HalfDone::Both.into()),
        },
    }
}

/// The moment a clock in `zone` shows `at`, for the tests.
#[cfg(test)]
pub(super) fn moment(at: &str, zone: Tz) -> chrono::DateTime<chrono::Utc> {
    let at = NaiveDateTime::parse_from_str(at, "%Y-%m-%d %H:%M").unwrap();
    zone.from_local_datetime(&at).unwrap().to_utc()
}

#[cfg(test)]
#[path = "series_tests.rs"]
mod tests;
