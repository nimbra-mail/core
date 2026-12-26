use super::*;
use crate::calendar::Repeat;
use crate::calendar::anew::Repeats;
use crate::calendar::repeat::{self, Ends};

fn weekly(every: u32, days: &[u8]) -> Repeat {
    Repeat::new(every, repeat::On::Weeks(days.iter().copied().collect()))
}

/// `event` repeating so from now on, everything else as it is.
fn anew(provider: &dyn Provider, event: &Event, repeat: Option<Repeat>) -> Draft {
    Draft {
        was: Some(provider.repeats(event).unwrap()),
        repeat,
        agreed: usize::MAX,
        ..Draft::of(event)
    }
}

fn read(provider: &dyn Provider, event: &Event) -> Option<Repeat> {
    match provider.repeats(event).unwrap() {
        Repeats::Series(series) => series.repeat,
        Repeats::Once => panic!("it is there once"),
    }
}

fn methods(asked: &[Asked]) -> Vec<&str> {
    asked.iter().map(|asked| asked.method.as_str()).collect()
}

fn start(sent: &Value) -> When {
    let at = sent["start"]["dateTime"].as_str().unwrap();
    When::At(chrono::DateTime::parse_from_rfc3339(at).unwrap().to_utc())
}

#[test]
fn how_a_series_repeats_is_read_or_kept_at_google() {
    let there = AtGoogle::new("FREQ=WEEKLY;INTERVAL=2;COUNT=9;BYDAY=TU");
    let _server = there.serve();
    let event = there.event();
    let nine = Repeat {
        ends: Ends::After(9),
        ..weekly(2, &[1])
    };
    assert_eq!(read(&google(), &event), Some(nine));
    for lines in [
        json!(["RRULE:FREQ=YEARLY;BYWEEKNO=49"]),
        json!(["RRULE:FREQ=WEEKLY", "RDATE;VALUE=DATE:20261224"]),
        json!(["RRULE:FREQ=WEEKLY", "RRULE:FREQ=MONTHLY"]),
    ] {
        there.whole.lock().unwrap()["recurrence"] = lines;
        assert_eq!(read(&google(), &event), None);
    }
    let mut whole = there.whole.lock().unwrap().clone();
    whole.as_object_mut().unwrap().remove("recurrence");
    *there.whole.lock().unwrap() = whole;
    assert_eq!(google().repeats(&event).unwrap(), Repeats::Once);
}

#[test]
fn all_of_a_series_at_google_gets_another_rule_in_one_request() {
    let there = AtGoogle::new("FREQ=WEEKLY;BYDAY=TU").failing(&[("PATCH", 502)]);
    let server = there.serve();
    let event = there.event();
    let draft = anew(&google(), &event, Some(weekly(2, &[1, 3])));
    google().update(&event, &draft, Times::All).unwrap();
    let asked = asked_to_change(&server);
    // The first was not done, which was read before it was asked again.
    assert_eq!(methods(&asked), ["PATCH", "PATCH"]);
    assert!(asked[1].path.starts_with(&format!("{EVENTS}/s1?")));
    assert!(asked[1].path.contains("sendUpdates=all"));
    assert_eq!(asked[1].header("if-match"), Some("\"7\""));
    let rule = "RRULE:FREQ=WEEKLY;INTERVAL=2;BYDAY=TU,TH";
    assert_eq!(asked[1].json(), json!({"recurrence": [rule]}));
}

#[test]
fn from_a_time_on_at_google_another_rule_is_a_new_series() {
    let there = AtGoogle::new("FREQ=WEEKLY;COUNT=10;BYDAY=TU");
    let server = there.serve();
    let event = there.event();
    let thursdays = Repeat {
        ends: Ends::After(10),
        ..weekly(1, &[3])
    };
    let draft = anew(&google(), &event, Some(thursdays));
    let new = google().update(&event, &draft, Times::Following).unwrap();
    assert_eq!(new.start, at("2026-12-24 10:00"));
    let asked = asked_to_change(&server);
    assert_eq!(methods(&asked), ["POST", "PATCH"]);
    let sent = asked[0].json();
    // Three of the ten are gone.
    let rule = "RRULE:FREQ=WEEKLY;INTERVAL=1;BYDAY=TH;COUNT=7";
    assert_eq!(sent["recurrence"], json!([rule]));
    assert_eq!(start(&sent), at("2026-12-24 10:00"));
    assert_eq!(sent["attendees"][1]["responseStatus"], "needsAction");
    let ended = "RRULE:FREQ=WEEKLY;BYDAY=TU;UNTIL=20261222T085959Z";
    assert_eq!(asked[1].json(), json!({"recurrence": [ended]}));
}

