use super::*;
use crate::calendar::Service;
use crate::calendar::api::for_tests;
use crate::fetching::serve::{Asked, Reply, Server};

const HOST: &str = "www.googleapis.com";

fn google() -> Google {
    Google(for_tests(Service::Google))
}

fn alone() -> Value {
    json!({
        "id": "e1", "iCalUID": "e1@google.com", "status": "confirmed", "etag": "\"7\"",
        "summary": "Dentist", "location": "Dr. Zupan", "eventType": "default",
        "start": {"dateTime": "2026-12-22T09:00:00Z", "timeZone": zone()},
        "end": {"dateTime": "2026-12-22T10:00:00Z", "timeZone": zone()},
        "organizer": {"email": "ana@example.com", "self": true},
        "creator": {"email": "ana@example.com", "self": true},
        "reminders": {"useDefault": false, "overrides": [{"method": "popup", "minutes": 10}]},
    })
}

fn one_time() -> Value {
    let mut item = alone();
    item["id"] = json!("e1_20261222T090000Z");
    item["recurringEventId"] = json!("e1");
    item["originalStartTime"] = item["start"].clone();
    item
}

fn seen(item: &Value) -> Event {
    google().read("ana@example.com", item).unwrap()
}

fn draft(event: &Event) -> Draft {
    Draft {
        key: "0a1b2c3d".into(),
        ..Draft::of(event)
    }
}

fn serve(answer: impl Fn(&Asked) -> Reply + Send + 'static) -> Server {
    let server = Server::start(&[HOST]);
    server.handle(move |asked| Some(answer(asked)));
    server
}

fn sent(server: &Server) -> Vec<Asked> {
    let mut log = server.log();
    log.retain(|asked| asked.method != "GET");
    log
}

#[test]
fn what_a_copy_would_lose_is_named_and_the_move_keeps_it() {
    let ways = |field: &str, value: Value| {
        let mut item = alone();
        item[field] = value;
        let event = seen(&item);
        let _server = serve(move |_| Reply::json(200, &item));
        google().ways_of(&event).unwrap()
    };
    let nothing = Ways {
        moved: None,
        copied: None,
    };
    assert_eq!(ways("etag", json!("\"8\"")), nothing);
    assert_eq!(ways("transparency", json!("transparent")), nothing);
    assert_eq!(ways("visibility", json!("private")), nothing);
    assert_eq!(ways("colorId", json!("5")), nothing);
    assert_eq!(
        ways(
            "attendees",
            json!([{"email": "ana@example.com", "self": true}])
        ),
        nothing
    );
    for (field, value, lost) in [
        (
            "attachments",
            json!([{"fileUrl": "https://x"}]),
            Stays::Files,
        ),
        ("colorId", json!("24"), Stays::Color),
        (
            "hangoutLink",
            json!("https://meet.google.com/a"),
            Stays::Video,
        ),
        ("description", json!("<b>Card</b>"), Stays::Notes),
        ("visibility", json!("public"), Stays::Details),
        ("visibility", json!("confidential"), Stays::Details),
        (
            "extendedProperties",
            json!({"private": {"a": "b"}}),
            Stays::Details,
        ),
        ("aFieldToCome", json!("x"), Stays::Details),
        (
            "start",
            json!({"dateTime": "2026-12-22T09:00:00Z", "timeZone": "Asia/Tokyo"}),
            Stays::Details,
        ),
        (
            "reminders",
            json!({"overrides": [{"method": "email", "minutes": 10}]}),
            Stays::Details,
        ),
    ] {
        let ways = ways(field, value);
        assert_eq!((ways.moved, ways.copied), (None, Some(lost)), "{field}");
    }
    assert_eq!(
        ways("eventType", json!("focusTime")),
        Ways::none(Stays::Kind)
    );
    // A room is no guest here, but it is invited.
    let room = json!([{"email": "room@resource.calendar.google.com", "resource": true}]);
    assert_eq!(ways("attendees", room), Ways::none(Stays::Guests));
    assert_eq!(
        ways("attendeesOmitted", json!(true)),
        Ways::none(Stays::Guests)
    );
}

