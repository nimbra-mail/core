use std::sync::Mutex;

use super::super::{Answer, When};
use super::*;
use chrono::{DateTime, Utc};

fn when(hour: u32) -> When {
    When::At(format!("2026-12-22T{hour:02}:00:00Z").parse().unwrap())
}

fn event() -> Event {
    Event {
        id: "one".into(),
        account: "a".into(),
        calendar: "old".into(),
        uid: "one@example.com".into(),
        series: None,
        original: None,
        changed_alone: false,
        title: "Dentist".into(),
        start: when(9),
        end: when(10),
        place: "Dr. Zupan".into(),
        notes: "Bring\nthe card".into(),
        join: None,
        page: None,
        made_by: None,
        organizer: None,
        guests: Vec::new(),
        mine: true,
        can_change: true,
        answer: None,
        free: false,
        private: false,
        marked_private: false,
        can_set_free: true,
        can_set_private: true,
        reminder: Some(10),
        color: None,
    }
}

fn draft() -> Draft {
    Draft {
        key: "0a1b".into(),
        ..Draft::of(&event())
    }
}

const FREE: Ways = Ways {
    moved: None,
    copied: None,
};

/// A provider that answers as told, and notes what it was asked.
#[derive(Default)]
struct Told {
    asked: Mutex<Vec<&'static str>>,
    /// Its answers to `ways`, the last one again and again.
    ways: Vec<fn() -> Result<Ways>>,
    moves: Option<fn() -> Result<()>>,
    updates: Option<fn() -> Result<()>>,
    copies: Option<fn(&mut Event) -> Result<()>>,
    deletes: Option<fn() -> Result<()>>,
}

impl Told {
    fn note(&self, what: &'static str) -> usize {
        let mut asked = self.asked.lock().unwrap();
        asked.push(what);
        asked.iter().filter(|one| **one == what).count() - 1
    }

    /// What was changed there.
    fn changes(&self) -> Vec<&'static str> {
        let mut asked = self.asked.lock().unwrap().clone();
        asked.retain(|what| *what != "ways");
        asked
    }
}

fn written(event: &Event, calendar: &str, draft: &Draft) -> Event {
    Event {
        calendar: calendar.into(),
        title: draft.title.clone(),
        start: draft.start,
        end: draft.end,
        ..event.clone()
    }
}

impl Provider for Told {
    fn busy(
        &self,
        _: &[String],
        _: DateTime<Utc>,
        _: DateTime<Utc>,
    ) -> Result<Vec<crate::calendar::busy::Seen>> {
        unreachable!()
    }

    fn calendars(&self) -> Result<Vec<Calendar>> {
        unreachable!()
    }
    fn events(&self, _: &str, _: DateTime<Utc>, _: DateTime<Utc>) -> Result<Vec<Event>> {
        unreachable!()
    }
    fn create(&self, _: &str, _: &Draft) -> Result<Event> {
        unreachable!("a copy has to be certain")
    }
    fn search(
        &self,
        _: &str,
        _: &crate::calendar::search::Asked,
    ) -> Result<crate::calendar::search::Found> {
        unreachable!()
    }
    fn repeats(&self, _: &Event) -> Result<crate::calendar::Repeats> {
        unreachable!()
    }
    fn update(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        assert_eq!(times, Times::This);
        self.note("update");
        self.updates.map_or(Ok(()), |update| update())?;
        Ok(written(event, &event.calendar, draft))
    }
    fn delete(&self, event: &Event, times: Times) -> Result<()> {
        assert_eq!((event.id.as_str(), times), ("one", Times::This));
        self.note("delete");
        self.deletes.map_or(Ok(()), |delete| delete())
    }
    fn answer(&self, _: &Event, _: Answer, _: Times) -> Result<()> {
        unreachable!()
    }
    fn create_calendar(&self, _: &str) -> Result<Calendar> {
        unreachable!()
    }
    fn delete_calendar(&self, _: &str) -> Result<()> {
        unreachable!()
    }
    fn ways(&self, _: &Event) -> Result<Ways> {
        let at = self.note("ways");
        let answer = self.ways.get(at).or(self.ways.last());
        answer.map_or(Ok(FREE), |answer| answer())
    }
    fn move_to(&self, event: &Event, calendar: &str) -> Result<Event> {
        self.note("move");
        self.moves.map_or(Ok(()), |moves| moves())?;
        Ok(written(event, calendar, &Draft::of(event)))
    }
    fn copy(&self, event: &Event, calendar: &str, draft: &Draft) -> Result<Event> {
        self.note("copy");
        assert!(draft.key == "0a1b" && draft.repeat.is_none() && !draft.video);
        let mut copy = written(event, calendar, draft);
        copy.id = "two".into();
        self.copies.map_or(Ok(()), |copies| copies(&mut copy))?;
        Ok(copy)
    }
}