#[test]
fn a_series_at_google_stops_after_the_time_chosen() {
    let there = AtGoogle::new("FREQ=WEEKLY;BYDAY=TU");
    let server = there.serve();
    let event = there.event();
    let mut draft = anew(&google(), &event, None);
    google().update(&event, &draft, Times::Following).unwrap();
    let asked = asked_to_change(&server);
    let ended = "RRULE:FREQ=WEEKLY;BYDAY=TU;UNTIL=20261222T090000Z";
    assert_eq!(methods(&asked), ["PATCH"]);
    assert_eq!(asked[0].json(), json!({"recurrence": [ended]}));
    // With another title as well, this one is an event of its own, in place of the rest.
    let server = there.serve();
    draft.title = "Last roadmap".into();
    let one = google().update(&event, &draft, Times::Following).unwrap();
    assert_eq!(one.series, None);
    let asked = asked_to_change(&server);
    assert_eq!(methods(&asked), ["POST", "PATCH"]);
    let sent = asked[0].json();
    assert_eq!(sent["summary"], "Last roadmap");
    assert!(sent.get("recurrence").is_none());
    let ended = "RRULE:FREQ=WEEKLY;BYDAY=TU;UNTIL=20261222T085959Z";
    assert_eq!(asked[1].json(), json!({"recurrence": [ended]}));
}

#[test]
fn stopped_on_its_first_time_a_series_at_google_is_one_event() {
    let there = AtGoogle::new("FREQ=WEEKLY;BYDAY=TU");
    let server = there.serve();
    let mut whole = there.item("s1", "2026-12-22");
    whole["recurrence"] = json!(["RRULE:FREQ=WEEKLY;BYDAY=TU"]);
    *there.whole.lock().unwrap() = whole;
    let event = there.event();
    let draft = anew(&google(), &event, None);
    let one = google().update(&event, &draft, Times::Following).unwrap();
    assert_eq!((one.id.as_str(), one.series), ("s1", None));
    let asked = asked_to_change(&server);
    assert_eq!(methods(&asked), ["PATCH"]);
    assert_eq!(asked[0].json(), json!({"recurrence": null}));
}

#[test]
fn an_event_at_google_repeats_from_now_on_and_is_asked_once() {
    let there = AtGoogle {
        is_made: true,
        ..AtGoogle::new("").failing(&[("PATCH", 502)])
    };
    let server = there.serve();
    let whole = there.item("s1", "2026-12-22");
    *there.whole.lock().unwrap() = whole.clone();
    let event = google().read("ana@example.com", &whole).unwrap();
    let draft = anew(&google(), &event, Some(weekly(1, &[1])));
    assert_eq!(draft.was, Some(Repeats::Once));
    for _ in 0..2 {
        // Its answer got lost, then it is asked for again: it is there already.
        let series = google().update(&event, &draft, Times::This).unwrap();
        assert_eq!(series.series.as_deref(), Some("s1"));
    }
    let asked = asked_to_change(&server);
    assert_eq!(methods(&asked), ["PATCH"]);
    assert!(asked[0].path.contains("sendUpdates=all"));
    let sent = asked[0].json();
    let rule = "RRULE:FREQ=WEEKLY;INTERVAL=1;BYDAY=TU";
    assert_eq!(sent["recurrence"], json!([rule]));
    assert_eq!(start(&sent), at("2026-12-22 10:00"));
    assert!(sent.get("attendees").is_none());
}