#[test]
fn an_event_changed_or_cancelled_since_does_not_move() {
    let event = seen(&alone());
    let mut later = alone();
    later["summary"] = json!("Dentist, later");
    let _server = serve(move |_| Reply::json(200, &later));
    assert!(
        google()
            .ways_of(&event)
            .unwrap_err()
            .is::<crate::calendar::Changed>()
    );
    let mut cancelled = alone();
    cancelled["status"] = json!("cancelled");
    let _server = serve(move |_| Reply::json(200, &cancelled));
    assert!(google().ways_of(&event).unwrap_err().is::<Gone>());
}

#[test]
fn an_event_is_moved_without_telling_anyone() {
    let event = seen(&alone());
    let server = serve(|_| Reply::json(200, &alone()));
    let moved = google()
        .moved(&event, "team@group.calendar.google.com")
        .unwrap();
    assert_eq!(moved.calendar, "team@group.calendar.google.com");
    assert_eq!(moved.id, "e1");
    let asked = &sent(&server)[0];
    assert_eq!(asked.method, "POST");
    assert_eq!(
        asked.path,
        "/calendar/v3/calendars/ana%40example.com/events/e1/move\
         ?destination=team%40group.calendar.google.com&sendUpdates=none"
    );
    assert_eq!(asked.header("content-length"), Some("0"));
}

#[test]
fn a_repeating_event_moves_whole_unless_one_of_its_times_has_guests() {
    let event = seen(&one_time());
    let ways = |other: Value| {
        let _server = serve(move |asked| match asked.path.contains("iCalUID=") {
            true => Reply::json(200, &json!({"items": [alone(), other]})),
            false => Reply::json(200, &one_time()),
        });
        google().ways_of(&event).unwrap()
    };
    let whole = ways(one_time());
    assert_eq!((whole.moved, whole.copied), (None, Some(Stays::Repeats)));
    let mut met = one_time();
    met["attendees"] = json!([{"email": "leo@example.com"}]);
    assert_eq!(ways(met).moved, Some(Stays::Guests));
    let server = serve(|asked| match asked.path.contains("iCalUID=") {
        true => Reply::json(200, &json!({"items": [alone()]})),
        false => Reply::json(200, &alone()),
    });
    let moved = google().moved(&event, "team").unwrap();
    assert!(sent(&server)[0].path.contains("/events/e1/move?"));
    // This time of it is what is changed after.
    assert_eq!(moved.id, "e1_20261222T090000Z");
    assert_eq!(moved.series.as_deref(), Some("e1"));
}

#[test]
fn a_move_whose_answer_got_lost_is_looked_for_and_not_asked_again() {
    let event = seen(&alone());
    for (there, is_moved) in [(200, true), (404, false), (500, false)] {
        let server = serve(move |asked| match (asked.method.as_str(), there) {
            ("POST", _) => Reply::status(502),
            _ if !asked.path.contains("/team/") => Reply::json(200, &alone()),
            (_, 200) => Reply::json(200, &alone()),
            _ => Reply::status(there),
        });
        match google().moved(&event, "team") {
            Ok(moved) => assert!(is_moved && moved.calendar == "team"),
            Err(error) => assert!(!is_moved && error.is::<Unsure>(), "{there}"),
        }
        assert_eq!(sent(&server).len(), 1);
        assert!(server.log()[2].path.contains("/calendars/team/events/e1"));
    }
}

