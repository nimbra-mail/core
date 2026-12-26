use chrono_tz::Europe::Paris;

use super::*;

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn at(text: &str) -> When {
    When::At(series::moment(text, Paris))
}

fn set(all: &[u8]) -> BTreeSet<u8> {
    all.iter().copied().collect()
}

/// `rule`, for a whole day that is first on Tuesday, December 1: no time zone counts.
fn read(rule: &str) -> Option<Repeat> {
    let first = When::Day(day("2026-12-01"));
    read_rule(&Rule::parse(rule).unwrap(), first, chrono_tz::UTC)
}

#[test]
fn what_is_written_is_read_back_the_same() {
    let first = When::Day(day("2026-12-01"));
    let month = |weeks: &[u8], days: &[u8]| On::MonthDays {
        weeks: set(weeks),
        days: set(days),
    };
    for on in [
        On::Days,
        On::Weeks(set(&[1, 3])),
        On::MonthDates(set(&[1, 15, LAST_DATE])),
        month(&[1, LAST_WEEK], &[1]),
        month(&[1], &[1, 3]),
        On::YearDate,
        On::YearDay,
    ] {
        for ends in [Ends::Never, Ends::After(9), Ends::On(day("2027-06-01"))] {
            let repeat = Repeat {
                ends,
                ..Repeat::new(2, on.clone())
            };
            let rule = repeat.rule(first, Service::Google);
            assert_eq!(read(&rule), Some(repeat), "{rule}");
        }
    }
}

#[test]
fn a_rule_in_other_words_is_the_same_one() {
    let tuesday = Repeat::new(1, On::Weeks(set(&[1])));
    let workdays = Repeat::new(1, On::Weeks(set(&[0, 1, 2, 3, 4])));
    let last = On::MonthDays {
        weeks: set(&[LAST_WEEK]),
        days: set(&[1]),
    };
    for (rule, is) in [
        ("FREQ=WEEKLY", tuesday.clone()),
        ("FREQ=WEEKLY;INTERVAL=1;BYDAY=TU;WKST=MO", tuesday),
        ("FREQ=DAILY;BYDAY=MO,TU,WE,TH,FR", workdays),
        ("FREQ=MONTHLY", Repeat::new(1, On::MonthDates(set(&[1])))),
        ("FREQ=MONTHLY;BYDAY=TU;BYSETPOS=-1", Repeat::new(1, last)),
        (
            "FREQ=YEARLY;BYMONTH=12;BYDAY=1TU",
            Repeat::new(1, On::YearDay),
        ),
    ] {
        assert_eq!(read(rule), Some(is), "{rule}");
    }
}

#[test]
fn a_rule_that_cannot_be_said_exactly_is_kept() {
    for rule in [
        "FREQ=HOURLY",
        "FREQ=DAILY;INTERVAL=2;BYDAY=MO,TU",
        "FREQ=WEEKLY;INTERVAL=100",
        "FREQ=WEEKLY;COUNT=1000",
        "FREQ=WEEKLY;BYDAY=2TU",
        "FREQ=WEEKLY;BYHOUR=9",
        "FREQ=MONTHLY;BYMONTHDAY=-2",
        "FREQ=MONTHLY;BYDAY=TU",
        "FREQ=MONTHLY;BYDAY=1TU,3TH",
        // The first of the working days is one day, not each of them.
        "FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=1",
        "FREQ=MONTHLY;BYMONTH=3",
        "FREQ=YEARLY;BYMONTH=11;BYMONTHDAY=1",
        "FREQ=YEARLY;BYWEEKNO=52",
        "FREQ=WEEKLY;UNTIL=20270601T080000Z",
        "FREQ=WEEKLY;UNTIL=SOON",
    ] {
        assert_eq!(read(rule), None, "{rule}");
    }
    // Its first time is not on its days: nobody counts from the same one.
    let rule = read("FREQ=WEEKLY;BYDAY=WE");
    let first = When::Day(day("2026-12-01"));
    let series = Series::new(rule, first, String::new(), Service::Google);
    assert_eq!(series.repeat, None);
    // More than its provider can be asked for.
    let dates = Some(Repeat::new(1, On::MonthDates(set(&[1, 15]))));
    let series = Series::new(dates.clone(), first, String::new(), Service::Zoho);
    assert_eq!(series.repeat, None);
    let series = Series::new(dates.clone(), first, String::new(), Service::Google);
    assert_eq!(series.repeat, dates);
}

#[test]
fn the_last_day_is_the_one_its_last_time_can_be_on() {
    let ends = |until: &str| {
        let rule = Rule::parse(&format!("FREQ=DAILY;UNTIL={until}")).unwrap();
        // The hour is the same all year there, and so is the day here.
        read_rule(&rule, at("2026-12-01 10:00"), Paris).map(|repeat| repeat.ends)
    };
    let on = |text| Some(Ends::On(day(text)));
    assert_eq!(ends("20270601T080000Z"), on("2027-06-01"));
    assert_eq!(ends("20270601T075959Z"), on("2027-05-31"));
    assert_eq!(ends("20270601T215959Z"), on("2027-06-01"));
}