#[test]
fn a_rule_changed_elsewhere_or_dates_not_agreed_to_change_nothing() {
    let mut there = AtGoogle::new("FREQ=WEEKLY;BYDAY=TU");
    let original = google_time("2026-12-29")["start"].clone();
    there.alone = vec![
        json!({"id": "x", "recurringEventId": "s1", "status": "cancelled",
        "originalStartTime": original}),
    ];
    let server = there.serve();
    let event = there.event();
    let mut draft = anew(&google(), &event, Some(weekly(2, &[1])));
    draft.agreed = 0;
    for times in [Times::Following, Times::All] {
        let refused = google().update(&event, &draft, times).unwrap_err();
        assert_eq!(refused.downcast_ref(), Some(&Loses(Some(1))));
    }
    draft.agreed = 1;
    let refused = google().update(&event, &draft, Times::This);
    assert!(refused.unwrap_err().is::<NotAllowed>());
    there.whole.lock().unwrap()["recurrence"] = json!(["RRULE:FREQ=WEEKLY;BYDAY=TU,WE"]);
    for times in [Times::Following, Times::All] {
        let refused = google().update(&event, &draft, times);
        assert!(refused.unwrap_err().is::<Changed>());
    }
    // Someone was invited since.
    let zoe = json!({"email": "zoe@example.com"});
    let mut whole = there.whole.lock().unwrap();
    whole["recurrence"] = json!(["RRULE:FREQ=WEEKLY;BYDAY=TU"]);
    whole["attendees"].as_array_mut().unwrap().push(zoe);
    drop(whole);
    let refused = google().update(&event, &draft, Times::All);
    assert!(is(refused.unwrap_err(), Refused::Guests));
    assert!(asked_to_change(&server).is_empty());
}

#[test]
fn how_a_series_repeats_is_read_and_changed_whole_at_microsoft() {
    let (server, event) = at_microsoft(no_end(), &[]);
    let tuesdays = Repeat {
        week_start: Weekday::Sun,
        ..weekly(1, &[1])
    };
    assert_eq!(read(&microsoft(), &event), Some(tuesdays));
    let draft = anew(&microsoft(), &event, Some(weekly(2, &[1, 3])));
    let mut unknowing = draft.clone();
    unknowing.agreed = 1;
    let refused = microsoft().update(&event, &unknowing, Times::All);
    assert_eq!(refused.unwrap_err().downcast_ref(), Some(&Loses(Some(2))));
    microsoft().update(&event, &draft, Times::All).unwrap();
    let asked = asked_to_change(&server);
    assert_eq!(methods(&asked), ["PATCH"]);
    assert!(asked[0].path.ends_with("/events/s1"));
    assert_eq!(asked[0].header("if-match"), Some("W/\"7\""));
    let sent = asked[0].json();
    assert_eq!(sent.as_object().unwrap().len(), 1);
    let pattern = &sent["recurrence"]["pattern"];
    assert_eq!(pattern["interval"], 2);
    assert_eq!(pattern["daysOfWeek"], json!(["tuesday", "thursday"]));
    let range = json!({"type": "noEnd", "startDate": "2026-12-01",
        "recurrenceTimeZone": "Romance Standard Time"});
    assert_eq!(sent["recurrence"]["range"], range);
}

