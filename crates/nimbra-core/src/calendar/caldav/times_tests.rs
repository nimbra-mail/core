use super::*;

fn event(lines: &str) -> Component {
    let text = format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\n{lines}\nEND:VEVENT\nEND:VCALENDAR\n");
    Component::parse(&text).unwrap().inside.remove(0)
}

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

/// The starts of `lines` in ten years, as its own clock shows them.
fn all(lines: &str) -> Vec<String> {
    let times = Times::of(&event(lines), &Zones::default()).unwrap();
    let found = times.between(at("1997-01-01T00:00:00Z"), at("2007-01-01T00:00:00Z"));
    let show = |when: &When| match when {
        When::Day(day) => day.to_string(),
        When::At(_) => times.clock(*when).format("%Y-%m-%d %H:%M").to_string(),
    };
    found.iter().map(show).collect()
}

/// The days alone, for `rule` from Tuesday, September 2, 1997 at 9 in New York: the examples of RFC 5545.
fn days(rule: &str) -> Vec<String> {
    let lines = format!("DTSTART;TZID=America/New_York:19970902T090000\nRRULE:{rule}");
    let found = all(&lines).into_iter();
    found
        .map(|at| {
            let day = at.strip_suffix(" 09:00").expect("at 9, all year");
            day.to_string()
        })
        .collect()
}

#[test]
fn the_rules_of_the_standard_are_on_its_days() {
    for (rule, count, first) in [
        ("FREQ=DAILY;COUNT=10", 10, "09-02 09-03 09-04"),
        ("FREQ=DAILY;UNTIL=19971224T000000Z", 113, "09-02 09-03"),
        (
            "FREQ=DAILY;INTERVAL=10;COUNT=5",
            5,
            "09-02 09-12 09-22 10-02 10-12",
        ),
        ("FREQ=WEEKLY;COUNT=10", 10, "09-02 09-09 09-16"),
        (
            "FREQ=WEEKLY;INTERVAL=2;UNTIL=19971224T000000Z;WKST=SU;BYDAY=MO,WE,FR",
            25,
            "09-02 09-03 09-05 09-15",
        ),
        (
            "FREQ=WEEKLY;INTERVAL=2;COUNT=8;WKST=SU;BYDAY=TU,TH",
            8,
            "09-02 09-04 09-16 09-18 09-30",
        ),
        (
            "FREQ=MONTHLY;COUNT=10;BYDAY=1FR",
            11,
            "09-02 09-05 10-03 11-07",
        ),
        (
            "FREQ=MONTHLY;INTERVAL=2;COUNT=10;BYDAY=1SU,-1SU",
            11,
            "09-02 09-07 09-28 11-02 11-30",
        ),
        (
            "FREQ=MONTHLY;BYMONTHDAY=-3;COUNT=6",
            7,
            "09-02 09-28 10-29 11-28",
        ),
        (
            "FREQ=MONTHLY;COUNT=10;BYMONTHDAY=2,15",
            10,
            "09-02 09-15 10-02 10-15",
        ),
        (
            "FREQ=MONTHLY;COUNT=3;BYDAY=TU,WE,TH;BYSETPOS=3",
            4,
            "09-02 09-04 10-07 11-06",
        ),
        (
            "FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-2;COUNT=3",
            4,
            "09-02 09-29 10-30",
        ),
        ("FREQ=YEARLY;BYDAY=20MO;COUNT=2", 3, "09-02 05-18 05-17"),
        (
            "FREQ=YEARLY;BYWEEKNO=20;BYDAY=MO;COUNT=2",
            3,
            "09-02 05-11 05-17",
        ),
        (
            "FREQ=YEARLY;COUNT=4;BYYEARDAY=1,100",
            5,
            "09-02 01-01 04-10 01-01",
        ),
        (
            "FREQ=YEARLY;COUNT=3;BYMONTH=6,7",
            4,
            "09-02 06-02 07-02 06-02",
        ),
        (
            "FREQ=MONTHLY;BYDAY=FR;BYMONTHDAY=13;COUNT=3",
            4,
            "09-02 02-13 03-13 11-13",
        ),
    ] {
        let found = days(rule);
        assert_eq!(found.len(), count, "{rule} {found:?}");
        for (found, day) in found.iter().zip(first.split(' ')) {
            assert_eq!(&found[5..], day, "{rule}");
        }
    }
}

#[test]
fn a_rule_can_say_its_hours() {
    let start = "DTSTART;TZID=America/New_York:19970902T090000\nRRULE:";
    let found = all(&format!(
        "{start}FREQ=HOURLY;INTERVAL=3;UNTIL=19970902T170000Z"
    ));
    assert_eq!(found, ["1997-09-02 09:00", "1997-09-02 12:00"]);
    let found = all(&format!(
        "{start}FREQ=DAILY;BYHOUR=9,10;BYMINUTE=0,20;COUNT=4"
    ));
    let hours: Vec<&str> = found.iter().map(|at| &at[11..]).collect();
    assert_eq!(hours, ["09:00", "09:20", "10:00", "10:20"]);
}

