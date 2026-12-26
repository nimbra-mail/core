use super::*;
use crate::calendar::Service;
use crate::calendar::api::for_tests;
use crate::fetching::serve::{Asked, Reply, Server};

fn zoho() -> Zoho {
    Zoho(for_tests(Service::Zoho), Default::default())
}

fn alone() -> Value {
    json!({
        "uid": "05bc@zoho.com", "title": "Dentist", "location": "Dr. Zupan",
        "role": "organizer", "organizer": "ana@example.com", "etype": "EVENT",
        "description": "", "isallday": false, "isprivate": false, "transparency": 0,
        "has_attachment": false, "color": "", "etag": "15",
        "reminders": [{"minutes": "-10", "action": "popup"}],
        "dateandtime": {
            "timezone": zone(),
            "start": "20261222T090000Z", "end": "20261222T100000Z",
        },
    })
}

fn seen(item: &Value) -> Event {
    zoho().read("old", item).unwrap()
}

fn serve(answer: impl Fn(&Asked) -> Reply + Send + 'static) -> Server {
    let server = Server::start(&["calendar.zoho.com"]);
    server.handle(move |asked| Some(answer(asked)));
    server
}

fn posts(server: &Server) -> Vec<Asked> {
    let mut log = server.log();
    log.retain(|asked| asked.method == "POST");
    log
}

#[test]
fn what_a_copy_would_lose_is_named_and_the_move_keeps_it() {
    let ways = |field: &str, value: Value| {
        let mut item = alone();
        item[field] = value;
        let event = seen(&item);
        let _server = serve(move |_| Reply::json(200, &json!({"events": [item]})));
        zoho().ways_of(&event).unwrap()
    };
    let nothing = Ways {
        moved: None,
        copied: None,
    };
    assert_eq!(ways("transparency", json!(1)), nothing);
    assert_eq!(ways("isprivate", json!(true)), nothing);
    assert_eq!(
        ways("richtext_description", json!("<div><br></div>")),
        nothing
    );
    for (field, value, lost) in [
        ("has_attachment", json!(true), Stays::Files),
        ("has_attachment", Value::Null, Stays::Files),
        ("color", json!("#E574B0"), Stays::Color),
        ("conference", json!("zmeeting"), Stays::Video),
        (
            "richtext_description",
            json!("<ul><li>a</li></ul>"),
            Stays::Notes,
        ),
        ("url", json!("https://example.com"), Stays::Details),
        (
            "reminders",
            json!([{"minutes": "-10", "action": "email"}]),
            Stays::Details,
        ),
    ] {
        let ways = ways(field, value);
        assert_eq!((ways.moved, ways.copied), (None, Some(lost)), "{field}");
    }
    let rule = json!("FREQ=DAILY;INTERVAL=1");
    assert_eq!(ways("rrule", rule), Ways::none(Stays::Repeats));
}

#[test]
fn an_event_is_moved_by_zoho_once() {
    let event = seen(&alone());
    let server = serve(|_| Reply::json(200, &json!({"events": [alone()]})));
    let moved = zoho().moved(&event, "new").unwrap();
    assert_eq!(
        (moved.calendar.as_str(), moved.id.as_str()),
        ("new", "05bc@zoho.com")
    );
    let asked = &posts(&server)[0];
    assert_eq!(
        asked.path,
        "/api/v1/calendars/old/events/05bc%40zoho.com?destinationcaluid=new"
    );
    // Its answer lost, it is looked for where it was to go.
    for is_there in [true, false] {
        let server = serve(move |asked| match asked.method.as_str() {
            "POST" => Reply::status(502),
            _ if is_there || !asked.path.contains("/new/") => {
                Reply::json(200, &json!({"events": [alone()]}))
            }
            _ => Reply::json(200, &json!({"events": []})),
        });
        match zoho().moved(&event, "new") {
            Ok(_) => assert!(is_there),
            Err(error) => assert!(!is_there && error.is::<Unsure>()),
        }
        assert_eq!(posts(&server).len(), 1);
        assert!(server.log()[2].path.contains("/calendars/new/events"));
    }
}

#[test]
fn a_copy_whose_answer_got_lost_is_not_taken_for_one_that_looks_the_same() {
    let event = seen(&alone());
    let draft = Draft {
        key: "0a1b".into(),
        ..Draft::of(&event)
    };
    let server = serve(|asked| match asked.method.as_str() {
        "POST" => Reply::status(502),
        _ => Reply::json(200, &json!({"events": [alone()]})),
    });
    let error = zoho().copied("new", &draft).unwrap_err();
    assert!(error.is::<Unsure>());
    assert_eq!(server.requests(), 1);
    // Longer than Zoho takes, it would be cut.
    let long = Draft {
        notes: "a".repeat(LONGEST_NOTES + 1),
        ..draft
    };
    assert!(zoho().copied("new", &long).unwrap_err().is::<NotAllowed>());
    assert_eq!(server.requests(), 1);
}