#[test]
fn the_31st_at_microsoft_is_the_last_day_of_each_month() {
    let server = Server::start(&["graph.microsoft.com"]);
    let item = |id: &str, day: &str| {
        json!({
            "@odata.etag": "W/\"7\"", "id": id, "iCalUId": "s1", "subject": "Accounts",
            "isAllDay": false, "isOrganizer": true, "attendees": [],
            "start": {"dateTime": format!("{day}T09:00:00.0000000"), "timeZone": "UTC"},
            "end": {"dateTime": format!("{day}T10:00:00.0000000"), "timeZone": "UTC"},
        })
    };
    let mut one = item("one", "2026-12-31");
    one["seriesMasterId"] = json!("s1");
    one["originalStart"] = json!("2026-12-31T09:00:00Z");
    let mut whole = item("s1", "2026-11-30");
    whole["type"] = json!("seriesMaster");
    whole["originalStartTimeZone"] = json!("Romance Standard Time");
    whole["recurrence"] = json!({
        "pattern": {"type": "absoluteMonthly", "interval": 1, "month": 0, "dayOfMonth": 31,
            "firstDayOfWeek": "sunday", "index": "first"},
        "range": {"type": "numbered", "startDate": "2026-11-30", "endDate": "0001-01-01",
            "numberOfOccurrences": 4, "recurrenceTimeZone": "Romance Standard Time"},
    });
    let event = microsoft_event(&one);
    server.handle(move |asked| {
        let path = asked.path.split('?').next().unwrap();
        let item = if path.ends_with("/one") { &one } else { &whole };
        Some(Reply::json(200, item))
    });
    let last_day = read(&microsoft(), &event).unwrap();
    let last_date = repeat::On::MonthDates([repeat::LAST_DATE].into());
    assert_eq!((&last_day.on, last_day.ends), (&last_date, Ends::After(4)));
    let days = last_day.days(day("2026-11-30"), Service::Microsoft);
    let days: Vec<String> = days.map(|day| day.to_string()).collect();
    assert_eq!(
        days,
        ["2026-11-30", "2026-12-31", "2027-01-31", "2027-02-28"]
    );
    // As it was but for its end, it is the same series.
    let shorter = Repeat {
        ends: Ends::After(2),
        ..last_day.clone()
    };
    let draft = anew(&microsoft(), &event, Some(shorter));
    microsoft()
        .update(&event, &draft, Times::Following)
        .unwrap();
    let asked = asked_to_change(&server);
    assert_eq!(methods(&asked), ["PATCH"]);
    let recurrence = &asked[0].json()["recurrence"];
    assert_eq!(recurrence["pattern"]["dayOfMonth"], 31);
    assert_eq!(recurrence["range"]["numberOfOccurrences"], 3);
    // Asked for as the 31st, and made though the answer got lost: nothing is left to do.
    for date in [31, repeat::LAST_DATE] {
        let first = at("2026-11-30 10:00");
        let was = crate::calendar::anew::Series::new(
            Some(Repeat::new(1, repeat::On::Days)),
            first,
            "before".into(),
            Service::Microsoft,
        );
        let draft = Draft {
            was: Some(Repeats::Series(was)),
            repeat: Some(Repeat {
                on: repeat::On::MonthDates([date].into()),
                ..last_day.clone()
            }),
            ..Draft::of(&event)
        };
        microsoft().update(&event, &draft, Times::All).unwrap();
    }
    assert_eq!(asked_to_change(&server).len(), 1);
}

#[test]
fn from_a_time_on_or_after_it_at_microsoft() {
    let (server, event) = at_microsoft(no_end(), &[]);
    let draft = anew(&microsoft(), &event, Some(weekly(1, &[3])));
    microsoft()
        .update(&event, &draft, Times::Following)
        .unwrap();
    let asked = asked_to_change(&server);
    assert_eq!(methods(&asked), ["POST", "PATCH"]);
    let new = asked[0].json();
    assert_eq!(new["start"]["dateTime"], "2026-12-24T10:00:00");
    let recurrence = &new["recurrence"];
    assert_eq!(recurrence["pattern"]["daysOfWeek"], json!(["thursday"]));
    assert_eq!(recurrence["range"]["startDate"], "2026-12-24");
    let range = &asked[1].json()["recurrence"]["range"];
    assert_eq!(range["endDate"], "2026-12-21");
    // Stopped, this time is its last.
    let (server, event) = at_microsoft(no_end(), &[]);
    let draft = anew(&microsoft(), &event, None);
    microsoft()
        .update(&event, &draft, Times::Following)
        .unwrap();
    let asked = asked_to_change(&server);
    assert_eq!(methods(&asked), ["PATCH"]);
    let range = &asked[0].json()["recurrence"]["range"];
    assert_eq!(range["endDate"], "2026-12-22");
}

