//! How an event comes back: which days that is, and what each provider can keep of it.
//!
//! The days are counted here as the provider counts them, so what the user reads before
//! saving is what they get. What a provider has no words for is refused (`Repeat::fits`) and
//! never sent as something close to it.

use std::collections::BTreeSet;

use anyhow::Result;
use chrono::{Datelike, Days, Local, NaiveDate, TimeZone, Utc, Weekday};

use super::{Draft, NotAllowed, Service, When, midnight};

/// The last week of a month, in `On::MonthDays`.
pub const LAST_WEEK: u8 = 5;
/// The last day of a month, in `On::MonthDates`.
pub const LAST_DATE: u8 = 32;
/// The most weeks, months... between two times, and the most times.
pub const MOST_EVERY: u32 = 99;
pub const MOST_TIMES: u32 = 999;
/// How long the next time is looked for: February 29 every 99 years is never.
const FURTHEST: u32 = 366 * 100;

/// How often an event comes back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repeat {
    /// Every one, every second one... of what `on` counts in, from 1 to `MOST_EVERY`.
    pub every: u32,
    pub on: On,
    pub ends: Ends,
    /// The day weeks start on: with every second week, it says which days are of one week.
    pub week_start: Weekday,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum On {
    Days,
    /// These days of the week, from 0 for Monday.
    Weeks(BTreeSet<u8>),
    /// These days of the month: 1 to 31, or `LAST_DATE`.
    MonthDates(BTreeSet<u8>),
    /// The first (1) to the fourth, or the last (`LAST_WEEK`), of these days of the week.
    MonthDays {
        weeks: BTreeSet<u8>,
        days: BTreeSet<u8>,
    },
    /// The date of the first time.
    YearDate,
    /// The first time's day of the week, as far into its month as it is then (`week_of`).
    YearDay,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ends {
    #[default]
    Never,
    /// With the last time on this day or before it.
    On(NaiveDate),
    /// After this many times.
    After(u32),
}

/// `day`'s number in its week, from 0 for Monday.
pub fn weekday(day: NaiveDate) -> u8 {
    day.weekday().num_days_from_monday() as u8
}

/// Which of its weekday in its month `day` is: the first to the fourth, or the last.
pub fn week_of(day: NaiveDate) -> u8 {
    (day.day0() / 7 + 1).min(LAST_WEEK.into()) as u8
}

fn is_last_week(day: NaiveDate) -> bool {
    day.day() + 7 > u32::from(day.num_days_in_month())
}

/// `day` is, in its month, on one of `dates`. A date that a shorter month does not have is
/// skipped, or its last day where the provider takes that (`falls_back`).
fn is_on_date(day: NaiveDate, dates: &BTreeSet<u8>, falls_back: bool) -> bool {
    let is_last = day.day() == u32::from(day.num_days_in_month());
    dates.iter().any(|date| match *date {
        LAST_DATE => is_last,
        date => {
            u32::from(date) == day.day() || (falls_back && is_last && u32::from(date) > day.day())
        }
    })
}

/// Outlook has an event of the 31st on the last day of a shorter month; the others skip that
/// month, as RFC 5545 has it.
pub fn falls_back(service: Service) -> bool {
    service == Service::Microsoft
}

impl Repeat {
    pub fn new(every: u32, on: On) -> Self {
        Repeat {
            every,
            on,
            ends: Ends::Never,
            week_start: Weekday::Mon,
        }
    }

    /// Whether the two are on the same days: the day weeks start on only counts when some of
    /// them are left out, and an event is on several of their days.
    pub fn is_like(&self, other: &Repeat) -> bool {
        let counts = self.every > 1 && matches!(&self.on, On::Weeks(days) if days.len() > 1);
        (self.every, &self.on, self.ends) == (other.every, &other.on, other.ends)
            && (!counts || self.week_start == other.week_start)
    }

    /// Whether `service` can keep it: Graph's pattern has one day a month, and Zoho documents
    /// no more than one, nor the last day of a month.
    pub fn fits(&self, service: Service) -> bool {
        let is_whole = (1..=MOST_EVERY).contains(&self.every)
            && match &self.on {
                On::Weeks(days) => !days.is_empty(),
                On::MonthDates(dates) => !dates.is_empty(),
                On::MonthDays { weeks, days } => !weeks.is_empty() && !days.is_empty(),
                On::Days | On::YearDate | On::YearDay => true,
            };
        let is_known = match (service, &self.on) {
            (Service::Google | Service::CalDav, _) => true,
            (Service::Microsoft, On::MonthDates(dates)) => dates.len() == 1,
            (Service::Zoho, On::MonthDates(dates)) => {
                dates.len() == 1 && !dates.contains(&LAST_DATE)
            }
            (_, On::MonthDays { weeks, days }) => weeks.len() * days.len() == 1,
            _ => true,
        };
        is_whole && is_known
    }

    /// The day weeks start on at `service`. Zoho documents no way to say it.
    fn week_start(&self, service: Service) -> Weekday {
        match service {
            Service::Zoho => Weekday::Mon,
            _ => self.week_start,
        }
    }

    /// The days it is on, from the first that can be on or after `from`.
    pub fn days(&self, from: NaiveDate, service: Service) -> impl Iterator<Item = NaiveDate> {
        let every = i64::from(self.every.max(1));
        let most = match self.ends {
            Ends::After(times) => times as usize,
            _ => usize::MAX,
        };
        let until = match self.ends {
            Ends::On(day) => day,
            _ => NaiveDate::MAX,
        };
        let week_start = self.week_start(service);
        let mut first: Option<NaiveDate> = None;
        let mut next = Some(from);
        std::iter::from_fn(move || {
            for _ in 0..FURTHEST {
                let day = next?;
                next = day.succ_opt();
                let start = first.unwrap_or(day);
                if self.is_on(day, start, service)
                    && self.apart(start, day, week_start) % every == 0
                {
                    first = Some(start);
                    return Some(day);
                }
            }
            next = None;
            None
        })
        .take_while(move |day| *day <= until)
        .take(most)
    }

    /// Whether `day` is one of its days, whatever `every` leaves out. `first` is its first.
    fn is_on(&self, day: NaiveDate, first: NaiveDate, service: Service) -> bool {
        match &self.on {
            On::Days => true,
            On::Weeks(days) => days.contains(&weekday(day)),
            On::MonthDates(dates) => is_on_date(day, dates, falls_back(service)),
            On::MonthDays { weeks, days } => days.contains(&weekday(day)) && is_in_week(day, weeks),
            On::YearDate => {
                let date = BTreeSet::from([first.day() as u8]);
                day.month() == first.month() && is_on_date(day, &date, falls_back(service))
            }
            On::YearDay => {
                day.month() == first.month()
                    && weekday(day) == weekday(first)
                    && is_in_week(day, &BTreeSet::from([week_of(first)]))
            }
        }
    }

    /// How many days, weeks... after `first` the one `day` is in comes.
    fn apart(&self, first: NaiveDate, day: NaiveDate, week_start: Weekday) -> i64 {
        let months = |day: NaiveDate| i64::from(day.year()) * 12 + i64::from(day.month0());
        match self.on {
            On::Days => (day - first).num_days(),
            On::Weeks(_) => {
                let into = i64::from(first.weekday().days_since(week_start));
                ((day - first).num_days() + into) / 7
            }
            On::MonthDates(_) | On::MonthDays { .. } => months(day) - months(first),
            On::YearDate | On::YearDay => i64::from(day.year() - first.year()),
        }
    }

    /// As iCalendar's RRULE, for an event whose first time is at `start`. Google and Zoho
    /// take it.
    pub(super) fn rule(&self, start: When, service: Service) -> String {
        const DAYS: [&str; 7] = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"];
        let named = |day: &u8| DAYS[usize::from(*day) % 7];
        let nth = |week: u8| match week {
            LAST_WEEK => "-1".to_string(),
            week => week.to_string(),
        };
        let first = start.moment().date_naive();
        let every = self.every;
        let mut rule = match &self.on {
            On::Days => format!("FREQ=DAILY;INTERVAL={every}"),
            On::Weeks(days) => {
                let days: Vec<&str> = days.iter().map(named).collect();
                format!("FREQ=WEEKLY;INTERVAL={every};BYDAY={}", days.join(","))
            }
            On::MonthDates(dates) => {
                let dates: Vec<String> = dates
                    .iter()
                    .map(|date| match *date {
                        LAST_DATE => "-1".to_string(),
                        date => date.to_string(),
                    })
                    .collect();
                format!(
                    "FREQ=MONTHLY;INTERVAL={every};BYMONTHDAY={}",
                    dates.join(",")
                )
            }
            On::MonthDays { weeks, days } => {
                let days: Vec<String> = weeks
                    .iter()
                    .flat_map(|week| days.iter().map(|day| nth(*week) + named(day)))
                    .collect();
                format!("FREQ=MONTHLY;INTERVAL={every};BYDAY={}", days.join(","))
            }
            On::YearDate => format!(
                "FREQ=YEARLY;INTERVAL={every};BYMONTH={};BYMONTHDAY={}",
                first.month(),
                first.day()
            ),
            On::YearDay => format!(
                "FREQ=YEARLY;INTERVAL={every};BYMONTH={};BYDAY={}{}",
                first.month(),
                nth(week_of(first)),
                named(&weekday(first))
            ),
        };
        let week_start = self.week_start(service);
        if matches!(self.on, On::Weeks(_)) && every > 1 && week_start != Weekday::Mon {
            let day = week_start.num_days_from_monday() as u8;
            rule += &format!(";WKST={}", named(&day));
        }
        match self.ends {
            Ends::Never => {}
            Ends::After(times) => rule += &format!(";COUNT={times}"),
            Ends::On(day) if start.is_day() => rule += &format!(";UNTIL={}", day.format("%Y%m%d")),
            Ends::On(day) => {
                // Every time on that day is before the next one starts here.
                let after = midnight(day.succ_opt().unwrap_or(day)).with_timezone(&Utc);
                let last = after - chrono::Duration::seconds(1);
                rule += &format!(";UNTIL={}", last.format("%Y%m%dT%H%M%SZ"));
            }
        }
        rule
    }
}

fn is_in_week(day: NaiveDate, weeks: &BTreeSet<u8>) -> bool {
    let week = (day.day0() / 7 + 1) as u8;
    (week < LAST_WEEK && weeks.contains(&week)) || (weeks.contains(&LAST_WEEK) && is_last_week(day))
}

/// `when`, `days` later at the same hour here.
fn later(when: When, days: u64) -> When {
    match when {
        When::Day(day) => When::Day(day + Days::new(days)),
        When::At(at) => {
            let here = at.with_timezone(&Local).naive_local() + Days::new(days);
            let there = Local.from_local_datetime(&here).earliest();
            When::At(there.map_or(at + Days::new(days), |there| there.to_utc()))
        }
    }
}

/// `draft` with its start on the first day it repeats on: providers do not agree on what a
/// start on another day is. `NotAllowed` for what `service` cannot keep, or is on no day.
pub(super) fn from_its_first(draft: &Draft, service: Service) -> Result<Draft> {
    let mut draft = draft.clone();
    let Some(repeat) = &draft.repeat else {
        return Ok(draft);
    };
    if !repeat.fits(service) {
        return Err(NotAllowed.into());
    }
    let from = draft.start.moment().date_naive();
    let first = repeat.days(from, service).next().ok_or(NotAllowed)?;
    let days = (first - from).num_days().unsigned_abs();
    if days > 0 {
        let start = later(draft.start, days);
        draft.end = match (draft.start, draft.end) {
            (When::At(from), When::At(to)) => match start {
                When::At(start) => When::At(start + (to - from)),
                day => day,
            },
            (_, end) => later(end, days),
        };
        draft.start = start;
    }
    Ok(draft)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn set(all: &[u8]) -> BTreeSet<u8> {
        all.iter().copied().collect()
    }

    fn shown(repeat: &Repeat, from: &str, service: Service, most: usize) -> Vec<String> {
        let days = repeat.days(day(from), service).take(most);
        days.map(|day| day.to_string()).collect()
    }

    fn rule(repeat: &Repeat, start: &str) -> String {
        repeat.rule(When::Day(day(start)), Service::Google)
    }

    #[test]
    fn every_second_week_counts_from_the_first_day_it_can_be_on() {
        let repeat = Repeat::new(2, On::Weeks(set(&[0, 3])));
        assert_eq!(
            shown(&repeat, "2026-12-22", Service::Google, 4),
            ["2026-12-24", "2027-01-04", "2027-01-07", "2027-01-18"]
        );
        assert_eq!(
            rule(&repeat, "2026-12-24"),
            "FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,TH"
        );
    }

    #[test]
    fn the_day_weeks_start_on_says_which_days_are_of_one_week() {
        let mut repeat = Repeat::new(2, On::Weeks(set(&[1, 6])));
        let monday = ["2026-12-22", "2026-12-27", "2027-01-05"];
        assert_eq!(shown(&repeat, "2026-12-22", Service::Google, 3), monday);
        repeat.week_start = Weekday::Sun;
        assert_eq!(
            shown(&repeat, "2026-12-22", Service::Google, 3),
            ["2026-12-22", "2027-01-03", "2027-01-05"]
        );
        assert!(rule(&repeat, "2026-12-22").ends_with(";WKST=SU"));
        // Zoho has no word for it: neither what is sent nor what is shown pretends it does.
        assert_eq!(shown(&repeat, "2026-12-22", Service::Zoho, 3), monday);
        let sent = repeat.rule(When::Day(day("2026-12-22")), Service::Zoho);
        assert!(!sent.contains("WKST"));
    }

    #[test]
    fn the_first_and_third_tuesdays_are_not_every_second_week() {
        let repeat = Repeat::new(
            1,
            On::MonthDays {
                weeks: set(&[1, 3]),
                days: set(&[1]),
            },
        );
        // June has five: three weeks go by after the third.
        assert_eq!(
            shown(&repeat, "2027-06-01", Service::Google, 3),
            ["2027-06-01", "2027-06-15", "2027-07-06"]
        );
        assert_eq!(
            rule(&repeat, "2027-06-01"),
            "FREQ=MONTHLY;INTERVAL=1;BYDAY=1TU,3TU"
        );
        assert!(repeat.fits(Service::Google));
        assert!(!repeat.fits(Service::Microsoft));
        assert!(!repeat.fits(Service::Zoho));
    }

    #[test]
    fn the_last_friday_is_the_fourth_or_the_fifth() {
        let weeks = set(&[LAST_WEEK]);
        let repeat = Repeat::new(
            1,
            On::MonthDays {
                weeks,
                days: set(&[4]),
            },
        );
        assert_eq!(
            shown(&repeat, "2027-01-01", Service::Zoho, 3),
            ["2027-01-29", "2027-02-26", "2027-03-26"]
        );
        assert_eq!(
            rule(&repeat, "2027-01-29"),
            "FREQ=MONTHLY;INTERVAL=1;BYDAY=-1FR"
        );
        assert_eq!(week_of(day("2027-01-29")), LAST_WEEK);
        assert_eq!(week_of(day("2027-02-26")), 4);
    }

    #[test]
    fn the_31st_is_skipped_or_the_last_day_as_the_provider_has_it() {
        let on_31 = Repeat::new(1, On::MonthDates(set(&[31])));
        assert_eq!(
            shown(&on_31, "2027-01-31", Service::Google, 2),
            ["2027-01-31", "2027-03-31"]
        );
        assert_eq!(
            shown(&on_31, "2027-01-31", Service::Microsoft, 2),
            ["2027-01-31", "2027-02-28"]
        );
        let last = Repeat::new(1, On::MonthDates(set(&[LAST_DATE])));
        assert_eq!(
            shown(&last, "2027-02-01", Service::Google, 2),
            ["2027-02-28", "2027-03-31"]
        );
        assert_eq!(
            rule(&last, "2027-02-28"),
            "FREQ=MONTHLY;INTERVAL=1;BYMONTHDAY=-1"
        );
        assert!(last.fits(Service::Microsoft));
        assert!(!last.fits(Service::Zoho));
        let twice = Repeat::new(1, On::MonthDates(set(&[1, 15])));
        assert_eq!(
            rule(&twice, "2027-01-01"),
            "FREQ=MONTHLY;INTERVAL=1;BYMONTHDAY=1,15"
        );
        assert!(!twice.fits(Service::Microsoft));
    }

    #[test]
    fn a_year_later_is_the_same_date_or_the_same_weekday_of_the_month() {
        let on_date = Repeat::new(1, On::YearDate);
        assert_eq!(
            shown(&on_date, "2028-02-29", Service::Google, 2),
            ["2028-02-29", "2032-02-29"]
        );
        assert_eq!(
            shown(&on_date, "2028-02-29", Service::Microsoft, 2),
            ["2028-02-29", "2029-02-28"]
        );
        let on_day = Repeat::new(1, On::YearDay);
        assert_eq!(
            shown(&on_day, "2026-12-22", Service::Google, 2),
            ["2026-12-22", "2027-12-28"]
        );
        assert_eq!(
            rule(&on_day, "2026-12-22"),
            "FREQ=YEARLY;INTERVAL=1;BYMONTH=12;BYDAY=4TU"
        );
    }

    #[test]
    fn it_ends_on_a_day_that_counts_or_after_some_times() {
        let mut repeat = Repeat::new(3, On::Days);
        repeat.ends = Ends::After(2);
        assert_eq!(
            shown(&repeat, "2026-12-30", Service::Google, 9),
            ["2026-12-30", "2027-01-02"]
        );
        assert!(rule(&repeat, "2026-12-30").ends_with(";COUNT=2"));
        repeat.ends = Ends::On(day("2027-01-05"));
        assert_eq!(shown(&repeat, "2026-12-30", Service::Google, 9).len(), 3);
        assert!(rule(&repeat, "2026-12-30").ends_with(";UNTIL=20270105"));
        // The last minute of that day here is still of it, the first of the next is not.
        let at = midnight(day("2026-12-30")).to_utc();
        let until = midnight(day("2027-01-06")).to_utc() - chrono::Duration::seconds(1);
        let said = until.format(";UNTIL=%Y%m%dT%H%M%SZ").to_string();
        assert!(repeat.rule(When::At(at), Service::Zoho).ends_with(&said));
    }

    #[test]
    fn a_day_that_never_comes_ends_the_search() {
        let never = Repeat::new(1, On::MonthDates(set(&[40])));
        assert_eq!(never.days(day("2026-12-22"), Service::Google).next(), None);
        let far = NaiveDate::MAX;
        assert_eq!(
            Repeat::new(1, On::Days).days(far, Service::Google).count(),
            1
        );
    }

    #[test]
    fn an_event_starts_on_the_first_day_it_repeats_on_at_the_same_hour() {
        // Over the change to summer time, where there is one.
        let start = midnight(day("2027-03-26")).to_utc() + chrono::Duration::hours(9);
        let mut draft = Draft {
            key: String::new(),
            title: String::new(),
            start: When::At(start),
            end: When::At(start + chrono::Duration::hours(1)),
            place: String::new(),
            notes: String::new(),
            guests: Vec::new(),
            repeat: Some(Repeat::new(1, On::Weeks(set(&[0])))),
            was: None,
            reminder: None,
            color: None,
            free: false,
            marked_private: false,
            video: false,
            agreed: 0,
        };
        let moved = from_its_first(&draft, Service::Google).unwrap();
        let (from, to) = (moved.start.moment(), moved.end.moment());
        assert_eq!(from.date_naive(), day("2027-03-29"));
        assert_eq!(from.time(), draft.start.moment().time());
        assert_eq!(to - from, chrono::Duration::hours(1));
        draft.start = When::Day(day("2027-03-26"));
        draft.end = When::Day(day("2027-03-28"));
        let moved = from_its_first(&draft, Service::Google).unwrap();
        assert_eq!(moved.end, When::Day(day("2027-03-31")));
        // Over before it starts, or more than the provider can keep: nothing is made.
        for (ends, on) in [
            (Ends::On(day("2027-03-01")), On::Days),
            (Ends::Never, On::MonthDates(set(&[1, 15]))),
        ] {
            draft.repeat = Some(Repeat {
                ends,
                ..Repeat::new(1, on)
            });
            let refused = from_its_first(&draft, Service::Microsoft).unwrap_err();
            assert!(refused.is::<NotAllowed>());
        }
    }
}