fn gone() -> Result<Ways> {
    Err(Gone.into())
}

fn copied(from: &Told, to: &Told) -> Result<Event> {
    relocate(from, to, Way::Copied, &event(), "new", &draft())
}

#[test]
fn a_copy_is_made_before_the_event_is_deleted() {
    let (from, to) = (Told::default(), Told::default());
    let copy = copied(&from, &to).unwrap();
    assert_eq!((copy.id.as_str(), copy.calendar.as_str()), ("two", "new"));
    assert_eq!(
        (to.changes(), from.changes()),
        (vec!["copy"], vec!["delete"])
    );
    // It is looked at again in between.
    assert_eq!(*from.asked.lock().unwrap(), ["ways", "ways", "delete"]);
}

#[test]
fn nothing_is_deleted_without_a_copy_that_is_certain() {
    let refusals: [fn(&mut Event) -> Result<()>; 3] = [
        |_| Err(Unsure.into()),
        |_| Err(NotAllowed.into()),
        |_| Err(crate::mail::Offline.into()),
    ];
    for copies in refusals {
        let from = Told::default();
        let to = Told {
            copies: Some(copies),
            ..Told::default()
        };
        let error = copied(&from, &to).unwrap_err();
        assert!(!error.is::<Halfway>(), "{error}");
        // Asked for once: a lost answer makes no second one.
        assert_eq!((to.changes(), from.changes()), (vec!["copy"], vec![]));
    }
}

#[test]
fn a_copy_that_lacks_something_leaves_the_event_where_it_was() {
    let cuts: [fn(&mut Event) -> Result<()>; 6] = [
        |copy| {
            copy.notes.truncate(5);
            Ok(())
        },
        |copy| {
            copy.place.clear();
            Ok(())
        },
        |copy| {
            copy.reminder = None;
            Ok(())
        },
        |copy| {
            copy.free = true;
            Ok(())
        },
        |copy| {
            copy.marked_private = true;
            Ok(())
        },
        |copy| {
            copy.title = "Another".into();
            Ok(())
        },
    ];
    for copies in cuts {
        let from = Told::default();
        let to = Told {
            copies: Some(copies),
            ..Told::default()
        };
        let error = copied(&from, &to).unwrap_err();
        assert!(matches!(error.downcast_ref(), Some(Halfway::Both(_))));
        assert!(from.changes().is_empty());
    }
    // Whether the user is available cannot be said there: nothing is lost.
    let to = Told {
        copies: Some(|copy| {
            copy.free = !copy.free;
            copy.can_set_free = false;
            Ok(())
        }),
        ..Told::default()
    };
    let from = Told::default();
    assert!(copied(&from, &to).is_ok());
    assert_eq!(from.changes(), ["delete"]);
    // Spaces kept otherwise are nothing lost.
    let to = Told {
        copies: Some(|copy| {
            copy.notes = "Bring\r\n\r\nthe card ".into();
            Ok(())
        }),
        ..Told::default()
    };
    assert!(copied(&Told::default(), &to).is_ok());
}

