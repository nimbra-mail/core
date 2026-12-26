//! Changing a series as a whole or from one of its times on: the rule first, then what each
//! provider is asked, and what is left when only half of it could be done.

use std::sync::{Arc, Mutex};

use chrono_tz::Europe::Paris;
use serde_json::json;

use super::*;
use crate::calendar::api::for_tests;
use crate::calendar::{Guest, Provider, google::Google, microsoft::Microsoft, zoho::Zoho};
use crate::fetching::serve::{Asked, Reply, Server};

/// A request of this method gets this status.
type Refusal = (&'static str, u16);

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

/// `at` on a clock in Paris.
fn at(at: &str) -> When {
    When::At(moment(at, Paris))
}

fn is(error: anyhow::Error, refused: Refused) -> bool {
    error.downcast_ref() == Some(&refused)
}

/// `rule` once its time `from` is moved `to`, for a series that starts at `first`.
fn moved(rule: &str, first: &str, from: &str, to: &str) -> Result<String> {
    let hour = Duration::hours(1);
    let times = |start: &str| match at(start) {
        When::At(start) => (When::At(start), When::At(start + hour)),
        day => (day, day),
    };
    let shift = Shift::between(times(from), times(to), Paris)?;
    let rule = Rule::parse(rule)?.moved(at(first), at(from), &shift)?;
    Ok(rule.to_string())
}

#[test]
fn a_rule_moves_with_its_day_when_that_is_exact() {
    let tuesday = ("2026-12-01 10:00", "2026-12-22 10:00");
    let to = |rule: &str, to: &str| moved(rule, tuesday.0, tuesday.1, to);
    for (rule, day, is) in [
        (
            "FREQ=WEEKLY;BYDAY=TU",
            "2026-12-23 10:00",
            "FREQ=WEEKLY;BYDAY=WE",
        ),
        (
            "FREQ=WEEKLY;INTERVAL=2;BYDAY=TU",
            "2026-12-21 09:00",
            "FREQ=WEEKLY;INTERVAL=2;BYDAY=MO",
        ),
        // What it does not say is the day of its first time, which moves.
        ("RRULE:FREQ=WEEKLY", "2026-12-23 10:00", "FREQ=WEEKLY"),
        (
            "FREQ=DAILY;INTERVAL=3",
            "2026-12-23 10:00",
            "FREQ=DAILY;INTERVAL=3",
        ),
        // Another hour of the same day changes no day, whatever the rule.
        (
            "FREQ=MONTHLY;BYDAY=4TU",
            "2026-12-22 15:00",
            "FREQ=MONTHLY;BYDAY=4TU",
        ),
        (
            "FREQ=WEEKLY;BYDAY=TU,TH",
            "2026-12-22 15:00",
            "FREQ=WEEKLY;BYDAY=TU,TH",
        ),
        (
            "FREQ=WEEKLY;BYDAY=TU,TH",
            "2026-12-29 10:00",
            "FREQ=WEEKLY;BYDAY=TU,TH",
        ),
    ] {
        assert_eq!(to(rule, day).unwrap(), is, "{rule}");
    }
    let monthly = |to| {
        moved(
            "FREQ=MONTHLY;BYMONTHDAY=15",
            "2026-10-15 10:00",
            "2026-12-15 10:00",
            to,
        )
    };
    assert_eq!(
        monthly("2026-12-18 10:00").unwrap(),
        "FREQ=MONTHLY;BYMONTHDAY=18"
    );
    let yearly = |to| {
        let rule = "FREQ=YEARLY;BYMONTH=12;BYMONTHDAY=30";
        moved(rule, "2025-12-30 10:00", "2026-12-30 10:00", to)
    };
    assert_eq!(
        yearly("2026-12-31 10:00").unwrap(),
        "FREQ=YEARLY;BYMONTH=12;BYMONTHDAY=31"
    );
    assert!(is(yearly("2027-01-01 10:00").unwrap_err(), Refused::Rule));
    // The 30th is not in every month, and the 15th of one is not in the next.
    for to in ["2026-12-30 10:00", "2027-01-02 10:00"] {
        assert!(is(monthly(to).unwrap_err(), Refused::Rule), "{to}");
    }
}

#[test]
fn a_rule_that_would_be_on_other_days_is_refused() {
    for rule in [
        // The day after the fourth Tuesday is not always the fourth Wednesday.
        "FREQ=MONTHLY;BYDAY=4TU",
        "FREQ=MONTHLY;BYDAY=TU;BYSETPOS=4",
        "FREQ=WEEKLY;BYDAY=TU,TH",
        "FREQ=WEEKLY;BYDAY=WE",
        "FREQ=DAILY;BYDAY=MO,TU,WE,TH,FR",
        "FREQ=MONTHLY;BYMONTHDAY=-10",
        "FREQ=MONTHLY;BYMONTHDAY=1,15",
        "FREQ=YEARLY;BYWEEKNO=52",
        "FREQ=HOURLY",
    ] {
        let to = moved(
            rule,
            "2026-12-01 10:00",
            "2026-12-22 10:00",
            "2026-12-23 10:00",
        );
        assert!(is(to.unwrap_err(), Refused::Rule), "{rule}");
    }
    let hours = moved(
        "FREQ=DAILY;BYHOUR=10",
        "2026-12-01 10:00",
        "2026-12-22 10:00",
        "2026-12-22 11:00",
    );
    assert!(is(hours.unwrap_err(), Refused::Rule));
    for bad in [
        "",
        "INTERVAL=1",
        "FREQ=DAILY;COUNT",
        "FREQ=DAILY;COUNT=1;COUNT=2",
    ] {
        assert!(Rule::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn the_end_of_a_rule_moves_with_its_times_and_their_hour_stays_all_year() {
    // Over the clocks' change in March, noon is noon.
    let rule = moved(
        "FREQ=WEEKLY;UNTIL=20270601T075959Z;BYDAY=TU",
        "2026-12-01 10:00",
        "2026-12-22 10:00",
        "2026-12-23 12:00",
    );
    assert_eq!(rule.unwrap(), "FREQ=WEEKLY;UNTIL=20270602T095959Z;BYDAY=WE");
    let start = at("2026-12-22 10:00");
    let hour = |when: When| match when {
        When::At(at) => When::At(at + Duration::hours(1)),
        day => day,
    };
    // Moved in winter, seen from a time of it in summer.
    let to = at("2026-12-22 12:00");
    let shift = Shift::between((start, hour(start)), (to, hour(to)), Paris).unwrap();
    assert_eq!(
        shift.times(at("2026-07-07 10:00")).unwrap().0,
        at("2026-07-07 12:00")
    );
    // At an hour the clocks skip, there is none to give.
    let to = at("2026-12-22 02:30");
    let shift = Shift::between((start, hour(start)), (to, hour(to)), Paris).unwrap();
    assert!(shift.times(at("2027-03-28 10:00")).is_err());
    // Hours do not become whole days.
    let whole = (When::Day(day("2026-12-22")), When::Day(day("2026-12-23")));
    assert!(Shift::between((start, hour(start)), whole, Paris).is_err());
    // An end said as a day, for one with hours, can be read two ways.
    let odd = moved(
        "FREQ=DAILY;UNTIL=20270601",
        "2026-12-01 10:00",
        "2026-12-22 10:00",
        "2026-12-22 11:00",
    );
    assert!(odd.is_err());
}

#[test]
fn a_series_is_cut_before_a_time_and_goes_on_with_those_left() {
    let cut = |rule: &str, first: &str, cut: &str| {
        let rule = Rule::parse(rule).unwrap();
        let from = rule
            .from(at(first), at(cut), Paris)
            .map(|rule| rule.to_string());
        (rule.ended_before(at(cut)).to_string(), from)
    };
    let (old, new) = cut(
        "FREQ=WEEKLY;COUNT=10;BYDAY=TU",
        "2026-12-01 10:00",
        "2026-12-22 10:00",
    );
    assert_eq!(old, "FREQ=WEEKLY;BYDAY=TU;UNTIL=20261222T085959Z");
    assert_eq!(new.unwrap(), "FREQ=WEEKLY;COUNT=7;BYDAY=TU");
    for (rule, first, at, left) in [
        (
            "FREQ=DAILY;INTERVAL=2;COUNT=5",
            "2026-12-01 10:00",
            "2026-12-05 10:00",
            3,
        ),
        (
            "FREQ=WEEKLY;INTERVAL=2;BYDAY=TU,TH;COUNT=9",
            "2026-12-01 10:00",
            "2026-12-17 10:00",
            6,
        ),
        (
            "FREQ=MONTHLY;COUNT=12",
            "2026-10-15 10:00",
            "2027-01-15 10:00",
            9,
        ),
        (
            "FREQ=YEARLY;COUNT=3",
            "2025-12-24 10:00",
            "2027-12-24 10:00",
            1,
        ),
    ] {
        let new = cut(rule, first, at).1.unwrap();
        assert!(new.contains(&format!("COUNT={left}")), "{rule}: {new}");
    }
    // Not one of its times, past its last, or days that are not counted here.
    for (rule, to) in [
        ("FREQ=WEEKLY;COUNT=10;BYDAY=TU", "2026-12-23 10:00"),
        ("FREQ=WEEKLY;COUNT=3;BYDAY=TU", "2026-12-22 10:00"),
        ("FREQ=MONTHLY;COUNT=3;BYDAY=1TU", "2027-01-05 10:00"),
    ] {
        let new = cut(rule, "2026-12-01 10:00", to).1;
        assert!(is(new.unwrap_err(), Refused::Rule), "{rule}");
    }
    let days = Rule::parse("FREQ=DAILY").unwrap();
    let ended = days.ended_before(When::Day(day("2026-12-22")));
    assert_eq!(ended.to_string(), "FREQ=DAILY;UNTIL=20261221");
    assert!(ended.is_over_before(When::Day(day("2026-12-22"))));
    assert!(!ended.is_over_before(When::Day(day("2026-12-21"))));
}

// What the providers are asked.

const LEO: &str = "leo@example.com";

fn asked_to_change(server: &Server) -> Vec<Asked> {
    let mut log = server.log();
    log.retain(|asked| asked.method != "GET");
    log
}

fn two_hours_later(event: &Event) -> Draft {
    let later = |when: When| match when {
        When::At(at) => When::At(at + Duration::hours(2)),
        day => day,
    };
    Draft {
        start: later(event.start),
        end: later(event.end),
        ..Draft::of(event)
    }
}

fn renamed(event: &Event) -> Draft {
    Draft {
        title: "Plans".into(),
        ..Draft::of(event)
    }
}

/// Google's side of a weekly meeting on Tuesdays at ten in Paris, since December 1.
#[derive(Clone)]
struct AtGoogle {
    rule: &'static str,
    /// Its times changed one by one.
    alone: Vec<Value>,
    /// What each request that changes something gets, in order; then all goes well.
    fails: Arc<Mutex<Vec<(&'static str, u16)>>>,
    /// The change is made though its answer is an error.
    is_made: bool,
    guests: bool,
    whole: Arc<Mutex<Value>>,
}

const EVENTS: &str = "/calendar/v3/calendars/ana%40example.com/events";

fn google_time(day: &str) -> Value {
    let time = |hour: u32| {
        let at = format!("{day}T{hour}:00:00+01:00");
        json!({"dateTime": at, "timeZone": "Europe/Paris"})
    };
    json!({"start": time(10), "end": time(11)})
}

impl AtGoogle {
    fn new(rule: &'static str) -> Self {
        AtGoogle {
            rule,
            alone: Vec::new(),
            fails: Arc::default(),
            is_made: false,
            guests: true,
            whole: Arc::default(),
        }
    }

    fn item(&self, id: &str, day: &str) -> Value {
        let mut item = google_time(day);
        item["id"] = json!(id);
        item["etag"] = json!("\"7\"");
        item["iCalUID"] = json!("s1@google.com");
        item["summary"] = json!("Roadmap");
        item["colorId"] = json!("5");
        item["description"] = json!("<p>Bring <b>notes</b></p>");
        item["organizer"] = json!({"email": "ana@example.com", "self": true});
        if self.guests {
            item["attendees"] = json!([
                {"email": "ana@example.com", "self": true, "responseStatus": "accepted"},
                {"email": LEO, "responseStatus": "accepted"},
            ]);
        }
        item
    }

    fn time(&self) -> Value {
        let mut item = self.item("s1_20261222T090000Z", "2026-12-22");
        item["recurringEventId"] = json!("s1");
        item["originalStartTime"] = item["start"].clone();
        item
    }

    fn event(&self) -> Event {
        google().read("ana@example.com", &self.time()).unwrap()
    }

    fn serve(&self) -> Server {
        let server = Server::start(&["www.googleapis.com"]);
        let mut whole = self.item("s1", "2026-12-01");
        whole["recurrence"] = json!([format!("RRULE:{}", self.rule)]);
        *self.whole.lock().unwrap() = whole;
        let (this, new) = (self.clone(), Mutex::new(None::<Value>));
        server.handle(move |asked| {
            let path = asked.path.split('?').next().unwrap();
            let id = path.strip_prefix(EVENTS)?.trim_start_matches('/');
            if asked.method == "GET" {
                return Some(match id {
                    "" => Reply::json(200, &json!({"items": this.alone})),
                    "s1" => Reply::json(200, &this.whole.lock().unwrap()),
                    "s1_20261222T090000Z" => Reply::json(200, &this.time()),
                    _ => match &*new.lock().unwrap() {
                        Some(new) => Reply::json(200, new),
                        None => Reply::status(404),
                    },
                });
            }
            let mut fails = this.fails.lock().unwrap();
            let fails_now = fails
                .first()
                .is_some_and(|(method, _)| *method == asked.method);
            let status = fails_now.then(|| fails.remove(0).1);
            if status.is_none() || this.is_made {
                match asked.method.as_str() {
                    "POST" => *new.lock().unwrap() = Some(asked.json()),
                    "PATCH" => {
                        let mut whole = this.whole.lock().unwrap();
                        for (name, value) in asked.json().as_object().unwrap() {
                            whole[name.as_str()] = value.clone();
                        }
                        whole["etag"] = json!("\"8\"");
                    }
                    _ => {}
                }
            }
            Some(match status {
                Some(status) => Reply::status(status),
                None if asked.method == "DELETE" => Reply::ok(""),
                None => Reply::json(200, &asked.json()),
            })
        });
        server
    }

    fn failing(self, fails: &[(&'static str, u16)]) -> Self {
        *self.fails.lock().unwrap() = fails.to_vec();
        self
    }
}

fn google() -> Google {
    Google(for_tests(Service::Google))
}

#[test]
fn all_of_a_series_at_google_is_changed_in_one_request() {
    let there = AtGoogle::new("FREQ=WEEKLY;BYDAY=TU");
    let server = there.serve();
    let event = there.event();
    google()
        .update(&event, &renamed(&event), Times::All)
        .unwrap();
    let asked = asked_to_change(&server);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].method, "PATCH");
    assert!(asked[0].path.starts_with(&format!("{EVENTS}/s1?")));
    assert!(asked[0].path.contains("sendUpdates=all"));
    assert_eq!(asked[0].header("if-match"), Some("\"7\""));
    assert_eq!(asked[0].json(), json!({"summary": "Plans"}));
}

#[test]
fn a_color_for_all_of_a_series_at_google_tells_nobody() {
    let there = AtGoogle::new("FREQ=WEEKLY;BYDAY=TU");
    let server = there.serve();
    let event = there.event();
    let mut draft = Draft::of(&event);
    draft.color = Some(0x33b679);
    let green = google().update(&event, &draft, Times::All).unwrap();
    assert_eq!(green.color, draft.color);
    let asked = asked_to_change(&server);
    assert_eq!(asked.len(), 1);
    assert!(asked[0].path.starts_with(&format!("{EVENTS}/s1?")));
    assert!(asked[0].path.contains("sendUpdates=none"));
    assert_eq!(asked[0].json(), json!({"colorId": "2"}));
}

/// `event` without its guest, available and private.
fn free_and_private(event: &Event) -> Draft {
    Draft {
        free: true,
        marked_private: true,
        agreed: usize::MAX,
        ..Draft::of(event)
    }
}

#[test]
fn a_whole_series_is_made_available_and_private_without_telling_anyone() {
    let there = AtGoogle::new("FREQ=WEEKLY;BYDAY=TU");
    let server = there.serve();
    let event = there.event();
    let draft = free_and_private(&event);
    let made = google().update(&event, &draft, Times::All).unwrap();
    assert!(made.free && made.marked_private);
    let asked = asked_to_change(&server);
    assert_eq!(asked.len(), 1);
    assert!(asked[0].path.starts_with(&format!("{EVENTS}/s1?")));
    assert!(asked[0].path.contains("sendUpdates=none"));
    let body = json!({"transparency": "transparent", "visibility": "private"});
    assert_eq!(asked[0].json(), body);

    let (server, event) = at_microsoft(no_end(), &[]);
    let draft = free_and_private(&event);
    let made = microsoft().update(&event, &draft, Times::All).unwrap();
    assert!(made.free && made.marked_private);
    let asked = asked_to_change(&server);
    assert!(asked.len() == 1 && asked[0].path.ends_with("/events/s1"));
    let body = json!({"showAs": "free", "sensitivity": "private"});
    assert_eq!(asked[0].json(), body);

    let (server, event) = at_zoho(&[]);
    let draft = free_and_private(&event);
    let made = zoho().update(&event, &draft, Times::All).unwrap();
    assert!(made.free && made.marked_private);
    let body = json!({"uid": "s1@zoho.com", "etag": 7,
        "transparency": 1, "isprivate": true});
    assert_eq!(eventdata(&asked_to_change(&server)[0]), body);
}

#[test]
fn all_of_a_series_at_google_moves_from_its_first_time_with_its_rule() {
    let there = AtGoogle::new("FREQ=WEEKLY;BYDAY=TU");
    let server = there.serve();
    let event = there.event();
    let mut draft = two_hours_later(&event);
    (draft.start, draft.end) = (at("2026-12-23 12:00"), at("2026-12-23 13:30"));
    google().update(&event, &draft, Times::All).unwrap();
    let sent = asked_to_change(&server)[0].json();
    assert_eq!(sent["recurrence"], json!(["RRULE:FREQ=WEEKLY;BYDAY=WE"]));
    let time = |name: &str| {
        let at = sent[name]["dateTime"].as_str().unwrap();
        When::At(chrono::DateTime::parse_from_rfc3339(at).unwrap().to_utc())
    };
    assert_eq!(time("start"), at("2026-12-02 12:00"));
    assert_eq!(time("end"), at("2026-12-02 13:30"));
    assert_eq!(sent["start"]["timeZone"], "Europe/Paris");
    assert!(sent.get("attendees").is_none());
}

#[test]
fn this_one_and_the_following_at_google_makes_the_new_series_then_ends_the_old_one() {
    let there = AtGoogle::new("FREQ=WEEKLY;COUNT=10;BYDAY=TU");
    let server = there.serve();
    let event = there.event();
    google()
        .update(&event, &two_hours_later(&event), Times::Following)
        .unwrap();
    let asked = asked_to_change(&server);
    let methods: Vec<&str> = asked.iter().map(|asked| asked.method.as_str()).collect();
    assert_eq!(methods, ["POST", "PATCH"]);
    let new = asked[0].json();
    assert_eq!(
        new["recurrence"],
        json!(["RRULE:FREQ=WEEKLY;COUNT=7;BYDAY=TU"])
    );
    // All the old one has, and everyone asked again as the hour is another.
    assert_eq!(new["summary"], "Roadmap");
    assert_eq!(new["colorId"], "5");
    assert_eq!(new["description"], "<p>Bring <b>notes</b></p>");
    assert_eq!(new["attendees"][0]["responseStatus"], "accepted");
    assert_eq!(new["attendees"][1]["responseStatus"], "needsAction");
    assert_eq!(new["id"].as_str().unwrap().len(), 32);
    let start = new["start"]["dateTime"].as_str().unwrap();
    let start = chrono::DateTime::parse_from_rfc3339(start)
        .unwrap()
        .to_utc();
    assert_eq!(When::At(start), at("2026-12-22 12:00"));
    let old = asked[1].json();
    assert_eq!(
        old,
        json!({"recurrence": ["RRULE:FREQ=WEEKLY;BYDAY=TU;UNTIL=20261222T085959Z"]})
    );
    assert_eq!(asked[1].header("if-match"), Some("\"7\""));
    for asked in &asked {
        assert!(asked.path.contains("sendUpdates=all"));
    }
}

#[test]
fn times_changed_alone_are_not_lost_without_the_user_knowing() {
    let mut there = AtGoogle::new("FREQ=WEEKLY;BYDAY=TU");
    let alone = |day: &str| {
        let original = google_time(day)["start"].clone();
        json!({"id": day, "recurringEventId": "s1", "status": "cancelled",
            "originalStartTime": original})
    };
    there.alone = vec![
        alone("2026-12-08"),
        alone("2026-12-29"),
        json!({"id": "s1", "recurrence": ["RRULE:FREQ=WEEKLY"]}),
    ];
    let server = there.serve();
    let event = there.event();
    let known = google().changed_alone(&event).unwrap().unwrap();
    assert_eq!(known, [at("2026-12-08 10:00"), at("2026-12-29 10:00")]);
    let asked = &server.asked()[0];
    assert!(asked.contains("iCalUID=s1%40google.com") && asked.contains("showDeleted=true"));
    let mut draft = two_hours_later(&event);
    for (times, lost) in [(Times::All, 2), (Times::Following, 1)] {
        draft.agreed = lost - 1;
        let refused = google().update(&event, &draft, times).unwrap_err();
        assert_eq!(refused.downcast_ref(), Some(&Loses(Some(lost))));
        assert!(asked_to_change(&server).is_empty());
    }
    // At the same hours, each keeps what is its own.
    google()
        .update(&event, &renamed(&event), Times::All)
        .unwrap();
    assert_eq!(asked_to_change(&server).len(), 1);
}

#[test]
fn a_new_series_google_refuses_leaves_all_as_it_was() {
    for status in [400, 403, 429] {
        let there = AtGoogle::new("FREQ=WEEKLY").failing(&[("POST", status)]);
        let server = there.serve();
        let event = there.event();
        let refused = google().update(&event, &renamed(&event), Times::Following);
        assert!(!refused.unwrap_err().is::<HalfDone>());
        assert_eq!(asked_to_change(&server).len(), 1, "{status}");
    }
}

#[test]
fn a_new_series_whose_answer_got_lost_is_made_once_at_google() {
    let there = AtGoogle {
        is_made: true,
        ..AtGoogle::new("FREQ=WEEKLY").failing(&[("POST", 502), ("POST", 409)])
    };
    let server = there.serve();
    let event = there.event();
    google()
        .update(&event, &renamed(&event), Times::Following)
        .unwrap();
    let asked = asked_to_change(&server);
    let methods: Vec<&str> = asked.iter().map(|asked| asked.method.as_str()).collect();
    assert_eq!(methods, ["POST", "POST", "PATCH"]);
    assert_eq!(asked[0].json()["id"], asked[1].json()["id"]);
    // Nobody knows whether it was made: the old one goes on, and that is said.
    let there = AtGoogle::new("FREQ=WEEKLY").failing(&[("POST", 502), ("POST", 502)]);
    let server = there.serve();
    let unsure = google().update(&event, &renamed(&event), Times::Following);
    assert_eq!(unsure.unwrap_err().downcast_ref(), Some(&HalfDone::Both));
    assert_eq!(asked_to_change(&server).len(), 2);
}

#[test]
fn when_the_old_series_cannot_be_ended_the_new_one_goes_or_both_are_said() {
    let cases: [(&[Refusal], bool, Option<HalfDone>); 5] = [
        // Refused: the new one is deleted. Its guests heard of it.
        (&[("PATCH", 412)], true, Some(HalfDone::TakenBack)),
        (&[("PATCH", 412)], false, None),
        // It could not be deleted.
        (
            &[("PATCH", 403), ("DELETE", 403)],
            true,
            Some(HalfDone::Both),
        ),
        (&[("PATCH", 400)], true, Some(HalfDone::TakenBack)),
        // Lost, and lost again: it may have ended, so the new one stays.
        (
            &[("PATCH", 502), ("PATCH", 502)],
            true,
            Some(HalfDone::Both),
        ),
    ];
    for (fails, guests, left) in cases {
        let there = AtGoogle {
            guests,
            ..AtGoogle::new("FREQ=WEEKLY").failing(fails)
        };
        let server = there.serve();
        let event = there.event();
        let error = google()
            .update(&event, &renamed(&event), Times::Following)
            .unwrap_err();
        assert_eq!(error.downcast_ref(), left.as_ref(), "{fails:?}");
        assert!(left.is_some() || error.is::<Changed>());
        let asked = asked_to_change(&server);
        let is_deleted = asked.iter().any(|asked| asked.method == "DELETE");
        assert_eq!(is_deleted, fails.len() == 1 || fails[1].0 == "DELETE");
        // Never the old one.
        let key = asked[0].json()["id"].as_str().unwrap().to_string();
        let mut deleted = asked.iter().filter(|asked| asked.method == "DELETE");
        assert!(deleted.all(|asked| asked.path.contains(&key)));
    }
}

#[test]
fn an_end_whose_answer_got_lost_is_read_before_it_is_asked_again() {
    for (is_made, times) in [(true, 1), (false, 2)] {
        let there = AtGoogle {
            is_made,
            ..AtGoogle::new("FREQ=WEEKLY").failing(&[("PATCH", 502)])
        };
        let server = there.serve();
        let event = there.event();
        google()
            .update(&event, &renamed(&event), Times::Following)
            .unwrap();
        let asked = asked_to_change(&server);
        let ends = asked.iter().filter(|asked| asked.method == "PATCH").count();
        assert_eq!(ends, times);
        assert!(asked.iter().all(|asked| asked.method != "DELETE"));
    }
}

#[test]
fn a_series_changed_elsewhere_or_with_others_in_it_is_left_alone() {
    let there = AtGoogle::new("FREQ=WEEKLY");
    let server = there.serve();
    let event = there.event();
    // The time was renamed since the user saw it.
    let mut before = event.clone();
    before.title = "Old name".into();
    for times in [Times::Following, Times::All] {
        let refused = google().update(&before, &renamed(&before), times);
        assert!(refused.unwrap_err().is::<Changed>());
    }
    // Someone is in the series who is not on this time of it.
    let zoe = json!({"email": "zoe@example.com"});
    let mut whole = there.whole.lock().unwrap().clone();
    whole["attendees"].as_array_mut().unwrap().push(zoe);
    *there.whole.lock().unwrap() = whole.clone();
    for times in [Times::Following, Times::All] {
        let refused = google().update(&event, &renamed(&event), times);
        assert!(is(refused.unwrap_err(), Refused::Guests));
    }
    // Google leaves guests out.
    whole["attendeesOmitted"] = json!(true);
    *there.whole.lock().unwrap() = whole;
    let refused = google().update(&event, &renamed(&event), Times::All);
    assert!(refused.unwrap_err().is::<NotAllowed>());
    assert!(asked_to_change(&server).is_empty());
}

#[test]
fn from_its_first_time_on_is_all_of_it() {
    let there = AtGoogle::new("FREQ=WEEKLY");
    let server = there.serve();
    let whole = there.item("s1", "2026-12-22");
    *there.whole.lock().unwrap() = whole;
    let event = there.event();
    google()
        .update(&event, &renamed(&event), Times::Following)
        .unwrap();
    google().delete(&event, Times::Following).unwrap();
    let asked = asked_to_change(&server);
    let methods: Vec<&str> = asked.iter().map(|asked| asked.method.as_str()).collect();
    assert_eq!(methods, ["PATCH", "DELETE"]);
    assert!(
        asked
            .iter()
            .all(|asked| asked.path.starts_with(&format!("{EVENTS}/s1?")))
    );
}

#[test]
fn deleting_the_following_at_google_ends_the_series() {
    let there = AtGoogle::new("FREQ=WEEKLY;COUNT=10").failing(&[("PATCH", 502)]);
    let server = there.serve();
    let event = there.event();
    google().delete(&event, Times::Following).unwrap();
    // Told once more, there is nothing left to end.
    google().delete(&event, Times::Following).unwrap();
    let asked = asked_to_change(&server);
    assert_eq!(asked.len(), 2);
    for asked in asked {
        assert_eq!(asked.method, "PATCH");
        assert!(asked.path.contains("sendUpdates=all"));
        let rule = "RRULE:FREQ=WEEKLY;UNTIL=20261222T085959Z";
        assert_eq!(asked.json(), json!({"recurrence": [rule]}));
    }
}

/// Microsoft's side of the same meeting. `fails` as for Google.
fn at_microsoft(range: Value, fails: &[(&'static str, u16)]) -> (Server, Event) {
    let server = Server::start(&["graph.microsoft.com"]);
    let item = |id: &str, day: &str| {
        json!({
            "@odata.etag": "W/\"7\"",
            "id": id,
            "iCalUId": "s1",
            "subject": "Roadmap",
            "start": {"dateTime": format!("{day}T09:00:00.0000000"), "timeZone": "UTC"},
            "end": {"dateTime": format!("{day}T10:00:00.0000000"), "timeZone": "UTC"},
            "isAllDay": false,
            "isOrganizer": true,
            "body": {"contentType": "html", "content": "<b>Notes</b>"},
            "categories": ["Work"],
            "attendees": [{"type": "required", "status": {"response": "accepted"},
                "emailAddress": {"name": "Leo", "address": LEO}}],
        })
    };
    let mut one = item("one", "2026-12-22");
    one["seriesMasterId"] = json!("s1");
    one["originalStart"] = json!("2026-12-22T09:00:00Z");
    let mut whole = item("s1", "2026-12-01");
    whole["type"] = json!("seriesMaster");
    whole["originalStartTimeZone"] = json!("Romance Standard Time");
    whole["cancelledOccurrences"] = json!(["OID.s1.2026-12-29"]);
    whole["exceptionOccurrences"] = json!([{"@odata.etag": "W/\"3\"", "id": "x",
        "isAllDay": false, "originalStart": "2026-12-08T09:00:00Z",
        "occurrenceId": "OID.s1.2026-12-08"}]);
    whole["recurrence"] = json!({
        "pattern": {"type": "weekly", "interval": 1, "month": 0, "dayOfMonth": 0,
            "daysOfWeek": ["tuesday"], "firstDayOfWeek": "sunday", "index": "first"},
        "range": range,
    });
    let event = microsoft_event(&one);
    let fails = Mutex::new(fails.to_vec());
    server.handle(move |asked| {
        let mut fails = fails.lock().unwrap();
        if asked.method != "GET" {
            if fails
                .first()
                .is_some_and(|(method, _)| *method == asked.method)
            {
                return Some(Reply::status(fails.remove(0).1));
            }
            return Some(match asked.method.as_str() {
                "DELETE" => Reply::ok(""),
                _ => Reply::json(200, &json!({"id": "new"})),
            });
        }
        let path = asked.path.split('?').next().unwrap();
        Some(match path.rsplit('/').next() {
            Some("one") => Reply::json(200, &one),
            Some("s1") => {
                let mut whole = whole.clone();
                // What a personal account leaves of them beside a `$select`.
                if asked.path.contains("select=") {
                    whole["exceptionOccurrences"] =
                        json!([{"@odata.etag": "W/\"3\"", "id": "x", "isAllDay": false}]);
                }
                Reply::json(200, &whole)
            }
            _ => Reply::json(200, &json!({"value": []})),
        })
    });
    (server, event)
}

fn microsoft() -> Microsoft {
    Microsoft(for_tests(Service::Microsoft))
}

fn microsoft_event(item: &Value) -> Event {
    microsoft().read("cal", item).unwrap()
}

fn no_end() -> Value {
    json!({"type": "noEnd", "startDate": "2026-12-01", "endDate": "0001-01-01",
        "numberOfOccurrences": 0, "recurrenceTimeZone": "Romance Standard Time"})
}

#[test]
fn all_of_a_series_at_microsoft_moves_with_its_pattern_at_its_own_hours() {
    let (server, event) = at_microsoft(no_end(), &[]);
    let mut draft = Draft::of(&event);
    (draft.start, draft.end) = (at("2026-12-23 12:00"), at("2026-12-23 13:00"));
    let refused = microsoft().update(&event, &draft, Times::All).unwrap_err();
    assert_eq!(refused.downcast_ref(), Some(&Loses(Some(2))));
    draft.agreed = 2;
    microsoft().update(&event, &draft, Times::All).unwrap();
    let asked = &asked_to_change(&server)[0];
    assert_eq!(
        (asked.method.as_str(), asked.header("if-match")),
        ("PATCH", Some("W/\"7\""))
    );
    assert!(asked.path.ends_with("/events/s1"));
    let zone = "Romance Standard Time";
    assert_eq!(
        asked.json(),
        json!({
            "isAllDay": false,
            "start": {"dateTime": "2026-12-02T12:00:00", "timeZone": zone},
            "end": {"dateTime": "2026-12-02T13:00:00", "timeZone": zone},
            "recurrence": {
                "pattern": {"type": "weekly", "interval": 1, "daysOfWeek": ["wednesday"],
                    "firstDayOfWeek": "sunday"},
                "range": {"type": "noEnd", "startDate": "2026-12-02",
                    "recurrenceTimeZone": zone},
            },
        })
    );
}

#[test]
fn times_changed_alone_at_microsoft_say_when_they_were() {
    let (_server, event) = at_microsoft(no_end(), &[]);
    let alone = microsoft().changed_alone(&event).unwrap();
    let gone = When::Day(day("2026-12-29"));
    assert_eq!(alone, Some(vec![at("2026-12-08 10:00"), gone]));
}

#[test]
fn a_series_outlook_touched_by_itself_is_read_and_asked_for_again() {
    for (refusals, is_done) in [(2, true), (3, false)] {
        let fails = vec![("PATCH", 412); refusals];
        let (server, event) = at_microsoft(no_end(), &fails);
        let changed = microsoft().update(&event, &renamed(&event), Times::All);
        assert_eq!(changed.is_ok(), is_done);
        assert!(changed.is_ok() || changed.unwrap_err().is::<Changed>());
        assert_eq!(asked_to_change(&server).len(), 3);
        // All that it is decided on is read again: this time of it, and the whole.
        let log = server.log();
        let read = |end: &str| {
            let path = |asked: &&Asked| asked.path.split('?').next().unwrap().ends_with(end);
            let reads = log.iter().filter(|asked| asked.method == "GET");
            reads.filter(path).count()
        };
        assert_eq!((read("/one"), read("/s1")), (3, 3));
        let (server, event) = at_microsoft(no_end(), &fails);
        let deleted = microsoft().delete(&event, Times::Following);
        assert_eq!(deleted.is_ok(), is_done);
        assert_eq!(asked_to_change(&server).len(), 3);
    }
}

#[test]
fn this_one_and_the_following_at_microsoft_is_a_new_series_then_an_end() {
    let numbered = json!({"type": "numbered", "startDate": "2026-12-01",
        "numberOfOccurrences": 10, "recurrenceTimeZone": "Romance Standard Time"});
    let (server, event) = at_microsoft(numbered, &[]);
    let mut draft = renamed(&event);
    draft.agreed = 1;
    microsoft()
        .update(&event, &draft, Times::Following)
        .unwrap();
    let asked = asked_to_change(&server);
    let methods: Vec<&str> = asked.iter().map(|asked| asked.method.as_str()).collect();
    assert_eq!(methods, ["POST", "PATCH"]);
    let new = asked[0].json();
    assert!(!new["transactionId"].as_str().unwrap().is_empty());
    assert_eq!(new["subject"], "Plans");
    assert_eq!(new["body"]["contentType"], "html");
    assert_eq!(new["categories"], json!(["Work"]));
    assert_eq!(new["attendees"][0]["emailAddress"]["address"], LEO);
    assert!(new["attendees"][0].get("status").is_none());
    assert_eq!(new["start"]["dateTime"], "2026-12-22T10:00:00");
    let range = &new["recurrence"]["range"];
    assert_eq!(
        (&range["startDate"], &range["numberOfOccurrences"]),
        (&json!("2026-12-22"), &json!(7))
    );
    let range = &asked[1].json()["recurrence"]["range"];
    let ended = json!({"type": "endDate", "startDate": "2026-12-01", "endDate": "2026-12-21",
        "recurrenceTimeZone": "Romance Standard Time"});
    assert_eq!(range, &ended);
}

#[test]
fn half_of_it_at_microsoft_is_taken_back_or_said() {
    let cases: [(&[Refusal], HalfDone, &[&str]); 3] = [
        (
            &[("PATCH", 412)],
            HalfDone::TakenBack,
            &["POST", "PATCH", "DELETE"],
        ),
        (
            &[("PATCH", 502), ("PATCH", 502)],
            HalfDone::Both,
            &["POST", "PATCH", "PATCH"],
        ),
        (
            &[("POST", 502), ("POST", 502)],
            HalfDone::Both,
            &["POST", "POST"],
        ),
    ];
    for (fails, left, methods) in cases {
        let (server, event) = at_microsoft(no_end(), fails);
        let mut draft = renamed(&event);
        draft.agreed = 1;
        let error = microsoft().update(&event, &draft, Times::Following);
        assert_eq!(error.unwrap_err().downcast_ref(), Some(&left), "{fails:?}");
        let asked = asked_to_change(&server);
        let told: Vec<&str> = asked.iter().map(|asked| asked.method.as_str()).collect();
        assert_eq!(told, methods);
        let mut deleted = asked.iter().filter(|asked| asked.method == "DELETE");
        assert!(deleted.all(|asked| asked.path.ends_with("/events/new")));
    }
}

#[test]
fn deleting_the_following_at_microsoft_ends_the_series() {
    let (server, event) = at_microsoft(no_end(), &[]);
    microsoft().delete(&event, Times::Following).unwrap();
    let asked = asked_to_change(&server);
    assert_eq!((asked.len(), asked[0].method.as_str()), (1, "PATCH"));
    let range = &asked[0].json()["recurrence"]["range"];
    assert_eq!(
        (&range["type"], &range["endDate"]),
        (&json!("endDate"), &json!("2026-12-21"))
    );
}

/// Zoho's side of it.
fn at_zoho(fails: &[u16]) -> (Server, Event) {
    let server = Server::start(&["calendar.zoho.com"]);
    let item = |day: &str| {
        json!({
            "uid": "s1@zoho.com", "etag": 7, "title": "Roadmap", "isallday": false,
            "role": "organizer", "organizer": "ana@example.com",
            "rrule": "FREQ=WEEKLY;INTERVAL=1;BYDAY=TU",
            "dateandtime": {"timezone": "Europe/Paris", "start": format!("{day}T100000+0100"),
                "end": format!("{day}T110000+0100")},
            "attendees": [{"email": LEO, "status": "ACCEPTED"}],
        })
    };
    let mut one = item("20261222");
    one["recurrenceid"] = json!("20261222T090000Z");
    let event = zoho().read("cal", &one).unwrap();
    let (whole, fails) = (item("20261201"), Mutex::new(fails.to_vec()));
    server.handle(move |asked| {
        let mut fails = fails.lock().unwrap();
        if asked.method != "GET" && !fails.is_empty() {
            return Some(Reply::status(fails.remove(0)));
        }
        let is_one = asked.path.contains("range=") || asked.path.contains("recurrenceid=");
        let item = if is_one { &one } else { &whole };
        Some(Reply::json(200, &json!({"events": [item]})))
    });
    (server, event)
}

fn zoho() -> Zoho {
    Zoho(for_tests(Service::Zoho), Default::default())
}

fn eventdata(asked: &Asked) -> Value {
    let url = url::Url::parse(&format!("https://zoho{}", asked.path)).unwrap();
    let mut query = url.query_pairs();
    let (_, data) = query.find(|(name, _)| name == "eventdata").unwrap();
    serde_json::from_str(&data).unwrap()
}

#[test]
fn a_series_at_zoho_is_changed_by_its_own_words_for_it() {
    let (server, event) = at_zoho(&[]);
    let mut draft = Draft::of(&event);
    (draft.start, draft.end) = (at("2026-12-23 12:00"), at("2026-12-23 13:00"));
    // It does not say which times were changed alone: that has to be agreed to.
    let refused = zoho().update(&event, &draft, Times::All).unwrap_err();
    assert_eq!(refused.downcast_ref(), Some(&Loses(None)));
    draft.agreed = usize::MAX;
    zoho().update(&event, &draft, Times::All).unwrap();
    let asked = asked_to_change(&server);
    assert_eq!((asked.len(), asked[0].method.as_str()), (1, "PATCH"));
    assert_eq!(
        eventdata(&asked[0]),
        json!({
            "uid": "s1@zoho.com", "etag": 7,
            "isallday": false, "notify_attendee": 1,
            "rrule": "FREQ=WEEKLY;INTERVAL=1;BYDAY=WE",
            "dateandtime": {"timezone": "Europe/Paris", "start": "20261202T110000Z",
                "end": "20261202T120000Z"},
        })
    );
    // To another day, what becomes of the rule of a part is not known.
    let refused = zoho().update(&event, &draft, Times::Following);
    assert!(refused.unwrap_err().is::<NotAllowed>());
    let mut renamed = renamed(&event);
    renamed.agreed = usize::MAX;
    zoho().update(&event, &renamed, Times::Following).unwrap();
    let data = eventdata(&asked_to_change(&server)[1]);
    assert_eq!(data["recurrence_edittype"], "following");
    assert_eq!(data["recurrenceid"], "20261222T090000Z");
    assert_eq!(data["title"], "Plans");
}

#[test]
fn a_series_at_zoho_is_never_parted_twice() {
    let (server, event) = at_zoho(&[502]);
    let mut renamed = renamed(&event);
    renamed.agreed = usize::MAX;
    let lost = zoho().update(&event, &renamed, Times::Following);
    assert!(lost.unwrap_err().is::<Unsure>());
    assert_eq!(asked_to_change(&server).len(), 1);
}

#[test]
fn deleting_the_following_at_zoho_says_so() {
    let (server, event) = at_zoho(&[]);
    zoho().delete(&event, Times::Following).unwrap();
    let data = eventdata(&asked_to_change(&server)[0]);
    assert_eq!(data["recurrence_edittype"], "following");
    assert_eq!(data["recurrenceid"], "20261222T090000Z");
    assert_eq!(
        (&data["etag"], &data["notify_attendee"]),
        (&json!(7), &json!(1))
    );
}

#[test]
fn guests_hear_of_the_first_change_to_one_time_at_zoho_whatever_it_is() {
    use Times::{All, This};
    let (_server, event) = at_zoho(&[]);
    assert!(event.mine && !event.guests.is_empty() && !event.changed_alone);
    let same = Draft::of(&event);
    let own = [
        Draft {
            reminder: Some(30),
            ..same.clone()
        },
        Draft {
            free: true,
            ..same.clone()
        },
        Draft {
            marked_private: true,
            ..same.clone()
        },
    ];
    let color = Draft {
        color: Some(colors::COLORS[0].1),
        ..same.clone()
    };
    let changed = Event {
        changed_alone: true,
        ..event.clone()
    };
    let single = Event {
        series: None,
        ..event.clone()
    };
    let theirs = Event {
        mine: false,
        ..event.clone()
    };
    let mut alone = event.clone();
    alone.guests.clear();
    for draft in &own {
        assert!(is_own(&event, draft));
        assert!(is_heard(Service::Zoho, &event, draft, This));
        assert!(!is_heard(Service::Zoho, &event, draft, All));
        for other in [&changed, &single, &theirs] {
            assert!(!is_heard(Service::Zoho, other, draft, This));
        }
        let nobody = Draft {
            guests: Vec::new(),
            ..draft.clone()
        };
        assert!(!is_heard(Service::Zoho, &alone, &nobody, This));
        for service in [Service::Google, Service::Microsoft] {
            assert!(!is_heard(service, &event, draft, This));
        }
    }
    // Nothing goes to Zoho for a colour, nor for spaces around a word.
    let spaces = Draft {
        title: format!(" {} ", same.title),
        ..same.clone()
    };
    for draft in [&color, &spaces, &same] {
        assert!(!is_heard(Service::Zoho, &event, draft, This));
    }
    for service in [Service::Google, Service::Microsoft, Service::Zoho] {
        for (event, times) in [
            (&event, This),
            (&event, All),
            (&changed, This),
            (&single, This),
        ] {
            assert!(is_heard(service, event, &renamed(event), times));
        }
    }
}

#[test]
fn a_time_moved_by_itself_says_nothing_of_the_others_hours() {
    let there = AtGoogle::new("FREQ=WEEKLY");
    let server = there.serve();
    let mut event = there.event();
    event.original = Some(at("2026-12-21 10:00"));
    let refused = google().update(&event, &two_hours_later(&event), Times::All);
    assert!(is(refused.unwrap_err(), Refused::Moved));
    assert!(asked_to_change(&server).is_empty());
}

#[test]
fn only_what_a_provider_can_do_is_offered() {
    use Times::{All, Following, This};
    let there = AtGoogle::new("FREQ=WEEKLY");
    let event = there.event();
    let later = two_hours_later(&event);
    let mut other_day = later.clone();
    other_day.start = at("2026-12-23 10:00");
    other_day.end = at("2026-12-23 11:00");
    let every: &[Times] = &[This, Following, All];
    for service in [Service::Google, Service::Microsoft, Service::Zoho] {
        assert_eq!(choices(service, &event, Some(&later)), every);
        assert_eq!(choices(service, &event, None), every);
        let follows = choices(service, &event, Some(&other_day)).contains(&Following);
        assert_eq!(follows, service != Service::Zoho);
    }
    let mut teams = event.clone();
    teams.join = Some("https://teams.microsoft.com/l/meetup-join/1".into());
    assert_eq!(
        choices(Service::Microsoft, &teams, Some(&later)),
        [This, All]
    );
    let mut theirs = event.clone();
    theirs.mine = false;
    assert_eq!(choices(Service::Google, &theirs, Some(&later)), [This]);
    assert_eq!(choices(Service::Google, &theirs, None), [This, All]);
    // A reminder is the user's own: nobody hears of it.
    let reminder = Draft {
        reminder: Some(5),
        ..Draft::of(&event)
    };
    assert_eq!(
        choices(Service::Google, &event, Some(&reminder)),
        [This, All]
    );
    // Nor is a series cut in two for a colour its provider does not keep.
    let mut alone = event.clone();
    alone.guests.clear();
    let color = Draft {
        color: Some(colors::COLORS[0].1),
        ..Draft::of(&alone)
    };
    assert_eq!(choices(Service::Google, &alone, Some(&color)), every);
    for service in [Service::Microsoft, Service::Zoho] {
        assert_eq!(choices(service, &alone, Some(&color)), [This, All]);
    }
    // Whether it leaves the user available is theirs too, and any provider keeps it.
    let of = |event: &Event, free: bool, marked_private: bool| Draft {
        free,
        marked_private,
        ..Draft::of(event)
    };
    for service in [Service::Google, Service::Microsoft, Service::Zoho] {
        let free = of(&alone, true, false);
        assert_eq!(choices(service, &alone, Some(&free)), every);
        let free = of(&event, true, false);
        assert_eq!(choices(service, &event, Some(&free)), [This, All]);
    }
    // Google makes a series private whole.
    let (own, met) = (of(&alone, false, true), of(&event, false, true));
    assert_eq!(
        choices(Service::Google, &alone, Some(&own)),
        [Following, All]
    );
    assert_eq!(choices(Service::Google, &event, Some(&met)), [All]);
    assert_eq!(choices(Service::Microsoft, &alone, Some(&own)), every);
    assert_eq!(choices(Service::Zoho, &event, Some(&met)), [This, All]);
    let mut once = event;
    once.series = None;
    assert_eq!(choices(Service::Google, &once, None), [This]);
}

#[test]
fn a_change_to_one_time_is_one_to_the_whole_but_for_what_is_its_own() {
    let there = AtGoogle::new("FREQ=WEEKLY");
    let event = there.event();
    let whole = Event {
        place: "Room 2".into(),
        ..event.clone()
    };
    let zoe = Guest {
        email: "zoe@example.com".into(),
        ..Guest::default()
    };
    let draft = Draft {
        title: "Plans".into(),
        guests: vec![zoe.clone()],
        ..Draft::of(&event)
    };
    let wanted = for_whole(&event, &draft, &whole);
    assert_eq!(
        (wanted.title.as_str(), wanted.place.as_str()),
        ("Plans", "Room 2")
    );
    assert_eq!(wanted.guests, [zoe]);
}

/// Another way to repeat, at each provider.
#[path = "repeats_tests.rs"]
mod repeats;