#[test]
fn dates_are_added_and_left_out() {
    let found = all("DTSTART;VALUE=DATE:19970902\nRRULE:FREQ=DAILY;COUNT=4\n\
         EXDATE;VALUE=DATE:19970903,19970904\nRDATE;VALUE=DATE:19971001");
    assert_eq!(found, ["1997-09-02", "1997-09-05", "1997-10-01"]);
    // Named by its day alone, it is out all the same.
    let found = all(
        "DTSTART;TZID=Europe/Paris:19970902T003000\nRRULE:FREQ=DAILY;COUNT=2\n\
         EXDATE;VALUE=DATE:19970903",
    );
    assert_eq!(found, ["1997-09-02 00:30"]);
}

#[test]
fn an_old_series_is_the_same_wherever_it_is_read_from() {
    let lines =
        "DTSTART;TZID=Europe/Paris:20010105T100000\nRRULE:FREQ=WEEKLY;INTERVAL=3;BYDAY=MO,FR";
    let times = Times::of(&event(lines), &Zones::default()).unwrap();
    let (from, to) = (at("2026-12-01T00:00:00Z"), at("2027-02-01T00:00:00Z"));
    let whole = times.between(at("2001-01-01T00:00:00Z"), to);
    let late: Vec<When> = whole.into_iter().filter(|at| at.moment() >= from).collect();
    assert_eq!(times.between(from, to), late);
    assert!(late.len() >= 5);
}

#[test]
fn a_rule_that_never_comes_or_never_stops_is_given_up() {
    for rule in [
        "FREQ=YEARLY;BYMONTH=2;BYMONTHDAY=30",
        "FREQ=SECONDLY",
        "FREQ=DAILY;INTERVAL=9223372036854775807",
        "FREQ=DAILY;COUNT=9223372036854775807",
        "FREQ=WEEKLY;BYDAY=XX",
        "FREQ=DAILY;UNTIL=never",
    ] {
        let found = days_or_none(rule);
        assert!((1..=MOST_TIMES).contains(&found), "{rule} {found}");
    }
}

fn days_or_none(rule: &str) -> usize {
    all(&format!("DTSTART:19970902T090000Z\nRRULE:{rule}")).len()
}

#[test]
fn a_zone_is_known_by_the_names_apps_give_it() {
    let zones = Zones::default();
    let paris = Some(Tz::Europe__Paris);
    for name in [
        "Europe/Paris",
        "/mozilla.org/20050126_1/Europe/Paris",
        "/freeassociation.sourceforge.net/Europe/Paris",
    ] {
        assert_eq!(zones.named(name), paris, "{name}");
    }
    assert!(zones.named("Romance Standard Time").is_some());
    assert_eq!(zones.named("My own zone"), None);
}

#[test]
fn a_zone_only_the_file_knows_keeps_the_clock_it_describes() {
    let text = "BEGIN:VCALENDAR\nBEGIN:VTIMEZONE\nTZID:Office\n\
        BEGIN:STANDARD\nDTSTART:16010101T030000\nTZOFFSETFROM:-0400\nTZOFFSETTO:-0500\nEND:STANDARD\n\
        BEGIN:DAYLIGHT\nDTSTART:16010311T020000\nTZOFFSETFROM:-0500\nTZOFFSETTO:-0400\nEND:DAYLIGHT\n\
        END:VTIMEZONE\nEND:VCALENDAR\n";
    let zones = Zones::of(&Component::parse(text).unwrap());
    let line = Line::new("DTSTART", "20260715T100000").with("TZID", "Office");
    let noon = When::At(at("2026-07-15T14:00:00Z"));
    assert_eq!(zones.when(&line), Some(noon));
}

#[test]
fn a_time_is_written_on_its_clock_and_read_back() {
    let zones = Zones::default();
    for (zone, moment) in [
        (Tz::Europe__Paris, "2026-07-15T14:00:00Z"),
        // Both times the clock shows 2:30 that night.
        (Tz::Europe__Paris, "2026-10-25T00:30:00Z"),
        (Tz::Europe__Paris, "2026-10-25T01:30:00Z"),
        (Tz::UTC, "2026-07-15T14:00:00Z"),
    ] {
        let when = When::At(at(moment));
        assert_eq!(
            zones.when(&line("DTSTART", when, zone)),
            Some(when),
            "{moment}"
        );
    }
}