#[test]
fn an_event_at_microsoft_repeats_from_now_on() {
    let server = Server::start(&["graph.microsoft.com"]);
    let item = json!({
        "@odata.etag": "W/\"7\"", "id": "one", "iCalUId": "one", "subject": "Roadmap",
        "type": "singleInstance", "isAllDay": false, "isOrganizer": true, "recurrence": null,
        "start": {"dateTime": "2026-12-22T09:00:00.0000000", "timeZone": "UTC"},
        "end": {"dateTime": "2026-12-22T10:00:00.0000000", "timeZone": "UTC"},
        "attendees": [{"type": "required", "status": {"response": "accepted"},
            "emailAddress": {"name": "Leo", "address": LEO}}],
    });
    let event = microsoft_event(&item);
    server.handle(move |asked| {
        let path = asked.path.split('?').next().unwrap();
        Some(match (asked.method.as_str(), path.ends_with("/one")) {
            ("GET", false) => Reply::json(200, &json!({"value": []})),
            _ => Reply::json(200, &item),
        })
    });
    let draft = anew(&microsoft(), &event, Some(weekly(1, &[1])));
    let series = microsoft().update(&event, &draft, Times::This).unwrap();
    assert_eq!(series.series.as_deref(), Some("one"));
    let asked = asked_to_change(&server);
    assert_eq!(methods(&asked), ["PATCH"]);
    assert_eq!(asked[0].header("if-match"), Some("W/\"7\""));
    let sent = asked[0].json();
    let recurrence = &sent["recurrence"];
    assert_eq!(recurrence["pattern"]["type"], "weekly");
    assert_eq!(recurrence["pattern"]["daysOfWeek"], json!(["tuesday"]));
    assert_eq!(recurrence["range"]["startDate"], "2026-12-22");
    // The start says the day the pattern counts from.
    let day = sent["start"]["dateTime"].as_str().unwrap();
    assert!(day.starts_with("2026-12-22T"));
    assert!(sent.get("attendees").is_none() && sent.get("subject").is_none());
}

#[test]
fn all_of_a_series_or_from_one_of_its_days_on_at_zoho() {
    let (server, event) = at_zoho(&[]);
    assert_eq!(read(&zoho(), &event), Some(weekly(1, &[1])));
    let mut draft = anew(&zoho(), &event, Some(weekly(2, &[1])));
    draft.agreed = 5;
    let refused = zoho().update(&event, &draft, Times::All).unwrap_err();
    assert_eq!(refused.downcast_ref(), Some(&Loses(None)));
    draft.agreed = usize::MAX;
    zoho().update(&event, &draft, Times::All).unwrap();
    zoho().update(&event, &draft, Times::Following).unwrap();
    let asked = asked_to_change(&server);
    assert_eq!(methods(&asked), ["PATCH", "PATCH"]);
    let (all, following) = (eventdata(&asked[0]), eventdata(&asked[1]));
    let rule = "FREQ=WEEKLY;INTERVAL=2;BYDAY=TU";
    for data in [&all, &following] {
        assert_eq!(data["rrule"], rule);
        assert_eq!(
            (&data["etag"], &data["notify_attendee"]),
            (&json!(7), &json!(1))
        );
    }
    assert!(all.get("recurrenceid").is_none());
    assert_eq!(all["dateandtime"]["start"], "20261201T090000Z");
    assert_eq!(following["recurrence_edittype"], "following");
    assert_eq!(following["recurrenceid"], "20261222T090000Z");
    assert_eq!(following["dateandtime"]["start"], "20261222T090000Z");
    // Zoho does not say what a part does that is first on another day than the one chosen.
    draft.repeat = Some(weekly(1, &[3]));
    let refused = zoho().update(&event, &draft, Times::Following);
    assert!(refused.unwrap_err().is::<NotAllowed>());
    zoho().update(&event, &draft, Times::All).unwrap();
    let data = eventdata(&asked_to_change(&server)[2]);
    assert_eq!(data["dateandtime"]["start"], "20261203T090000Z");
}

