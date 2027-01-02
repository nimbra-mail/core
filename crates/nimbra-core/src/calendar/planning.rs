//! When the user is taken and when they are free, from every calendar at once: an event of a
//! hidden calendar takes its time all the same.

use std::collections::HashSet;

use chrono::{
    DateTime, Datelike as _, Duration, Local, NaiveDate, NaiveTime, TimeZone as _, Timelike as _,
    Weekday,
};

use super::{Event, When};

/// The working day free times are looked for in.
const DAY_STARTS: u32 = 9;
const DAY_ENDS: u32 = 18;
const AFTERNOON: u32 = 13;
/// Times are offered on the half hour.
const STEP: Duration = Duration::minutes(30);
/// How far apart two free times offered are.
const APART: Duration = Duration::hours(1);
/// How many days a free time is looked for in, half of them before the time it is to be near.
const DAYS: i64 = 14;

/// The events that take the same time as one from `start` until `end`, whichever calendar
/// they are in, those of whole days last: such a day is taken when it is not shown as free,
/// by a trip or a day off. `moved`, the event that would be there, is not in its own way, nor
/// are its copies in other calendars; another time of the same series is.
pub fn clashes<'a>(
    events: impl IntoIterator<Item = &'a Event>,
    moved: Option<&Event>,
    start: When,
    end: When,
) -> Vec<&'a Event> {
    let (When::At(start), When::At(end)) = (start, end) else {
        return Vec::new();
    };
    let mut found: Vec<&Event> = events
        .into_iter()
        .filter(|event| event.busy())
        .filter(|event| moved.is_none_or(|moved| !event.is_copy_of(moved)))
        .filter(|event| event.start.moment() < end && event.end.moment() > start)
        .collect();
    found.sort_by_key(|event| (event.start.is_day(), event.start.moment()));
    let mut seen = HashSet::new();
    found.retain(|event| event.uid.is_empty() || seen.insert((&event.uid, event.start)));
    found
}

/// Up to `count` free times of `length` in working hours, the closest to `near` first chosen
/// and given in their order: a meeting that has to move stays near where it was. None is
/// before `earliest`, on a weekend, or on a day `off` says is not worked. Two on the same day
/// are an hour apart or more, so that they are real choices. A meeting of no length has none.
pub fn free_times(
    events: &[Event],
    near: DateTime<Local>,
    length: Duration,
    earliest: DateTime<Local>,
    off: impl Fn(NaiveDate) -> bool,
    count: usize,
) -> Vec<(DateTime<Local>, DateTime<Local>)> {
    if length <= Duration::zero() {
        return Vec::new();
    }
    let worked =
        |day: &NaiveDate| !matches!(day.weekday(), Weekday::Sat | Weekday::Sun) && !off(*day);
    let mut free: Vec<(DateTime<Local>, DateTime<Local>)> = earliest
        .max(near - Duration::days(DAYS / 2))
        .date_naive()
        .iter_days()
        .take(DAYS as usize)
        .filter(worked)
        .flat_map(|day| steps(day, length))
        .filter(|(start, end)| {
            let (start, end) = (When::At(start.to_utc()), When::At(end.to_utc()));
            start.moment() >= earliest && clashes(events, None, start, end).is_empty()
        })
        .collect();
    free.sort_by_key(|(start, _)| (*start - near).abs());
    let mut chosen: Vec<(DateTime<Local>, DateTime<Local>)> = Vec::new();
    for (start, end) in free {
        if chosen.len() == count {
            break;
        }
        if chosen
            .iter()
            .all(|(other, _)| (*other - start).abs() >= APART)
        {
            chosen.push((start, end));
        }
    }
    chosen.sort();
    chosen
}

/// The next `count` times of `length` in working hours that nothing in `taken` meets, from
/// `earliest` and before `until`: the first one of each morning and each afternoon, so that
/// they are real choices. None is on a weekend, or on a day `off` says is not worked.
pub fn next_times(
    taken: &[(DateTime<Local>, DateTime<Local>)],
    length: Duration,
    (earliest, until): (DateTime<Local>, DateTime<Local>),
    off: impl Fn(NaiveDate) -> bool,
    count: usize,
) -> Vec<(DateTime<Local>, DateTime<Local>)> {
    if length <= Duration::zero() {
        return Vec::new();
    }
    let is_free = |(start, end): &(DateTime<Local>, DateTime<Local>)| {
        *start >= earliest
            && *end <= until
            && !taken.iter().any(|(from, to)| from < end && to > start)
    };
    let is_afternoon = |start: &DateTime<Local>| start.hour() >= AFTERNOON;
    let mut chosen: Vec<(DateTime<Local>, DateTime<Local>)> = Vec::new();
    for day in earliest.date_naive().iter_days() {
        if chosen.len() >= count || day > until.date_naive() {
            break;
        }
        if matches!(day.weekday(), Weekday::Sat | Weekday::Sun) || off(day) {
            continue;
        }
        let free: Vec<_> = steps(day, length).into_iter().filter(is_free).collect();
        let morning = free.iter().find(|(start, _)| !is_afternoon(start)).copied();
        // One that goes on past noon leaves the afternoon to another that does not meet it.
        let afternoon = free
            .iter()
            .copied()
            .find(|(start, _)| is_afternoon(start) && morning.is_none_or(|(_, end)| end <= *start));
        chosen.extend(morning.into_iter().chain(afternoon));
    }
    chosen.truncate(count);
    chosen
}