#[test]
fn a_copy_whose_answer_got_lost_is_found_by_its_own_id_or_not_at_all() {
    let mut free = alone();
    free["transparency"] = json!("transparent");
    free["visibility"] = json!("private");
    let event = seen(&free);
    let mut copy = free.clone();
    copy["id"] = json!("0a1b2c3d");
    for there in [200, 404, 500] {
        let copy = copy.clone();
        let server = serve(move |asked| match (asked.method.as_str(), there) {
            ("POST", _) => Reply::status(502),
            (_, 200) => Reply::json(200, &copy),
            _ => Reply::status(there),
        });
        match google().copied("team", &draft(&event)) {
            Ok(copy) => assert_eq!((copy.id.as_str(), there), ("0a1b2c3d", 200)),
            Err(error) => assert!(there != 200 && error.is::<Unsure>()),
        }
        let sent = sent(&server);
        let ids: Vec<Value> = sent
            .iter()
            .map(|asked| asked.json()["id"].clone())
            .collect();
        assert_eq!(ids, ["0a1b2c3d", "0a1b2c3d"]);
        assert_eq!(sent[0].json()["transparency"], "transparent");
        assert_eq!(sent[0].json()["visibility"], "private");
    }
    let server = serve(|_| Reply::status(403));
    let refused = google().copied("team", &draft(&event)).unwrap_err();
    assert!(refused.is::<NotAllowed>() && sent(&server).len() == 1);
}

/// Google with `items` on the first calendar, the whole of a series first. Moved, they are on
/// the other as `loses` leaves them. A change there is answered with `patches`, and made when
/// that is 200. The other calendar gives its events a reminder an hour before.
fn moving(items: Vec<Value>, loses: fn(&mut Value), patches: u16) -> Server {
    let there = std::sync::Mutex::new(items);
    let is_moved = std::sync::atomic::AtomicBool::new(false);
    serve(move |asked| {
        let mut there = there.lock().unwrap();
        let path = asked.path.split('?').next().unwrap();
        if path.contains("/calendarList/") {
            let usual = json!([{"method": "popup", "minutes": 60}]);
            return Reply::json(200, &json!({"defaultReminders": usual}));
        }
        if asked.method == "POST" {
            assert!(path.ends_with("/events/e1/move"));
            there.iter_mut().for_each(loses);
            is_moved.store(true, std::sync::atomic::Ordering::SeqCst);
            return Reply::json(200, &there[0]);
        }
        let is_there = is_moved.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(path.contains("/calendars/team/"), is_there, "{path}");
        if path.ends_with("/events") {
            return Reply::json(200, &json!({"items": *there}));
        }
        let id = path.rsplit('/').next().unwrap();
        let Some(item) = there.iter_mut().find(|item| item["id"] == id) else {
            return Reply::status(404);
        };
        if asked.method == "PATCH" {
            // The title is no part of what the move takes.
            let is_put_back = asked.json()["summary"].is_null();
            assert!(!is_put_back || asked.path.ends_with("?sendUpdates=none"));
            if patches != 200 {
                return Reply::status(patches);
            }
            for (name, value) in asked.json().as_object().unwrap() {
                item[name] = value.clone();
            }
        }
        Reply::json(200, item)
    })
}

fn without_reminders(item: &mut Value) {
    item["reminders"] = json!({"useDefault": false});
}

fn patches(server: &Server) -> Vec<Value> {
    let sent = sent(server);
    let patches = sent.iter().filter(|asked| asked.method == "PATCH");
    patches.map(Asked::json).collect()
}

fn relocated(event: &Event, draft: &Draft) -> Result<Event> {
    let google = google();
    let way = crate::calendar::moving::Way::Moved;
    crate::calendar::moving::relocate(&google, &google, way, event, "team", draft)
}

#[test]
fn every_reminder_the_move_took_is_written_again() {
    let mut item = alone();
    let all = json!([{"method": "popup", "minutes": 20}, {"method": "email", "minutes": 60}]);
    item["reminders"] = json!({"useDefault": false, "overrides": all});
    let event = seen(&item);
    let server = moving(vec![item.clone()], without_reminders, 200);
    let moved = relocated(&event, &draft(&event)).unwrap();
    assert_eq!(
        (moved.calendar.as_str(), moved.reminder),
        ("team", Some(20))
    );
    assert_eq!(
        patches(&server),
        [json!({"reminders": item["reminders"].clone()})]
    );
}

#[test]
fn nothing_is_written_when_the_move_took_nothing() {
    let mut without = alone();
    without_reminders(&mut without);
    for item in [alone(), without] {
        let event = seen(&item);
        let server = moving(vec![item], |_| {}, 200);
        let moved = relocated(&event, &draft(&event)).unwrap();
        assert_eq!(moved.reminder, event.reminder);
        assert!(patches(&server).is_empty());
    }
}