#[test]
fn a_series_at_zoho_stops_and_is_never_parted_twice() {
    let (server, event) = at_zoho(&[]);
    let draft = anew(&zoho(), &event, None);
    zoho().update(&event, &draft, Times::Following).unwrap();
    let asked = asked_to_change(&server);
    assert_eq!(methods(&asked), ["PATCH"]);
    let data = eventdata(&asked[0]);
    let ended = "FREQ=WEEKLY;INTERVAL=1;BYDAY=TU;UNTIL=20261222T090000Z";
    assert_eq!(data["rrule"], ended);
    assert!(data.get("recurrenceid").is_none());
    let (server, event) = at_zoho(&[502]);
    let draft = anew(&zoho(), &event, Some(weekly(2, &[1])));
    let lost = zoho().update(&event, &draft, Times::Following);
    assert!(lost.unwrap_err().is::<Unsure>());
    assert_eq!(asked_to_change(&server).len(), 1);
}

/// One event at Zoho, or the first time of a series that `repeats`.
fn one_at_zoho(rule: Option<&str>) -> (Server, Event) {
    let server = Server::start(&["calendar.zoho.com"]);
    let mut item = json!({
        "uid": "s1@zoho.com", "etag": 7, "title": "Roadmap", "isallday": false,
        "role": "organizer", "organizer": "ana@example.com",
        "dateandtime": {"timezone": "Europe/Paris", "start": "20261222T100000+0100",
            "end": "20261222T110000+0100"},
        "attendees": [{"email": LEO, "status": "ACCEPTED"}],
    });
    if let Some(rule) = rule {
        item["rrule"] = json!(rule);
    }
    let event = zoho().read("cal", &item).unwrap();
    server.handle(move |_| Some(Reply::json(200, &json!({"events": [item]}))));
    (server, event)
}

#[test]
fn an_event_at_zoho_repeats_from_now_on_and_a_series_is_one_event_again() {
    let (server, event) = one_at_zoho(None);
    let draft = anew(&zoho(), &event, Some(weekly(1, &[1])));
    let series = zoho().update(&event, &draft, Times::This).unwrap();
    assert_eq!(series.id, "s1@zoho.com\n20261222T090000Z");
    let asked = asked_to_change(&server);
    assert_eq!(methods(&asked), ["PATCH"]);
    let data = eventdata(&asked[0]);
    assert_eq!(data["rrule"], "FREQ=WEEKLY;INTERVAL=1;BYDAY=TU");
    assert_eq!(data["dateandtime"]["start"], "20261222T090000Z");
    assert_eq!(
        (&data["etag"], &data["notify_attendee"]),
        (&json!(7), &json!(1))
    );
    let (server, event) = one_at_zoho(Some("FREQ=WEEKLY;INTERVAL=1;BYDAY=TU"));
    let draft = anew(&zoho(), &event, None);
    let one = zoho().update(&event, &draft, Times::Following).unwrap();
    assert_eq!((one.id.as_str(), one.series), ("s1@zoho.com", None));
    let asked = asked_to_change(&server);
    // Put whole: all it has is said again, but for its rule.
    assert_eq!(methods(&asked), ["PUT"]);
    let data = eventdata(&asked[0]);
    assert_eq!(data["isrep"], false);
    assert!(data.get("rrule").is_none());
    assert_eq!(data["title"], "Roadmap");
    assert_eq!(data["attendees"][0]["email"], LEO);
}