#[test]
fn an_event_changed_while_it_was_copied_is_not_deleted() {
    let since: [fn() -> Result<Ways>; 3] = [
        || Err(Changed.into()),
        || Ok(Ways::none(Stays::Guests)),
        || Err(crate::mail::Offline.into()),
    ];
    for since in since {
        let from = Told {
            ways: vec![|| Ok(FREE), since],
            ..Told::default()
        };
        let error = copied(&from, &Told::default()).unwrap_err();
        assert!(matches!(error.downcast_ref(), Some(Halfway::Both(_))));
        assert!(from.changes().is_empty());
    }
    // Deleted by someone meanwhile, it is where it was to go and nowhere else.
    let from = Told {
        ways: vec![|| Ok(FREE), gone],
        ..Told::default()
    };
    assert!(copied(&from, &Told::default()).is_ok());
    assert!(from.changes().is_empty());
}

#[test]
fn an_event_that_could_not_be_deleted_is_said_to_be_on_both() {
    let from = Told {
        deletes: Some(|| Err(NotAllowed.into())),
        ..Told::default()
    };
    let error = copied(&from, &Told::default()).unwrap_err();
    assert!(matches!(error.downcast_ref(), Some(Halfway::Both(copy)) if copy.id == "two"));
}

#[test]
fn a_delete_whose_answer_got_lost_is_looked_at() {
    let then = |then: fn() -> Result<Ways>| {
        let from = Told {
            ways: vec![|| Ok(FREE), || Ok(FREE), then],
            deletes: Some(|| Err(Unsure.into())),
            ..Told::default()
        };
        copied(&from, &Told::default())
    };
    assert!(then(gone).is_ok());
    let there = then(|| Ok(FREE)).unwrap_err();
    assert!(matches!(there.downcast_ref(), Some(Halfway::Both(_))));
    let unknown = then(|| Err(crate::mail::Offline.into())).unwrap_err();
    assert!(matches!(
        unknown.downcast_ref(),
        Some(Halfway::MaybeBoth(_))
    ));
}

#[test]
fn what_would_be_lost_or_changed_since_is_refused_before_anything_is_done() {
    let refusals: [fn() -> Result<Ways>; 3] = [
        || Ok(Ways::none(Stays::Files)),
        || Err(Changed.into()),
        gone,
    ];
    for refusal in refusals {
        for way in [Way::Moved, Way::Copied] {
            let from = Told {
                ways: vec![refusal],
                ..Told::default()
            };
            let to = Told::default();
            assert!(relocate(&from, &to, way, &event(), "new", &draft()).is_err());
            assert!(from.changes().is_empty() && to.changes().is_empty());
        }
    }
}

#[test]
fn a_move_goes_first_and_the_other_changes_after() {
    let moved = |from: &Told, draft: &Draft| {
        relocate(from, &Told::default(), Way::Moved, &event(), "new", draft)
    };
    let from = Told::default();
    assert_eq!(moved(&from, &draft()).unwrap().calendar, "new");
    assert_eq!(from.changes(), ["move"]);
    let renamed = Draft {
        title: "Dentist, moved".into(),
        ..draft()
    };
    let from = Told::default();
    let event = moved(&from, &renamed).unwrap();
    assert_eq!(
        (event.calendar.as_str(), event.title),
        ("new", renamed.title.clone())
    );
    assert_eq!(from.changes(), ["move", "update"]);
    // Refused or not known to have moved, nothing else is done.
    let from = Told {
        moves: Some(|| Err(Unsure.into())),
        ..Told::default()
    };
    assert!(moved(&from, &renamed).unwrap_err().is::<Unsure>());
    assert_eq!(from.changes(), ["move"]);
    // Moved, and the rest refused: it is said where it is now.
    let from = Told {
        updates: Some(|| Err(NotAllowed.into())),
        ..Told::default()
    };
    let error = moved(&from, &renamed).unwrap_err();
    let Some(Halfway::NotWritten(now)) = error.downcast_ref() else {
        panic!("{error}")
    };
    assert_eq!(
        (now.calendar.as_str(), now.title.as_str()),
        ("new", "Dentist")
    );
}