/// Every time of `length` in the working hours of `day`.
fn steps(day: NaiveDate, length: Duration) -> Vec<(DateTime<Local>, DateTime<Local>)> {
    let at = |hour: u32| {
        Local
            .from_local_datetime(&day.and_time(NaiveTime::from_hms_opt(hour, 0, 0)?))
            .earliest()
    };
    let (Some(first), Some(last)) = (at(DAY_STARTS), at(DAY_ENDS)) else {
        return Vec::new();
    };
    std::iter::successors(Some(first), |start| Some(*start + STEP))
        .map(|start| (start, start + length))
        .take_while(|(_, end)| *end <= last)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::Answer;

    #[test]
    fn a_meeting_in_two_calendars_clashes_once_whatever_is_between() {
        let (start, end) = (at(22, 10, 0), at(22, 11, 0));
        let mut copy = event("a", start, end);
        copy.calendar = "other".into();
        let events = [event("a", start, end), event("b", start, end), copy];
        let (from, to) = (When::At(start.to_utc()), When::At(end.to_utc()));
        let found = clashes(&events, None, from, to);
        let found: Vec<&str> = found.iter().map(|event| event.uid.as_str()).collect();
        assert_eq!(found, ["a", "b"]);
    }

    fn at(day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, day, hour, minute, 0)
            .unwrap()
    }

    fn event(uid: &str, start: DateTime<Local>, end: DateTime<Local>) -> Event {
        Event {
            id: uid.into(),
            account: "a1".into(),
            calendar: "c".into(),
            uid: uid.into(),
            series: None,
            original: None,
            changed_alone: false,
            title: uid.into(),
            start: When::At(start.to_utc()),
            end: When::At(end.to_utc()),
            place: String::new(),
            notes: String::new(),
            join: None,
            page: None,
            organizer: None,
            made_by: None,
            guests: Vec::new(),
            mine: true,
            can_change: true,
            answer: None,
            free: false,
            private: false,
            marked_private: false,
            can_set_free: true,
            can_set_private: true,
            reminder: None,
            color: None,
        }
    }

    fn names(found: Vec<&Event>) -> Vec<&str> {
        found.into_iter().map(|event| event.uid.as_str()).collect()
    }

    #[test]
    fn events_that_touch_do_not_clash_and_ones_that_overlap_do() {
        let events = [
            event("before", at(22, 9, 0), at(22, 10, 0)),
            event("over", at(22, 10, 30), at(22, 11, 30)),
            event("after", at(22, 11, 0), at(22, 12, 0)),
        ];
        let (start, end) = (
            When::At(at(22, 10, 0).to_utc()),
            When::At(at(22, 11, 0).to_utc()),
        );
        assert_eq!(names(clashes(&events, None, start, end)), ["over"]);
        assert!(clashes(&events, Some(&events[1]), start, end).is_empty());
    }

    #[test]
    fn a_meeting_is_not_in_its_own_way_but_another_time_of_it_is() {
        let mut series = [
            event("s", at(22, 9, 0), at(22, 10, 0)),
            event("s", at(23, 9, 0), at(23, 10, 0)),
            event("s", at(22, 9, 0), at(22, 10, 0)),
        ];
        series[1].id = "s2".into();
        series[2].calendar = "home".into();
        let clashing = |day| {
            let (start, end) = (at(day, 9, 30).to_utc(), at(day, 10, 30).to_utc());
            clashes(&series, Some(&series[0]), When::At(start), When::At(end)).len()
        };
        assert_eq!(clashing(22), 0);
        assert_eq!(clashing(23), 1);
    }

    #[test]
    fn what_takes_no_time_never_clashes_and_a_day_away_does() {
        let (start, end) = (at(22, 10, 0), at(22, 11, 0));
        let mut free = event("free", start, end);
        free.free = true;
        let mut refused = event("refused", start, end);
        refused.answer = Some(Answer::No);
        let whole_day = |uid: &str, free: bool| Event {
            start: When::Day(start.date_naive()),
            end: When::Day(start.date_naive().succ_opt().unwrap()),
            free,
            ..event(uid, start, end)
        };
        let mut waiting = event("waiting", start, end);
        waiting.answer = Some(Answer::Waiting);
        let events = [
            free,
            refused,
            whole_day("birthday", true),
            whole_day("trip", false),
            waiting,
        ];
        assert_eq!(
            names(clashes(
                &events,
                None,
                When::At(start.to_utc()),
                When::At(end.to_utc())
            )),
            ["waiting", "trip"]
        );
    }

    #[test]
    fn the_same_meeting_in_two_calendars_is_one_clash() {
        let mut other = event("m", at(22, 10, 0), at(22, 11, 0));
        other.calendar = "work".into();
        let events = [event("m", at(22, 10, 0), at(22, 11, 0)), other];
        let (start, end) = (
            When::At(at(22, 10, 0).to_utc()),
            When::At(at(22, 11, 0).to_utc()),
        );
        assert_eq!(clashes(&events, None, start, end).len(), 1);
    }

    fn starts(found: Vec<(DateTime<Local>, DateTime<Local>)>) -> Vec<DateTime<Local>> {
        found.into_iter().map(|(start, _)| start).collect()
    }

    #[test]
    fn free_times_stay_near_and_are_really_free() {
        // Wednesday the 23rd at noon has to move; the morning and 13:00 are taken.
        let events = [
            event("moving", at(23, 12, 0), at(23, 13, 0)),
            event("morning", at(23, 9, 0), at(23, 12, 0)),
            event("lunch", at(23, 13, 0), at(23, 14, 0)),
        ];
        let hour = Duration::hours(1);
        let near = |now, count| free_times(&events, at(23, 12, 0), hour, now, |_| false, count);
        assert_eq!(
            starts(near(at(22, 10, 24), 3)),
            [at(23, 14, 0), at(23, 15, 0), at(23, 16, 0)]
        );
        // Not in the past, wherever it was.
        assert_eq!(starts(near(at(23, 16, 40), 1)), [at(23, 17, 0)]);
    }

    #[test]
    fn free_times_are_on_days_that_are_worked() {
        // Friday the 25th is off, the weekend too, and Monday is a day away.
        let mut away = event("trip", at(28, 0, 0), at(29, 0, 0));
        away.start = When::Day(at(28, 0, 0).date_naive());
        away.end = When::Day(at(29, 0, 0).date_naive());
        let friday = at(25, 0, 0).date_naive();
        let found = |events: &[Event]| {
            let off = |day| day == friday;
            starts(free_times(
                events,
                at(25, 9, 0),
                Duration::hours(1),
                at(25, 8, 0),
                off,
                1,
            ))
        };
        assert_eq!(found(&[]), [at(28, 9, 0)]);
        assert_eq!(found(&[away.clone()]), [at(29, 9, 0)]);
        away.free = true;
        assert_eq!(found(&[away]), [at(28, 9, 0)]);
    }

    #[test]
    fn a_meeting_weeks_away_is_offered_times_around_it() {
        let (now, near) = (at(1, 9, 0), at(23, 11, 0));
        let hour = Duration::hours(1);
        let found = starts(free_times(&[], near, hour, now, |_| false, 3));
        assert_eq!(found, [at(23, 10, 0), at(23, 11, 0), at(23, 12, 0)]);
    }

    #[test]
    fn a_free_time_fits_in_the_working_day() {
        let day = at(22, 8, 0);
        let long = |hours| free_times(&[], day, Duration::hours(hours), day, |_| false, 1);
        assert_eq!(long(6)[0], (at(22, 9, 0), at(22, 15, 0)));
        assert!(long(10).is_empty());
        assert!(long(0).is_empty() && long(-1).is_empty());
    }

    #[test]
    fn the_next_times_are_the_first_of_each_half_day_that_everyone_has() {
        let taken = [
            (at(22, 9, 0), at(22, 11, 30)),
            (at(22, 13, 0), at(22, 14, 15)),
            // A whole day away.
            (at(23, 0, 0), at(24, 0, 0)),
        ];
        let hour = Duration::hours(1);
        let next = |length, from, until, count| {
            starts(next_times(
                &taken,
                length,
                (from, until),
                |day| day == at(25, 0, 0).date_naive(),
                count,
            ))
        };
        let end = at(31, 0, 0);
        assert_eq!(
            next(hour, at(22, 10, 24), end, 5),
            // Friday is off, then comes the weekend.
            [
                at(22, 11, 30),
                at(22, 14, 30),
                at(24, 9, 0),
                at(24, 13, 0),
                at(28, 9, 0)
            ]
        );
        // Over noon, one is not offered with another that meets it.
        let long = next(Duration::hours(4), at(24, 10, 0), at(25, 0, 0), 5);
        assert_eq!(long, [at(24, 10, 0), at(24, 14, 0)]);
        assert!(next(hour, at(22, 17, 30), at(24, 0, 0), 5).is_empty());
        assert!(next(Duration::zero(), at(22, 10, 0), end, 5).is_empty());
    }
}