#[test]
fn another_way_to_repeat_is_never_offered_for_one_time_alone() {
    use Times::{All, Following};
    let there = AtGoogle::new("FREQ=WEEKLY;BYDAY=TU");
    let _server = there.serve();
    let event = there.event();
    let of = |service, event: &Event, repeat| {
        choices(service, event, Some(&anew(&google(), event, repeat)))
    };
    let ends = |ends| Repeat {
        ends,
        ..weekly(1, &[1])
    };
    for service in [Service::Google, Service::Microsoft, Service::Zoho] {
        let of = |repeat| of(service, &event, repeat);
        assert_eq!(of(None), [Following]);
        assert_eq!(of(Some(weekly(2, &[1]))), [Following, All]);
        // Another end is the same for both, but for how many times.
        assert_eq!(of(Some(ends(Ends::On(day("2027-06-01"))))), [All]);
        assert_eq!(of(Some(ends(Ends::After(5)))), [Following, All]);
        let is_zoho = service == Service::Zoho;
        let other_day = of(Some(weekly(1, &[3])));
        assert_eq!(other_day.contains(&Following), !is_zoho);
    }
    let mut teams = event;
    teams.join = Some("https://teams.microsoft.com/l/meetup-join/1".into());
    let other = Some(weekly(2, &[1]));
    assert_eq!(of(Service::Microsoft, &teams, other), [All]);
}

#[test]
fn another_rule_at_microsoft_takes_the_choices_with_it_and_no_formatted_notes() {
    let server = Server::start(&["graph.microsoft.com"]);
    let item = json!({
        "@odata.etag": "W/\"7\"", "id": "one", "iCalUId": "one", "subject": "Roadmap",
        "type": "singleInstance", "isAllDay": false, "isOrganizer": true, "recurrence": null,
        "showAs": "busy", "sensitivity": "normal", "attendees": [],
        "start": {"dateTime": "2026-12-22T09:00:00.0000000", "timeZone": "UTC"},
        "end": {"dateTime": "2026-12-22T10:00:00.0000000", "timeZone": "UTC"},
        "body": {"contentType": "html", "content": "<html><body><b>Agenda</b></body></html>"},
    });
    let event = microsoft_event(&item);
    server.handle(move |asked| {
        let path = asked.path.split('?').next().unwrap();
        Some(match (asked.method.as_str(), path.ends_with("/one")) {
            ("GET", false) => Reply::json(200, &json!({"value": []})),
            _ => Reply::json(200, &item),
        })
    });
    let mut draft = anew(&microsoft(), &event, Some(weekly(1, &[1])));
    (draft.free, draft.marked_private) = (true, true);
    let series = microsoft().update(&event, &draft, Times::This).unwrap();
    assert!(series.free && series.marked_private);
    let sent = asked_to_change(&server)[0].json();
    assert_eq!(
        (&sent["showAs"], &sent["sensitivity"]),
        (&json!("free"), &json!("private"))
    );
    draft.notes = "Mine".into();
    let refused = microsoft().update(&event, &draft, Times::This);
    assert!(refused.unwrap_err().is::<NotAllowed>());
}

#[test]
fn another_rule_at_zoho_takes_the_choices_with_it_and_no_formatted_notes() {
    let (server, mut event) = at_zoho(&[]);
    (event.free, event.marked_private) = (false, false);
    let mut draft = anew(&zoho(), &event, Some(weekly(2, &[1])));
    (draft.free, draft.marked_private) = (true, true);
    for times in [Times::All, Times::Following] {
        let new = zoho().update(&event, &draft, times).unwrap();
        assert!(new.free && new.marked_private);
        let data = eventdata(asked_to_change(&server).last().unwrap());
        assert_eq!(
            (&data["transparency"], &data["isprivate"]),
            (&json!(1), &json!(true))
        );
    }
    let server = Server::start(&["calendar.zoho.com"]);
    let item = json!({
        "uid": "s1@zoho.com", "etag": 7, "title": "Roadmap", "isallday": false,
        "role": "organizer", "organizer": "ana@example.com", "description": "Agenda",
        "richtext_description": "<b>Agenda</b>",
        "dateandtime": {"timezone": "Europe/Paris", "start": "20261222T100000+0100",
            "end": "20261222T110000+0100"},
    });
    let event = zoho().read("cal", &item).unwrap();
    server.handle(move |_| Some(Reply::json(200, &json!({"events": [item]}))));
    let mut draft = anew(&zoho(), &event, Some(weekly(1, &[1])));
    draft.notes = "Mine".into();
    let refused = zoho().update(&event, &draft, Times::This);
    assert!(refused.unwrap_err().is::<NotAllowed>());
    assert!(asked_to_change(&server).is_empty());
}