#[test]
fn the_usual_reminders_stay_the_usual_ones_of_where_it_is() {
    let mut item = alone();
    item["reminders"] = json!({"useDefault": true});
    let mut event = seen(&item);
    // As the list of events says it: what the first calendar gives.
    event.reminder = Some(30);
    let usual = json!({"reminders": {"useDefault": true}});
    let server = moving(vec![item.clone()], without_reminders, 200);
    let moved = relocated(&event, &draft(&event)).unwrap();
    assert_eq!(moved.reminder, Some(60));
    assert_eq!(patches(&server), std::slice::from_ref(&usual));
    // Another change saved with it does not make the old one the event's own.
    let server = moving(vec![item], without_reminders, 200);
    let renamed = Draft {
        title: "Later".into(),
        ..draft(&event)
    };
    let moved = relocated(&event, &renamed).unwrap();
    assert_eq!((moved.title.as_str(), moved.reminder), ("Later", Some(60)));
    assert_eq!(patches(&server), [usual, json!({"summary": "Later"})]);
}

#[test]
fn an_event_without_a_reminder_is_not_given_the_calendars() {
    let mut item = alone();
    without_reminders(&mut item);
    let event = seen(&item);
    let gives = |item: &mut Value| item["reminders"] = json!({"useDefault": true});
    let server = moving(vec![item], gives, 200);
    assert_eq!(relocated(&event, &draft(&event)).unwrap().reminder, None);
    assert_eq!(patches(&server), [json!({"reminders": reminders(vec![])})]);
}

#[test]
fn a_reminder_changed_with_the_move_is_the_one_it_has() {
    let event = seen(&alone());
    for reminder in [Some(5), None] {
        let server = moving(vec![alone()], without_reminders, 200);
        let chosen = Draft {
            reminder,
            ..draft(&event)
        };
        assert_eq!(relocated(&event, &chosen).unwrap().reminder, reminder);
        let last = patches(&server).pop().unwrap();
        let popup = |minutes| json!({"method": "popup", "minutes": minutes});
        let expected = reminders(reminder.map(popup).into_iter().collect());
        assert_eq!(last, json!({"reminders": expected}));
    }
}

#[test]
fn a_reminder_that_cannot_be_written_again_is_said() {
    let event = seen(&alone());
    let _server = moving(vec![alone()], without_reminders, 403);
    let error = relocated(&event, &draft(&event)).unwrap_err();
    let Some(Halfway::NotWritten(now)) = error.downcast_ref() else {
        panic!("{error}")
    };
    assert_eq!((now.calendar.as_str(), now.reminder), ("team", None));
}

#[test]
fn a_series_and_its_times_changed_alone_have_their_reminders_again() {
    let mut other = one_time();
    let all = json!([{"method": "popup", "minutes": 45}]);
    other["reminders"] = json!({"useDefault": false, "overrides": all});
    let event = seen(&other);
    let server = moving(vec![alone(), other.clone()], without_reminders, 200);
    let moved = relocated(&event, &draft(&event)).unwrap();
    assert_eq!(
        (moved.id.as_str(), moved.reminder),
        ("e1_20261222T090000Z", Some(45))
    );
    assert_eq!(
        patches(&server),
        [
            json!({"reminders": alone()["reminders"]}),
            json!({"reminders": other["reminders"]})
        ]
    );
}

#[test]
fn available_and_private_are_written_again_too() {
    let mut item = alone();
    item["transparency"] = json!("transparent");
    item["visibility"] = json!("private");
    let event = seen(&item);
    let loses = |item: &mut Value| {
        item.as_object_mut().unwrap().remove("transparency");
        item.as_object_mut().unwrap().remove("visibility");
    };
    let server = moving(vec![item], loses, 200);
    let moved = relocated(&event, &draft(&event)).unwrap();
    assert!(moved.free && moved.marked_private);
    assert_eq!(
        patches(&server),
        [json!({"transparency": "transparent", "visibility": "private"})]
    );
}