/// Zoho with `item` on the first calendar. Moved, it is on the other as `loses` leaves it. A
/// change there is answered with `patches`, and made when that is 200.
fn moving(item: Value, loses: fn(&mut Value), patches: u16) -> Server {
    let there = std::sync::Mutex::new(item);
    serve(move |asked| {
        let mut item = there.lock().unwrap();
        match asked.method.as_str() {
            "POST" => loses(&mut item),
            "PATCH" if patches != 200 => return Reply::status(patches),
            "PATCH" => {
                assert!(asked.path.contains("/calendars/new/"));
                let data = eventdata(asked);
                assert!(data.get("notify_attendee").is_none(), "nobody hears");
                // Zoho takes away the reminders that are not said again.
                item["reminders"] = json!([]);
                for (name, value) in data.as_object().unwrap() {
                    item[name] = value.clone();
                }
            }
            _ => {}
        }
        Reply::json(200, &json!({"events": [*item]}))
    })
}

fn eventdata(asked: &Asked) -> Value {
    let url = url::Url::parse(&format!("https://calendar.zoho.com{}", asked.path)).unwrap();
    let (_, data) = url
        .query_pairs()
        .find(|(name, _)| name == "eventdata")
        .unwrap();
    serde_json::from_str(&data).unwrap()
}

fn patches(server: &Server) -> Vec<Value> {
    let log = server.log();
    let patches = log.iter().filter(|asked| asked.method == "PATCH");
    patches.map(eventdata).collect()
}

fn without_reminders(item: &mut Value) {
    item["reminders"] = json!([]);
}

fn relocated(event: &Event, draft: &Draft) -> Result<Event> {
    let zoho = zoho();
    let way = crate::calendar::moving::Way::Moved;
    crate::calendar::moving::relocate(&zoho, &zoho, way, event, "new", draft)
}

#[test]
fn every_reminder_the_move_took_is_written_again() {
    let mut item = alone();
    item["reminders"] = json!([
        {"minutes": "-20", "action": "popup"}, {"minutes": "-60", "action": "email"},
        {"minutes": "+5", "action": "email"}]);
    let event = seen(&item);
    let server = moving(item, without_reminders, 200);
    let moved = relocated(&event, &Draft::of(&event)).unwrap();
    assert_eq!((moved.calendar.as_str(), moved.reminder), ("new", Some(20)));
    let all = json!([
        {"minutes": -20, "action": "popup"}, {"minutes": -60, "action": "email"},
        {"minutes": 5, "action": "email"}]);
    assert_eq!(
        patches(&server),
        [json!({"uid": "05bc@zoho.com", "reminders": all})]
    );
}

#[test]
fn nothing_is_written_when_the_move_took_nothing() {
    let mut without = alone();
    without_reminders(&mut without);
    for item in [alone(), without] {
        let event = seen(&item);
        let server = moving(item, |_| {}, 200);
        let moved = relocated(&event, &Draft::of(&event)).unwrap();
        assert_eq!(moved.reminder, event.reminder);
        assert!(patches(&server).is_empty());
    }
}

#[test]
fn a_reminder_changed_with_the_move_is_the_one_it_has() {
    let event = seen(&alone());
    for reminder in [Some(5), None] {
        let server = moving(alone(), without_reminders, 200);
        let chosen = Draft {
            reminder,
            ..Draft::of(&event)
        };
        assert_eq!(relocated(&event, &chosen).unwrap().reminder, reminder);
        let last = patches(&server).pop().unwrap();
        let popup = |minutes: u32| json!([{"minutes": -i64::from(minutes), "action": "popup"}]);
        assert_eq!(last.get("reminders"), reminder.map(popup).as_ref());
    }
}

#[test]
fn a_reminder_that_cannot_be_written_again_is_said() {
    let event = seen(&alone());
    let _server = moving(alone(), without_reminders, 403);
    let error = relocated(&event, &Draft::of(&event)).unwrap_err();
    let Some(Halfway::NotWritten(now)) = error.downcast_ref() else {
        panic!("{error}")
    };
    assert_eq!((now.calendar.as_str(), now.reminder), ("new", None));
}

#[test]
fn available_and_private_are_written_again_with_the_reminders() {
    let mut item = alone();
    item["transparency"] = json!(1);
    item["isprivate"] = json!(true);
    let event = seen(&item);
    let loses = |item: &mut Value| {
        item["transparency"] = json!(0);
        item["isprivate"] = json!(false);
    };
    let server = moving(item, loses, 200);
    let moved = relocated(&event, &Draft::of(&event)).unwrap();
    assert!(moved.free && moved.marked_private);
    assert_eq!(moved.reminder, Some(10));
    let data = &patches(&server)[0];
    assert_eq!(
        (&data["transparency"], &data["isprivate"]),
        (&json!(1), &json!(true))
    );
}

#[test]
fn an_available_event_goes_where_that_cannot_be_said_without_another_write() {
    let mut item = alone();
    item["transparency"] = json!(1);
    // What is known of a calendar is kept from one test to another: this one has its own.
    let there = item.clone();
    let server = serve(move |asked| match asked.path.contains("/events") {
        true => Reply::json(200, &json!({"events": [there]})),
        false => Reply::json(
            200,
            &json!({"calendars": [{"uid": "aside", "name": "Aside", "privilege": "owner",
                "category": "own", "include_infreebusy": false}]}),
        ),
    });
    let event = seen(&item);
    assert!(event.free);
    let zoho = zoho();
    let way = crate::calendar::moving::Way::Moved;
    let draft = Draft::of(&event);
    let moved =
        crate::calendar::moving::relocate(&zoho, &zoho, way, &event, "aside", &draft).unwrap();
    assert!(!moved.free && !moved.can_set_free);
    assert_eq!(moved.reminder, Some(10));
    assert!(patches(&server).is_empty());
}