#[test]
fn each_provider_moves_what_it_documents_and_the_rest_is_copied() {
    let calendar = |account: &str, own: bool| Calendar {
        id: "c".into(),
        account: account.into(),
        name: String::new(),
        color: None,
        writable: true,
        primary: false,
        shown: true,
        video: false,
        own,
        answers: own,
        invites: true,
        reminds: Default::default(),
        own_reminders: false,
        deletable: false,
        keeps_private: true,
        keeps_free: true,
    };
    let (mine, shared, other) = (
        calendar("a", true),
        calendar("a", false),
        calendar("b", true),
    );
    use Service::{Google, Microsoft, Zoho};
    for (service, to, expected) in [
        (Google, &mine, Way::Moved),
        (Google, &shared, Way::Moved),
        (Google, &other, Way::Copied),
        (Zoho, &mine, Way::Moved),
        (Zoho, &shared, Way::Copied),
        (Zoho, &other, Way::Copied),
        (Microsoft, &mine, Way::Copied),
    ] {
        assert_eq!(way(service, &mine, to), expected, "{service:?}");
    }
    let mut meeting = event();
    assert_eq!(stays(Google, &meeting), None);
    meeting.series = Some("s".into());
    assert_eq!(stays(Google, &meeting), None);
    assert_eq!(stays(Microsoft, &meeting), Some(Stays::Repeats));
    assert_eq!(stays(Zoho, &meeting), Some(Stays::Repeats));
    meeting.guests.push(Default::default());
    assert_eq!(stays(Google, &meeting), Some(Stays::Guests));
}

#[test]
fn a_private_event_only_goes_where_it_stays_private() {
    let to = |keeps_private| Calendar {
        id: "c".into(),
        account: "a".into(),
        name: String::new(),
        color: None,
        writable: true,
        primary: false,
        shown: true,
        video: false,
        own: false,
        answers: false,
        invites: true,
        reminds: Default::default(),
        own_reminders: false,
        deletable: false,
        keeps_private,
        keeps_free: true,
    };
    let mut event = event();
    assert_eq!(left_out(&event, &to(false)), None);
    event.marked_private = true;
    assert_eq!(left_out(&event, &to(true)), None);
    assert_eq!(left_out(&event, &to(false)), Some(Stays::Details));
}

#[test]
fn notes_with_more_than_text_are_told_from_text() {
    let page =
        |body: &str| format!("<html><head><style>p {{}}</style></head><body>{body}</body></html>");
    for text in ["", "<div>Bring<br>the card</div>", "<p class=\"x\">a</p>"] {
        assert!(is_only_text(&page(text), true), "{text}");
    }
    for more in [
        "<img src=\"cid:1\">",
        "<a href=\"https://x\">x</a>",
        "<b>a</b>",
        "<div style=\"color:red\">a</div>",
    ] {
        assert!(!is_only_text(&page(more), true), "{more}");
    }
    // Outlook writes how an empty note would look.
    let empty = page("<div style=\"font-size:12pt\"><span><br></span></div>");
    assert!(is_only_text(&empty, false) && !is_only_text(&empty, true));
    assert!(!is_only_text(&page("<img src=\"cid:1\">"), false));
    assert!(is_only_text(
        "<head></head><!-- converted from text --><font><span style=\"x\">a</span></font>",
        true
    ));
    // What Exchange makes of text, and what someone did to it since.
    let made = |inside: &str| {
        let head = "<head></head><!-- converted from text -->";
        let look = "<font size=\"2\"><span style=\"font-size:11pt;\"><div class=\"PlainText\">";
        is_only_text(&format!("{head}{look}{inside}</div></span></font>"), true)
    };
    assert!(made("a<br>b"));
    assert!(made(
        "<a href=\"https://x.com/?a=1&amp;b=2\">https://x.com/?a=1&amp;b=2</a>"
    ));
    for more in [
        "<a href=\"https://x.com\">the plan</a>",
        "<span style=\"color:red\">a</span>",
        "<font color=\"red\">a</font>",
        "<div style=\"background:yellow\">a</div>",
        "<span style=\"font-size:18pt\">a</span>",
        "<span style=\"font-weight:bold\">a</span>",
        "<b>a</b>",
    ] {
        assert!(!made(more), "{more}");
    }
}