/// Ten Tuesdays from December 1, seen from the fourth.
fn ten() -> (Event, Draft) {
    let first = When::Day(day("2026-12-01"));
    let was = Repeat {
        ends: Ends::After(10),
        ..Repeat::new(1, On::Weeks(set(&[1])))
    };
    let item = serde_json::json!({
        "id": "s1_20261222", "iCalUID": "s1", "recurringEventId": "s1", "summary": "Plans",
        "start": {"date": "2026-12-22"}, "end": {"date": "2026-12-23"},
        "originalStartTime": {"date": "2026-12-22"},
        "organizer": {"email": "ana@example.com", "self": true},
    });
    let google = crate::calendar::google::Google(crate::calendar::api::for_tests(Service::Google));
    let event = google.read("ana@example.com", &item).unwrap();
    let series = Series::new(Some(was.clone()), first, "ten".into(), Service::Google);
    let draft = Draft {
        repeat: Some(was),
        was: Some(Repeats::Series(series)),
        ..Draft::of(&event)
    };
    (event, draft)
}

fn days(event: &Event, draft: &Draft, times: Times) -> (String, u32) {
    let (repeat, from) = planned(event, draft, times, Service::Google).unwrap();
    let Ends::After(count) = repeat.ends else {
        panic!("{repeat:?}")
    };
    (from.to_string(), count)
}

#[test]
fn how_many_times_are_those_of_the_whole_or_those_from_here_on() {
    let (event, mut draft) = ten();
    let on = |draft: &mut Draft, on: On, times: u32| {
        draft.repeat = Some(Repeat {
            ends: Ends::After(times),
            ..Repeat::new(1, on)
        });
    };
    // Only its end: ten in all are twelve, or three gone and twelve more.
    on(&mut draft, On::Weeks(set(&[1])), 12);
    assert_eq!(days(&event, &draft, Times::All), ("2026-12-01".into(), 12));
    let more = days(&event, &draft, Times::Following);
    assert_eq!(more, ("2026-12-01".into(), 15));
    // Other days, and the end left as it was: those that are left.
    on(&mut draft, On::Weeks(set(&[3])), 10);
    assert_eq!(days(&event, &draft, Times::All), ("2026-12-01".into(), 10));
    let left = days(&event, &draft, Times::Following);
    assert_eq!(left, ("2026-12-22".into(), 7));
    // Other days and another end: as many as that from here on.
    on(&mut draft, On::Weeks(set(&[3])), 5);
    let new = days(&event, &draft, Times::Following);
    assert_eq!(new, ("2026-12-22".into(), 5));
}

#[test]
fn what_is_asked_for_is_the_least_that_does_it() {
    let (event, mut draft) = ten();
    let whole = Event {
        start: When::Day(day("2026-12-01")),
        end: When::Day(day("2026-12-02")),
        original: None,
        ..event.clone()
    };
    let now = draft.was.clone().unwrap();
    let plan = |draft: &Draft, times, now: &Repeats| {
        super::plan(
            (&event, draft, times),
            (&event, &whole),
            now,
            chrono_tz::UTC,
            Service::Google,
        )
    };
    // No more after this one: the series ends, and what was before stays.
    draft.repeat = None;
    let after = When::Day(day("2026-12-23"));
    let stopped = plan(&draft, Times::Following, &now).unwrap();
    assert_eq!(stopped.anew, Anew::EndsBefore(after));
    // With another title, this one is an event of its own.
    let mut renamed = draft.clone();
    renamed.title = "Last plans".into();
    let stopped = plan(&renamed, Times::Following, &now).unwrap();
    assert_eq!(stopped.anew, Anew::New(None));
    assert!(is_split(&event, &renamed) && !is_split(&event, &draft));
    assert_eq!(stopped.times.0, event.start);
    // Only its end: the series stays the same one.
    let was = match &now {
        Repeats::Series(series) => series.repeat.clone().unwrap(),
        Repeats::Once => unreachable!(),
    };
    let endless = Repeat {
        ends: Ends::Never,
        ..was
    };
    draft.repeat = Some(endless.clone());
    let whole_of = Anew::Whole(Some(endless));
    assert_eq!(plan(&draft, Times::All, &now).unwrap().anew, whole_of);
    // Thursdays: from the first of them after the day each counts from.
    let thursdays = Repeat::new(1, On::Weeks(set(&[3])));
    draft.repeat = Some(thursdays.clone());
    let all = plan(&draft, Times::All, &now).unwrap();
    assert_eq!(all.anew, Anew::Whole(Some(thursdays.clone())));
    assert_eq!(all.times.0, When::Day(day("2026-12-03")));
    let following = plan(&draft, Times::Following, &now).unwrap();
    assert_eq!(following.anew, Anew::New(Some(thursdays.clone())));
    assert!(is_split(&event, &draft));
    assert_eq!(following.times.0, When::Day(day("2026-12-24")));
    // Changed elsewhere since: what the user saw is not what would be changed.
    let first = When::Day(day("2026-12-01"));
    let other = |repeat| {
        Repeats::Series(Series::new(
            Some(repeat),
            first,
            "other".into(),
            Service::Google,
        ))
    };
    let elsewhere = other(Repeat::new(3, On::Weeks(set(&[1]))));
    assert!(
        plan(&draft, Times::All, &elsewhere)
            .unwrap_err()
            .is::<Changed>()
    );
    assert!(
        plan(&draft, Times::Following, &elsewhere)
            .unwrap_err()
            .is::<Changed>()
    );
}
