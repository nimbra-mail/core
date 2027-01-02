use super::*;
use crate::calendar::Service;
use crate::calendar::api::for_tests;
use crate::fetching::serve::{Asked, Reply, Server};

fn microsoft() -> Microsoft {
    Microsoft(for_tests(Service::Microsoft))
}

fn alone() -> Value {
    json!({
        "id": "m1", "type": "singleInstance", "iCalUId": "m1", "subject": "Dentist",
        "start": {"dateTime": "2026-12-22T09:00:00.0000000", "timeZone": "UTC"},
        "end": {"dateTime": "2026-12-22T10:00:00.0000000", "timeZone": "UTC"},
        "isAllDay": false, "isCancelled": false, "isOrganizer": true, "attendees": [],
        "location": {"displayName": "Dr. Zupan", "locationType": "default", "address": {}},
        "locations": [{"displayName": "Dr. Zupan", "locationType": "default"}],
        "body": {"contentType": "text", "content": ""},
        "isOnlineMeeting": false, "onlineMeeting": null, "onlineMeetingUrl": null,
        "showAs": "busy", "sensitivity": "normal", "importance": "normal",
        "hasAttachments": false, "categories": [], "recurrence": null,
        "originalStartTimeZone": "UTC", "originalEndTimeZone": "UTC",
        "isReminderOn": true, "reminderMinutesBeforeStart": 15,
    })
}

fn seen(item: &Value) -> Event {
    microsoft().read("old", item).unwrap()
}

fn serve(answer: impl Fn(&Asked) -> Reply + Send + 'static) -> Server {
    let server = Server::start(&["graph.microsoft.com"]);
    server.handle(move |asked| Some(answer(asked)));
    server
}

fn ways(item: Value, html: &'static str) -> Ways {
    let event = seen(&item);
    let _server = serve(move |asked| {
        let is_html = asked
            .header("prefer")
            .is_some_and(|prefer| prefer.contains("\"html\""));
        Reply::json(
            200,
            &match is_html {
                true => json!({"body": {"contentType": "html", "content": html}}),
                false => item.clone(),
            },
        )
    });
    microsoft().ways_of(&event).unwrap()
}

#[test]
fn what_a_copy_would_lose_is_named() {
    let with = |field: &str, value: Value| {
        let mut item = alone();
        item[field] = value;
        ways(item, "<html><body></body></html>").copied
    };
    assert_eq!(with("showAs", json!("busy")), None);
    assert_eq!(with("showAs", json!("free")), None);
    assert_eq!(with("sensitivity", json!("private")), None);
    let person = |email: &str| json!([{"emailAddress": {"address": email}, "type": "required"}]);
    assert_eq!(with("attendees", person("ana@example.com")), None);
    let mut room = person("room@example.com");
    room[0]["type"] = json!("resource");
    for (field, value, lost) in [
        ("hasAttachments", json!(true), Stays::Files),
        ("hasAttachments", Value::Null, Stays::Files),
        ("categories", json!(["Red category"]), Stays::Color),
        ("isOnlineMeeting", json!(true), Stays::Video),
        ("showAs", json!("oof"), Stays::Details),
        ("showAs", json!("tentative"), Stays::Details),
        ("sensitivity", json!("confidential"), Stays::Details),
        ("sensitivity", json!("personal"), Stays::Details),
        ("importance", json!("high"), Stays::Details),
        (
            "originalStartTimeZone",
            json!("Tokyo Standard Time"),
            Stays::Details,
        ),
        (
            "location",
            json!({"displayName": "Dr. Zupan", "address": {"city": "Ljubljana"}}),
            Stays::Details,
        ),
        ("attendees", room, Stays::Guests),
        ("type", json!("occurrence"), Stays::Repeats),
    ] {
        assert_eq!(with(field, value), Some(lost), "{field}");
    }
    assert!(ways(alone(), "").moved.is_some(), "Graph moves none");
}

#[test]
fn a_picture_in_the_notes_keeps_the_event_where_it_is() {
    let picture = "<html><body><img src=\"cid:1\"></body></html>";
    assert_eq!(ways(alone(), picture).copied, Some(Stays::Notes));
}

#[test]
fn a_copy_is_only_ever_found_by_its_name() {
    let event = seen(&alone());
    let draft = Draft {
        key: "0a1b".into(),
        ..Draft::of(&event)
    };
    // The same event to look at, which the user had there already.
    for (name, is_found) in [("0a1b", true), ("another", false)] {
        let server = serve(move |asked| match asked.method.as_str() {
            "POST" => Reply::status(504),
            _ => {
                let mut there = alone();
                there["transactionId"] = json!(name);
                Reply::json(200, &json!({"value": [there]}))
            }
        });
        match microsoft().copied("new", &draft) {
            Ok(copy) => assert!(is_found && copy.calendar == "new"),
            Err(error) => assert!(!is_found && error.is::<Unsure>()),
        }
        let mut posts = server.log();
        posts.retain(|asked| asked.method == "POST");
        assert_eq!(posts.len(), 2);
        assert!(
            posts
                .iter()
                .all(|post| post.json()["transactionId"] == "0a1b")
        );
    }
}