#[test]
fn a_zone_is_described_with_its_clock_changes() {
    let paris = described(Tz::Europe__Paris, 2026);
    let rules: Vec<String> = paris.inside.iter().map(|part| part.said("RRULE")).collect();
    assert_eq!(
        rules,
        [
            "FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU",
            "FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU"
        ]
    );
    assert_eq!(paris.inside[0].said("DTSTART"), "20260329T020000");
    assert_eq!(paris.inside[0].said("TZOFFSETTO"), "+0200");
    let new_york = described(Tz::America__New_York, 2026);
    assert_eq!(
        new_york.inside[0].said("RRULE"),
        "FREQ=YEARLY;BYMONTH=3;BYDAY=2SU"
    );
    let tokyo = described(Tz::Asia__Tokyo, 2026);
    assert_eq!(tokyo.inside.len(), 1);
    assert_eq!(tokyo.inside[0].said("TZOFFSETTO"), "+0900");
    // Morocco's follow the moon.
    assert!(described(Tz::Africa__Casablanca, 2026).inside.len() > 6);
}

#[test]
fn how_long_is_read_with_its_sign() {
    for (text, minutes) in [
        ("-PT15M", -15),
        ("P1DT1H", 1500),
        ("PT0S", 0),
        ("-P1W", -10080),
    ] {
        assert_eq!(duration(text), Some(Duration::minutes(minutes)), "{text}");
    }
    for text in ["", "P", "PT", "15M", "PT5", "PTM", "P99999999999999999999D"] {
        assert_eq!(duration(text), None, "{text}");
    }
}

#[test]
fn an_event_lasts_as_it_says_or_a_day() {
    let span = |lines: &str| span(&event(lines), &Zones::default());
    let hours = |lines: &str| span(lines).map(|span| length(span).num_minutes());
    assert_eq!(hours("DTSTART:20261222T090000Z\nDURATION:PT45M"), Some(45));
    assert_eq!(hours("DTSTART:20261222T090000Z"), Some(0));
    assert_eq!(hours("DTSTART;VALUE=DATE:20261222"), Some(1440));
    assert_eq!(
        hours("DTSTART;VALUE=DATE:20261222\nDTEND;VALUE=DATE:20261222"),
        Some(1440)
    );
    assert_eq!(
        hours("DTSTART:20261222T090000Z\nDTEND:20261221T090000Z"),
        None
    );
}

#[test]
fn whole_days_are_written_with_the_day_after_the_last() {
    // The clocks change over the first ones in Europe, and over the others in America.
    for (first, after) in [("20270327", "20270329"), ("20271106", "20271108")] {
        let day = |text| When::Day(NaiveDate::parse_from_str(text, "%Y%m%d").unwrap());
        for zone in [chrono_tz::Europe::Paris, chrono_tz::America::New_York] {
            for (name, text) in [("DTSTART", first), ("DTEND", after)] {
                let line = line(name, day(text), zone);
                assert!(line.is("VALUE", "DATE") && line.param("TZID").is_none());
                assert_eq!(line.value, text);
            }
        }
    }
}

#[test]
fn an_hour_that_repeats_has_each_of_its_minutes() {
    let clocks = |rule: &str| {
        let found = all(&format!("DTSTART:19970902T093000Z\nRRULE:{rule}"));
        let hours = found
            .iter()
            .map(|at| at.split(' ').nth(1).unwrap().to_string());
        hours.collect::<Vec<_>>().join(" ")
    };
    for (rule, expected) in [
        (
            "FREQ=HOURLY;BYMINUTE=0,30;COUNT=4",
            "09:30 10:00 10:30 11:00",
        ),
        (
            "FREQ=HOURLY;BYMINUTE=0,30;UNTIL=19970902T100000Z",
            "09:30 10:00",
        ),
        ("FREQ=HOURLY;INTERVAL=2;COUNT=3", "09:30 11:30 13:30"),
        (
            "FREQ=MINUTELY;INTERVAL=15;BYHOUR=9,11;COUNT=4",
            "09:30 09:45 11:00 11:15",
        ),
        ("FREQ=SECONDLY;BYSECOND=0;COUNT=3", "09:30 09:31 09:32"),
    ] {
        assert_eq!(clocks(rule), expected, "{rule}");
    }
}

#[test]
fn a_rule_made_to_never_end_is_given_up_soon() {
    let many: String = (0..60)
        .cycle()
        .take(9_000)
        .map(|n| format!("{n},"))
        .collect();
    let start = std::time::Instant::now();
    for rule in [
        format!("FREQ=YEARLY;BYDAY=MO,TU;BYHOUR={many};BYMINUTE={many};BYSECOND={many}"),
        format!("FREQ=YEARLY;BYMINUTE={many};BYHOUR={many};BYSETPOS=999999;COUNT=9"),
        "FREQ=YEARLY;BYMONTH=2;BYMONTHDAY=30;COUNT=9".into(),
        "FREQ=SECONDLY;BYMONTH=2;BYMONTHDAY=30;COUNT=9".into(),
    ] {
        let event = event(&format!("DTSTART:19970902T093000Z\nRRULE:{rule}"));
        let times = Times::of(&event, &Zones::default()).unwrap();
        assert_eq!(times.every(), None, "{rule:.60}");
    }
    assert!(start.elapsed() < std::time::Duration::from_secs(20));
}
