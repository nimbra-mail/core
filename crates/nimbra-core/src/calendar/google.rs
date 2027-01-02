//! Google Calendar (API v3), with `calendar.events` and `calendar.calendarlist.readonly`. A
//! sign-in may lack the two others: `calendar.calendars`, for making and deleting calendars,
//! and `calendar.events.freebusy`, for when guests are busy.

use anyhow::{Result, anyhow};
use chrono::{DateTime, Local, NaiveDate, SecondsFormat, Utc};
use html2text::render::RichAnnotation;
use serde_json::{Value, json};

use super::api::{Api, MAX_PAGES, segment, text};
use super::busy::{Seen, by_groups};
use super::moving::is_only_text;
use super::remind::Way;
use super::repeat::from_its_first;
use super::search::{Asked, Found, MOST_SERIES};
use super::{
    Answer, Calendar, Changes, Draft, Event, Gone, Guest, MOST_GUESTS, MOST_NOTES, NotAllowed,
    Provider, Reminds, Service, Times, Unsure, When, series, stretch, twice, zone,
};
use super::{Repeats, anew, colors, knows_who_hears, manage, same_address, short};
use super::{around_first, color, deleted, first, join_in, knows_who_loses, line, link};
use anew::Anew;
use series::{Refused, Rule, Shift};

mod moving;

pub(super) struct Google(pub Api);

/// The most HTML read of an event's notes: far more than `MOST_NOTES` of text needs.
const MOST_HTML: usize = 256 * 1024;

/// The events asked for. Where someone works that day is not one: it is left out.
/// The most people asked about at once.
const MOST_ASKED: usize = 50;

const KINDS: [(&str, &str); 5] = [
    ("eventTypes", "default"),
    ("eventTypes", "focusTime"),
    ("eventTypes", "fromGmail"),
    ("eventTypes", "outOfOffice"),
    ("eventTypes", "birthday"),
];

/// How the id of a calendar made besides someone's own ends. Their own has their address.
const MADE: &str = "@group.calendar.google.com";

impl Google {
    fn event_path(calendar: &str, id: &str) -> String {
        format!("/calendars/{}/events/{}", segment(calendar), segment(id))
    }

    pub(super) fn read(&self, calendar: &str, item: &Value) -> Option<Event> {
        if item["status"] == "cancelled" {
            return None;
        }
        let (start, end) = stretch(when(&item["start"])?, when(&item["end"])?)?;
        let guests: Vec<Guest> = item["attendees"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|guest| guest["resource"] != true && guest["self"] != true)
            .map(person)
            .filter(|guest| !guest.email.is_empty())
            .take(MOST_GUESTS)
            .collect();
        let own = own(item);
        let organizer = item["organizer"]
            .is_object()
            .then(|| person(&item["organizer"]));
        // A program's address is read by nobody, and to the user there is nothing to ask.
        let made_by = Some(person(&item["creator"])).filter(|who| {
            organizer.as_ref().is_some_and(Guest::is_calendar)
                && item["creator"]["self"] != true
                && who.email.contains('@')
                && !who.is_calendar()
                && !who.email.ends_with(".gserviceaccount.com")
        });
        let mine = item["organizer"]["self"] == true;
        // The whole of a repeating event, and none of its times.
        let whole = item["recurrence"].is_array().then(|| item["id"].as_str());
        // One of the user's own can have no title and be marked private.
        let private = item["summary"].is_null() && item["visibility"] == "private" && !mine;
        let kind = item["eventType"].as_str().unwrap_or("default");
        // Google applies it to every time of a series, which is its organizer's to change.
        let is_theirs = item["recurringEventId"].is_string() && !mine;
        let place = line(&item["location"]);
        let notes = short(plain(&text(&item["description"])), MOST_NOTES);
        let video = item["conferenceData"]["entryPoints"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["entryPointType"] == "video")
            .and_then(|entry| entry["uri"].as_str())
            .or_else(|| item["hangoutLink"].as_str())
            .and_then(link);
        Some(Event {
            id: item["id"].as_str()?.to_string(),
            account: self.0.account.clone(),
            calendar: calendar.to_string(),
            uid: text(&item["iCalUID"]),
            series: item["recurringEventId"]
                .as_str()
                .or(whole.flatten())
                .map(String::from),
            original: when(&item["originalStartTime"]),
            changed_alone: false,
            title: line(&item["summary"]),
            start,
            end,
            join: video.or_else(|| join_in(&place, &notes)),
            place,
            notes,
            page: item["htmlLink"].as_str().and_then(link),
            organizer,
            made_by,
            guests,
            mine,
            can_change: whole.is_none() && (mine || item["guestsCanModify"] == true),
            answer: own
                .filter(|_| !mine)
                .map(|own| answer(&own["responseStatus"])),
            free: item["transparency"] == "transparent",
            private,
            marked_private: !private
                && matches!(
                    item["visibility"].as_str(),
                    Some("private" | "confidential")
                ),
            // Time away is always busy, and a birthday never is.
            can_set_free: matches!(kind, "default" | "fromGmail"),
            can_set_private: kind != "birthday" && !is_theirs,
            reminder: REMINDERS.shown(&item["reminders"]["overrides"]),
            color: item["colorId"].as_str().and_then(colors::of_id),
        })
    }

    /// A new event, as Google takes it.
    fn made(&self, calendar: &str, draft: &Draft) -> Value {
        let zone = zone();
        let mut guests: Vec<Value> = draft.guests.iter().map(guest).collect();
        if !guests.is_empty() && self.is_own(calendar) {
            guests.push(self.user());
        }
        let mut body = json!({
            "id": draft.key,
            "summary": draft.title,
            "location": draft.place,
            "description": draft.notes,
            "start": time(draft.start, &zone),
            "end": time(draft.end, &zone),
            "reminders": reminders(REMINDERS.with(&Value::Null, draft.reminder)),
            "attendees": guests,
        });
        if let Some(repeat) = &draft.repeat {
            let rule = repeat.rule(draft.start, Service::Google);
            body["recurrence"] = json!([format!("RRULE:{rule}")]);
        }
        if let Some(id) = draft.color.and_then(colors::id_of) {
            body["colorId"] = json!(id);
        }
        if draft.free {
            body["transparency"] = json!(transparency(true));
        }
        if draft.marked_private {
            body["visibility"] = json!(visibility(true));
        }
        if draft.video {
            body["conferenceData"] = json!({"createRequest": {
                "requestId": draft.key,
                "conferenceSolutionKey": {"type": "hangoutsMeet"},
            }});
        }
        body
    }

    /// Only what changes, in the event as it is `now` at Google: notes it keeps as HTML, and
    /// guests with their answers, are left as they are unless the user touched them.
    fn changed(&self, calendar: &str, changes: &Changes, now: &Value) -> Result<Value> {
        let mut body = json!({});
        if let Some(title) = changes.title {
            body["summary"] = json!(title);
        }
        if let Some((start, end)) = changes.times {
            let zone = now["start"]["timeZone"]
                .as_str()
                .map_or_else(zone, String::from);
            body["start"] = time(start, &zone);
            let zone = now["end"]["timeZone"].as_str().unwrap_or(&zone);
            body["end"] = time(end, zone);
        }
        if let Some(place) = changes.place {
            body["location"] = json!(place);
        }
        if let Some(notes) = changes.notes {
            if !is_plain(&text(&now["description"])) {
                return Err(NotAllowed.into());
            }
            body["description"] = json!(notes);
        }
        if let Some(reminder) = changes.reminder {
            let there = self.reminders_of(calendar, now)?;
            body["reminders"] = reminders(REMINDERS.with(&there, reminder));
        }
        if let Some(color) = changes.color {
            // Without one, it has its calendar's.
            body["colorId"] = json!(color.and_then(colors::id_of));
        }
        if let Some(free) = changes.free {
            body["transparency"] = json!(transparency(free));
        }
        if let Some(marked) = changes.marked_private {
            body["visibility"] = json!(visibility(marked));
        }
        if changes.change_guests() {
            let mut guests = changes.invite(
                &now["attendees"],
                |known| text(&known["email"]),
                |known, optional| known["optional"] = json!(optional),
                guest,
            );
            // Google wants the organizer among the guests, once there are some.
            let named = guests.iter().any(|known| {
                known["self"] == true || same_address(&text(&known["email"]), &self.0.email)
            });
            if !guests.is_empty() && !named && self.is_own(calendar) {
                guests.push(self.user());
            }
            body["attendees"] = json!(guests);
        }
        Ok(body)
    }

    /// Those of an event as it is `now`: its own, or the ones its calendar gives every event,
    /// which a reminder of its own takes it out of.
    fn reminders_of(&self, calendar: &str, now: &Value) -> Result<Value> {
        if !as_the_others(now) {
            return Ok(now["reminders"]["overrides"].clone());
        }
        let path = format!("/users/me/calendarList/{}", segment(calendar));
        match self.0.get(&path, &[]) {
            Ok(mut listed) => Ok(listed["defaultReminders"].take()),
            // Not in the user's list: it gives none.
            Err(error) if error.is::<Gone>() => Ok(Value::Null),
            Err(error) => Err(error),
        }
    }

    /// The account's own calendar, which has its address: in one made besides it, the
    /// calendar itself is its events' organizer.
    fn is_own(&self, calendar: &str) -> bool {
        same_address(calendar, &self.0.email)
    }

    fn user(&self) -> Value {
        json!({"email": self.0.email, "responseStatus": status(Answer::Yes)})
    }

    fn readable(&self, calendar: &str, answer: &Value) -> Result<Event> {
        self.read(calendar, answer)
            .ok_or_else(|| anyhow!("Google's answer was not readable"))
    }

    /// The event as it is by now. `Gone` when it was cancelled, and only then: one that cannot
    /// be read is still there.
    fn there(&self, calendar: &str, now: &Value) -> Result<Event> {
        match now["status"] == "cancelled" {
            true => Err(Gone.into()),
            false => self.readable(calendar, now),
        }
    }

    /// `event` as it is by now. One reminded as its calendar's others are does not say when
    /// that is: it is what it was.
    fn again(&self, event: &Event, now: &Value) -> Result<Event> {
        let mut known = self.there(&event.calendar, now)?;
        if as_the_others(now) {
            known.reminder = event.reminder;
        }
        Ok(known)
    }

    fn with_kept(&self, made: Event, draft: &Draft, answer: &Value) -> Event {
        let listed = answer["attendees"].as_array();
        let listed = listed.filter(|_| answer["attendeesOmitted"] != true);
        let listed: Option<Vec<String>> =
            listed.map(|all| all.iter().map(|guest| text(&guest["email"])).collect());
        super::with_kept(made, draft, &self.0.email, listed.as_deref())
    }

    /// The first time of the repeating event `id`, just made.
    fn first_of(&self, calendar: &str, id: &str, start: When) -> Option<Event> {
        let (from, to) = around_first(start);
        let answer = self.0.get(
            &format!("{}/instances", Self::event_path(calendar, id)),
            &[("timeMin", &stamp(from)), ("timeMax", &stamp(to))],
        );
        let answer = answer.ok()?;
        let times = answer["items"].as_array()?.iter();
        first(times.filter_map(|item| self.read(calendar, item)).collect())
    }

    /// The time of the repeating event `uid` that comes after `now`, else its last one.
    fn next_of(
        &self,
        calendar: &str,
        uid: &str,
        now: DateTime<Utc>,
        wanted: &dyn Fn() -> bool,
    ) -> Result<Option<Event>> {
        let path = format!("/calendars/{}/events", segment(calendar));
        let now = stamp(now);
        for (bound, most) in [("timeMin", "10"), ("timeMax", "2500")] {
            let (mut last, mut page) = (None, String::new());
            for _ in 0..MAX_PAGES {
                if !wanted() {
                    return Ok(None);
                }
                let mut query = vec![
                    ("iCalUID", uid),
                    ("singleEvents", "true"),
                    ("orderBy", "startTime"),
                    ("maxResults", most),
                    (bound, now.as_str()),
                ];
                if !page.is_empty() {
                    query.push(("pageToken", &page));
                }
                let answer = self.0.get(&path, &query)?;
                let items = answer["items"].as_array().into_iter().flatten();
                let mut times = items.filter_map(|item| self.read(calendar, item));
                if bound == "timeMin" {
                    if let Some(next) = times.next() {
                        return Ok(Some(next));
                    }
                } else {
                    last = times.next_back().or(last);
                }
                page = text(&answer["nextPageToken"]);
                if page.is_empty() {
                    break;
                }
            }
            if last.is_some() {
                return Ok(last);
            }
        }
        Ok(None)
    }
}

/// The whole of a repeating event, as it is by now.
struct Whole {
    path: String,
    item: Value,
    event: Event,
}

impl Google {
    fn whole(&self, event: &Event) -> Result<Whole> {
        let path = Self::event_path(&event.calendar, Times::All.id_of(event)?);
        let item = self.0.get(&path, &[])?;
        let known = self.again(event, &item)?;
        names_every_guest(&item)?;
        Ok(Whole {
            path,
            item,
            event: known,
        })
    }

    /// Changes `whole` by `body`, once, and only as it was read. `is_done` says whether a
    /// change whose answer got lost was made.
    fn change_whole(
        &self,
        whole: &Whole,
        tell: &str,
        body: &Value,
        is_done: impl Fn(&Value) -> bool,
    ) -> Result<()> {
        series::surely(
            &whole.item,
            |item| item["etag"].clone(),
            || self.0.get(&whole.path, &[]),
            is_done,
            || {
                let (tell, version) = ([("sendUpdates", tell)], version(&whole.item));
                self.0
                    .ask("PATCH", &whole.path, &tell, &version, Some(body))
            },
        )
    }

    fn update_series(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        // As the user saw it, or changed elsewhere since.
        let one = Self::event_path(&event.calendar, Times::This.id_of(event)?);
        let known = self.again(event, &self.0.get(&one, &[])?)?;
        if Changes::between(event, draft, &known)?.is_none() {
            return Ok(known);
        }
        if !series::choices(Service::Google, event, Some(draft)).contains(&times) {
            return Err(NotAllowed.into());
        }
        let whole = self.whole(event)?;
        series::same_guests(&known, &whole.event)?;
        let original = event.original.ok_or(Refused::Rule)?;
        let zone = zone_of(&whole.item, original)?;
        let shift = series::shift(event, draft, &known, zone)?;
        // From its first time on, that is all of it.
        let is_all = times == Times::All || original == whole.event.start;
        let meant = if is_all { Times::All } else { Times::Following };
        let alone = match series::lost(None, event, draft, meant) {
            Some(0) => None,
            _ => self.changed_alone(event)?,
        };
        series::agrees(series::lost(alone.as_deref(), event, draft, meant), draft)?;
        let mut wanted = series::for_whole(event, draft, &whole.event);
        if is_all {
            let mut rule = None;
            if let Some(shift) = &shift {
                (wanted.start, wanted.end) = shift.times(whole.event.start)?;
                let was = only_rule(&whole.item, &[])?;
                let is = was.moved(whole.event.start, original, shift)?;
                rule = (is != was).then_some(is);
            }
            let changes = Changes::between(&whole.event, &wanted, &whole.event)?;
            let mut body = self.changed(&event.calendar, &changes, &whole.item)?;
            if let Some(rule) = &rule {
                body["recurrence"] = json!([format!("RRULE:{rule}")]);
            }
            self.change_whole(&whole, tell(&changes), &body, |now| {
                self.again(event, now)
                    .is_ok_and(|now| series::has_all(&whole.event, &wanted, &now))
                    && rule.as_ref().is_none_or(|rule| has_rule(now, rule))
            })?;
        } else {
            let was = only_rule(&whole.item, &[])?;
            let mut rule = was.from(whole.event.start, original, zone)?;
            let old = (whole.event.start, whole.event.end);
            let times = match &shift {
                Some(shift) => {
                    rule = rule.moved(original, original, shift)?;
                    shift.times(original)?
                }
                None => Shift::between(old, old, zone)?.times(original)?,
            };
            let new = New {
                cut: original,
                wanted: &wanted,
                times,
                rule: Some(rule),
                asks_again: shift.is_some(),
            };
            self.split(event, &whole, new)?;
        }
        Ok(Event {
            title: draft.title.clone(),
            start: draft.start,
            end: draft.end,
            place: draft.place.clone(),
            notes: draft.notes.clone(),
            guests: draft.guests.clone(),
            reminder: draft.reminder,
            color: draft.color,
            free: draft.free,
            marked_private: draft.marked_private,
            ..known
        })
    }

    /// How the event `item`, first at `first`, repeats.
    fn repeats_of(&self, item: &Value, first: When) -> Repeats {
        let Some(lines) = item["recurrence"].as_array() else {
            return Repeats::Once;
        };
        let read = || {
            let zone = zone_of(item, first).ok()?;
            anew::read_rule(&only_rule(item, &[]).ok()?, first, zone)
        };
        let lines: Vec<&str> = lines.iter().filter_map(Value::as_str).collect();
        let written = lines.join("\n");
        Repeats::Series(anew::Series::new(read(), first, written, Service::Google))
    }

    /// Changes how `event` repeats, with all else that `draft` changes.
    fn update_repeat(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        if event.series.is_none() {
            return self.repeat_from_now(event, draft);
        }
        let one = Self::event_path(&event.calendar, Times::This.id_of(event)?);
        let known = self.again(event, &self.0.get(&one, &[])?)?;
        if !series::choices(Service::Google, event, Some(draft)).contains(&times) {
            return Err(NotAllowed.into());
        }
        let whole = self.whole(event)?;
        series::same_guests(&known, &whole.event)?;
        let zone = zone_of(&whole.item, whole.event.start)?;
        let plan = anew::plan(
            (event, draft, times),
            (&known, &whole.event),
            &self.repeats_of(&whole.item, whole.event.start),
            zone,
            Service::Google,
        )?;
        if plan.anew == Anew::Done {
            return Ok(known);
        }
        // Dates left out of it stay so. More dates or a second rule are more than is said.
        let was = only_rule(&whole.item, &["EXDATE"])?;
        let alone = self.changed_alone(event)?;
        let is_all = event.original == Some(whole.event.start);
        let meant = if is_all { Times::All } else { times };
        series::agrees(series::lost(alone.as_deref(), event, draft, meant), draft)?;
        let mut wanted = series::for_whole(event, draft, &whole.event);
        let rule_of =
            |repeat: &super::Repeat| Rule::parse(&repeat.rule(plan.times.0, Service::Google));
        let written = |series: Option<String>, (start, end): (When, When)| Event {
            title: draft.title.clone(),
            start,
            end,
            place: draft.place.clone(),
            notes: draft.notes.clone(),
            guests: draft.guests.clone(),
            reminder: draft.reminder,
            free: draft.free,
            marked_private: draft.marked_private,
            color: draft.color,
            original: known.original.filter(|_| series.is_some()),
            series,
            ..known.clone()
        };
        match &plan.anew {
            Anew::Done => Ok(known),
            Anew::EndsBefore(cut) => {
                if !was.is_over_before(*cut) {
                    self.end_with(&whole, &was.ended_before(*cut))?;
                }
                Ok(known)
            }
            Anew::Whole(repeat) => {
                let has_other_hours = plan.times != (whole.event.start, whole.event.end);
                (wanted.start, wanted.end) = plan.times;
                let others = whole.item["recurrence"].as_array().into_iter().flatten();
                let others: Vec<Value> = others.filter(|line| !is_rule(line)).cloned().collect();
                // Said with the hours it had, a date left out would come back.
                if repeat.is_some() && has_other_hours && !others.is_empty() {
                    return Err(Refused::Rule.into());
                }
                let changes = Changes::between(&whole.event, &wanted, &whole.event)?;
                let mut body = self.changed(&event.calendar, &changes, &whole.item)?;
                let rule = repeat.as_ref().map(rule_of).transpose()?;
                body["recurrence"] = match &rule {
                    Some(rule) => {
                        let mut lines = vec![json!(format!("RRULE:{rule}"))];
                        lines.extend(others);
                        json!(lines)
                    }
                    None => Value::Null,
                };
                self.change_whole(&whole, "all", &body, |now| {
                    let is_so = match &rule {
                        Some(rule) => has_rule(now, rule),
                        None => !now["recurrence"].is_array(),
                    };
                    let known = self.again(event, now);
                    is_so && known.is_ok_and(|now| series::has_all(&whole.event, &wanted, &now))
                })?;
                if rule.is_none() {
                    return Ok(Event {
                        id: Times::All.id_of(event)?.to_string(),
                        ..written(None, plan.times)
                    });
                }
                let shown = if is_all {
                    plan.times
                } else {
                    (draft.start, draft.end)
                };
                Ok(written(event.series.clone(), shown))
            }
            Anew::New(repeat) => {
                // A date left out would be in the new one.
                if repeat.is_some() {
                    only_rule(&whole.item, &[])?;
                }
                let new = New {
                    cut: event.original.ok_or(Refused::Rule)?,
                    wanted: &wanted,
                    times: plan.times,
                    rule: repeat.as_ref().map(rule_of).transpose()?,
                    asks_again: plan.is_moved || repeat.is_some(),
                };
                self.split(event, &whole, new)?;
                let series = event.series.clone().filter(|_| repeat.is_some());
                Ok(written(series, plan.times))
            }
        }
    }

    /// An event that is there once repeats from now on: the same one, for its guests too.
    fn repeat_from_now(&self, event: &Event, draft: &Draft) -> Result<Event> {
        let draft = &from_its_first(draft, Service::Google)?;
        let repeat = draft.repeat.as_ref().ok_or(NotAllowed)?;
        let rule = Rule::parse(&repeat.rule(draft.start, Service::Google))?;
        let path = Self::event_path(&event.calendar, Times::This.id_of(event)?);
        let now = self.0.get(&path, &[])?;
        let known = self.again(event, &now)?;
        let is_done = |now: &Value| {
            let known = self.again(event, now);
            has_rule(now, &rule) && known.is_ok_and(|known| series::has_all(event, draft, &known))
        };
        if !is_done(&now) {
            if now["recurrence"].is_array() || draft.was != Some(Repeats::Once) {
                return Err(super::Changed.into());
            }
            names_every_guest(&now)?;
            knows_who_hears(event, &draft.guests, &known.guests)?;
            let changes = Changes::between(event, draft, &known)?;
            let mut body = self.changed(&event.calendar, &changes, &now)?;
            // Its days are chosen here: it stays at its hour here all year.
            let zone = zone();
            body["start"] = time(draft.start, &zone);
            body["end"] = time(draft.end, &zone);
            body["recurrence"] = json!([format!("RRULE:{rule}")]);
            let whole = Whole {
                path,
                item: now,
                event: known.clone(),
            };
            self.change_whole(&whole, "all", &body, is_done)?;
        }
        let first = self.first_of(&event.calendar, &event.id, draft.start);
        let first = first.map(|first| Event {
            guests: draft.guests.clone(),
            ..first
        });
        Ok(first.unwrap_or_else(|| Event {
            title: draft.title.clone(),
            start: draft.start,
            end: draft.end,
            place: draft.place.clone(),
            notes: draft.notes.clone(),
            guests: draft.guests.clone(),
            reminder: draft.reminder,
            free: draft.free,
            marked_private: draft.marked_private,
            color: draft.color,
            series: Some(event.id.clone()),
            ..known
        }))
    }

    /// Makes what comes in place of `whole` from one of its times on, and ends it before that.
    fn split(&self, event: &Event, whole: &Whole, new: New) -> Result<()> {
        let New {
            cut,
            wanted,
            times: (start, end),
            rule,
            asks_again,
        } = new;
        // An out of office and the like say more than is copied here.
        let kind = &whole.item["eventType"];
        if !kind.is_null() && kind != "default" {
            return Err(Refused::Extras.into());
        }
        let was = only_rule(&whole.item, &["EXDATE"])?;
        let changes = Changes::between(&whole.event, wanted, &whole.event)?;
        let times = Changes {
            times: Some((start, end)),
            ..Changes::default()
        };
        let mut body = self.changed(&event.calendar, &times, &whole.item)?;
        for name in COPIED {
            if !whole.item[name].is_null() {
                body[name] = whole.item[name].clone();
            }
        }
        let changed = self.changed(&event.calendar, &changes, &whole.item)?;
        for (name, value) in changed.as_object().into_iter().flatten() {
            body[name.as_str()] = value.clone();
        }
        // Asked for another time, everyone answers again.
        if asks_again {
            let guests = body["attendees"].as_array_mut().into_iter().flatten();
            for guest in guests.filter(|guest| guest["self"] != true && guest["resource"] != true) {
                guest["responseStatus"] = json!(status(Answer::Waiting));
            }
        }
        let key = Draft::new_key();
        body["id"] = json!(key);
        if let Some(rule) = rule {
            body["recurrence"] = json!([format!("RRULE:{rule}")]);
        }
        let new = Self::event_path(&event.calendar, &key);
        let made = twice(|| {
            self.0.ask(
                "POST",
                &format!("/calendars/{}/events", segment(&event.calendar)),
                &[
                    ("sendUpdates", "all"),
                    ("conferenceDataVersion", "1"),
                    ("supportsAttachments", "true"),
                ],
                &[],
                Some(&body),
            )
        });
        let made = match made {
            // By that id, it is there if it was made.
            Err(error) if error.is::<Unsure>() || error.is::<super::Changed>() => {
                self.0.get(&new, &[]).map_err(|_| Unsure.into())
            }
            made => made,
        };
        let ended = was.ended_before(cut);
        series::split(
            made,
            !wanted.guests.is_empty() || !whole.event.guests.is_empty(),
            || self.end_with(whole, &ended),
            |_| {
                let tell = [("sendUpdates", "all")];
                deleted(twice(|| self.0.ask("DELETE", &new, &tell, &[], None)))
            },
        )
        .map(drop)
    }

    fn end_with(&self, whole: &Whole, ended: &Rule) -> Result<()> {
        let mut lines = vec![json!(format!("RRULE:{ended}"))];
        let others = whole.item["recurrence"].as_array().into_iter().flatten();
        lines.extend(others.filter(|line| !is_rule(line)).cloned());
        let body = json!({"recurrence": lines});
        self.change_whole(whole, "all", &body, |now| has_rule(now, ended))
    }

    /// Ends `event`'s series before this time of it. `false` when it has none before: all of
    /// it goes.
    fn ends_series(&self, event: &Event) -> Result<bool> {
        let whole = match self.whole(event) {
            Err(error) if error.is::<Gone>() => return Ok(true),
            whole => whole?,
        };
        let cut = event.original.ok_or(Refused::Rule)?;
        if !event.mine {
            return Err(NotAllowed.into());
        }
        if cut == whole.event.start {
            return Ok(false);
        }
        knows_who_loses(event, &whole.event.guests, Times::Following)?;
        // Days left out of it stay so.
        let was = only_rule(&whole.item, &["EXDATE"])?;
        if !was.is_over_before(cut) {
            self.end_with(&whole, &was.ended_before(cut))?;
        }
        Ok(true)
    }
}

/// What comes in place of a series from its time at `cut` on: another one, or one event.
struct New<'a> {
    cut: When,
    wanted: &'a Draft,
    times: (When, When),
    rule: Option<Rule>,
    /// It is at other times: everyone answers again.
    asks_again: bool,
}

/// The time zone a series stays at its hours in. Whole days have none to be in.
fn zone_of(whole: &Value, first: When) -> Result<chrono_tz::Tz> {
    match first.is_day() {
        true => Ok(chrono_tz::UTC),
        false => series::zone(&text(&whole["start"]["timeZone"])),
    }
}

/// What a new series has as the one it comes from. Google keeps the rest by itself.
const COPIED: [&str; 16] = [
    "summary",
    "description",
    "location",
    "colorId",
    "visibility",
    "transparency",
    "reminders",
    "attendees",
    "guestsCanInviteOthers",
    "guestsCanModify",
    "guestsCanSeeOtherGuests",
    "anyoneCanAddSelf",
    "conferenceData",
    "attachments",
    "extendedProperties",
    "source",
];

fn is_rule(line: &Value) -> bool {
    line.as_str().is_some_and(|line| line.starts_with("RRULE"))
}

/// The one rule of a series. Refused with a second one, or days added to it or left out, but
/// for the lines that are `allowed`.
fn only_rule(item: &Value, allowed: &[&str]) -> Result<Rule> {
    let lines = item["recurrence"].as_array().into_iter().flatten();
    let (rules, others): (Vec<&Value>, Vec<&Value>) = lines.partition(|line| is_rule(line));
    let is_allowed = |line: &&Value| {
        let line = line.as_str().unwrap_or_default();
        allowed.iter().any(|name| line.starts_with(name))
    };
    match rules.as_slice() {
        [rule] if others.iter().all(is_allowed) => Rule::parse(rule.as_str().unwrap_or_default()),
        _ => Err(Refused::Rule.into()),
    }
}

fn has_rule(item: &Value, rule: &Rule) -> bool {
    only_rule(item, &["EXDATE"]).is_ok_and(|now| now.is_like(rule))
}

/// Whether the guests hear of `changes`.
fn tell(changes: &Changes) -> &'static str {
    if changes.concern_guests() {
        "all"
    } else {
        "none"
    }
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Its reminders are the ones its calendar has for every event.
fn as_the_others(item: &Value) -> bool {
    item["reminders"]["useDefault"] == true
}

const REMINDERS: Way = Way {
    kind: "method",
    before: |one| u32::try_from(one["minutes"].as_u64()?).ok(),
    minutes: |minutes| json!(minutes),
};

impl Provider for Google {
    fn busy(&self, people: &[String], from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Seen>> {
        by_groups(people, MOST_ASKED, |people| {
            let ids: Vec<Value> = people.iter().map(|email| json!({"id": email})).collect();
            let body = json!({"timeMin": stamp(from), "timeMax": stamp(to), "items": ids});
            let answer = self.0.read("/freeBusy", &[], &body)?;
            let said = answer["calendars"].as_object();
            let one = |email: &String| {
                let mut said = said.into_iter().flatten();
                let person = said.find(|(id, _)| same_address(id, email));
                person.map_or(Seen::Unread, |(_, person)| seen(person, (from, to)))
            };
            Ok(people.iter().map(one).collect())
        })
    }

    fn create_calendar(&self, name: &str) -> Result<Calendar> {
        let body = json!({"summary": name});
        let ask = || self.0.ask("POST", "/calendars", &[], &[], Some(&body));
        manage::make(self, name, ask, |made| {
            made["id"].as_str().map(String::from)
        })
    }

    fn delete_calendar(&self, calendar: &str) -> Result<()> {
        let path = format!("/calendars/{}", segment(calendar));
        manage::delete(self, calendar, || {
            self.0.ask("DELETE", &path, &[], &[], None)
        })
    }

    fn calendars(&self) -> Result<Vec<Calendar>> {
        let mut calendars = Vec::new();
        let mut page = String::new();
        for _ in 0..MAX_PAGES {
            let mut query = vec![("maxResults", "250")];
            if !page.is_empty() {
                query.push(("pageToken", &page));
            }
            let answer = self.0.get("/users/me/calendarList", &query)?;
            for item in answer["items"].as_array().into_iter().flatten() {
                let role = item["accessRole"].as_str().unwrap_or_default();
                let Some(id) = item["id"].as_str() else {
                    continue;
                };
                if item["deleted"] == true {
                    continue;
                }
                let primary = item["primary"] == true;
                calendars.push(Calendar {
                    id: id.to_string(),
                    account: self.0.account.clone(),
                    name: [&item["summaryOverride"], &item["summary"], &item["id"]]
                        .into_iter()
                        .map(line)
                        .find(|name| !name.is_empty())
                        .unwrap_or_default(),
                    color: item["backgroundColor"].as_str().and_then(color),
                    writable: role == "owner" || role.starts_with("writer"),
                    // `writerWithoutPrivateAccess` would not see it anymore.
                    keeps_private: role == "owner" || role == "writer",
                    keeps_free: true,
                    primary,
                    shown: item["selected"] == true,
                    video: item["conferenceProperties"]["allowedConferenceSolutionTypes"]
                        .as_array()
                        .is_some_and(|kinds| kinds.iter().any(|kind| kind == "hangoutsMeet")),
                    own: primary || (role == "owner" && id.ends_with(MADE)),
                    answers: primary,
                    invites: true,
                    reminds: match REMINDERS.shown(&item["defaultReminders"]) {
                        Some(minutes) => Reminds::Before(minutes),
                        None if item["defaultReminders"].is_array() => Reminds::Never,
                        None => Reminds::Unsaid,
                    },
                    own_reminders: true,
                    // Many can have an owner's rights: one alone, its data owner, can delete it.
                    deletable: !primary && same_address(&text(&item["dataOwner"]), &self.0.email),
                });
            }
            page = text(&answer["nextPageToken"]);
            if page.is_empty() {
                return Ok(calendars);
            }
        }
        Err(self.0.too_long())
    }

    fn events(&self, calendar: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Event>> {
        let path = format!("/calendars/{}/events", segment(calendar));
        let (from, to) = (stamp(from), stamp(to));
        let mut events = Vec::new();
        let mut page = String::new();
        for _ in 0..MAX_PAGES {
            let mut query = vec![
                ("singleEvents", "true"),
                ("maxResults", "2500"),
                ("timeMin", from.as_str()),
                ("timeMax", to.as_str()),
            ];
            query.extend(KINDS);
            if !page.is_empty() {
                query.push(("pageToken", &page));
            }
            let answer = self.0.get(&path, &query)?;
            let usual = REMINDERS.shown(&answer["defaultReminders"]);
            for item in answer["items"].as_array().into_iter().flatten() {
                let Some(mut event) = self.read(calendar, item) else {
                    continue;
                };
                if as_the_others(item) {
                    event.reminder = usual;
                }
                events.push(event);
            }
            page = text(&answer["nextPageToken"]);
            if page.is_empty() {
                return Ok(events);
            }
        }
        Err(self.0.too_long())
    }

    /// Google searches titles, notes, places, guests and organizers, at any time (`q`). A
    /// repeating event is asked for whole, then for its next time: each of its times would
    /// be a result otherwise.
    fn search(&self, calendar: &str, asked: &Asked) -> Result<Found> {
        let path = format!("/calendars/{}/events", segment(calendar));
        let mut found = Found::default();
        let mut series: Vec<Event> = Vec::new();
        let mut page = String::new();
        for turn in 0..=MAX_PAGES {
            if turn == MAX_PAGES || !(asked.wanted)() {
                found.limits.more = true;
                break;
            }
            let mut query = vec![("q", asked.words.typed()), ("maxResults", "2500")];
            query.extend(KINDS);
            if !page.is_empty() {
                query.push(("pageToken", &page));
            }
            let answer = self.0.get(&path, &query)?;
            for item in answer["items"].as_array().into_iter().flatten() {
                let Some(event) = self.read(calendar, item) else {
                    continue;
                };
                // Google also finds what it calls some events in other languages.
                if !asked.words.find(&event) {
                    continue;
                }
                match item["recurrence"].is_array() {
                    true => series.push(event),
                    false => found.events.push(event),
                }
            }
            page = text(&answer["nextPageToken"]);
            if page.is_empty() {
                break;
            }
        }
        found.limits.more |= series.len() > MOST_SERIES;
        for whole in series.iter().take(MOST_SERIES) {
            let next = self.next_of(calendar, &whole.uid, asked.now, asked.wanted)?;
            found.events.extend(next);
        }
        Ok(found)
    }

    fn create(&self, calendar: &str, draft: &Draft) -> Result<Event> {
        let draft = &from_its_first(draft, Service::Google)?;
        let body = self.made(calendar, draft);
        let made = twice(|| {
            self.0.ask(
                "POST",
                &format!("/calendars/{}/events", segment(calendar)),
                &[("sendUpdates", "all"), ("conferenceDataVersion", "1")],
                &[],
                Some(&body),
            )
        });
        let answer = match made {
            // Its id is taken, or no answer came twice: it is there by that id if it was made.
            // Told that it was not, the user would make it once more.
            Err(error) if error.is::<Unsure>() || error.is::<super::Changed>() => self
                .0
                .get(&Self::event_path(calendar, &draft.key), &[])
                .map_err(|_| Unsure)?,
            answer => answer?,
        };
        let event = self.readable(calendar, &answer)?;
        let event = self.with_kept(event, draft, &answer);
        if draft.repeat.is_none() {
            return Ok(event);
        }
        // What was made is the whole series: a change to it would be one to every time.
        let first = self.first_of(calendar, &event.id, draft.start);
        Ok(match first {
            Some(first) => Event {
                guests: event.guests,
                ..first
            },
            None => event,
        })
    }

    fn repeats(&self, event: &Event) -> Result<Repeats> {
        let whole = self.0.get(
            &Self::event_path(&event.calendar, Times::All.id_of(event)?),
            &[],
        )?;
        let known = self.there(&event.calendar, &whole)?;
        Ok(self.repeats_of(&whole, known.start))
    }

    fn update(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        if draft.was.is_some() {
            return self.update_repeat(event, draft, times);
        }
        if times != Times::This && event.series.is_some() {
            return self.update_series(event, draft, times);
        }
        let path = Self::event_path(&event.calendar, Times::This.id_of(event)?);
        twice(|| {
            let now = self.0.get(&path, &[])?;
            let mut known = self.again(event, &now)?;
            let there = &now["reminders"]["overrides"];
            if REMINDERS.is_made(there, event.reminder, draft.reminder) {
                known.reminder = draft.reminder;
            }
            let changes = Changes::between(event, draft, &known)?;
            if changes.is_none() {
                return Ok(known);
            }
            // Google would make every time of the series private, or change nothing at all.
            if changes.marked_private.is_some() && event.series.is_some() {
                return Err(NotAllowed.into());
            }
            if changes.concern_guests() {
                names_every_guest(&now)?;
            }
            let answer = self.0.ask(
                "PATCH",
                &path,
                &[("sendUpdates", tell(&changes))],
                &version(&now),
                Some(&self.changed(&event.calendar, &changes, &now)?),
            )?;
            let made = self.again(event, &answer)?;
            Ok(match changes.change_guests() {
                true => self.with_kept(made, draft, &answer),
                false => made,
            })
        })
    }

    fn changed_alone(&self, event: &Event) -> Result<Option<Vec<When>>> {
        let series = Times::All.id_of(event)?;
        let path = format!("/calendars/{}/events", segment(&event.calendar));
        let mut alone = Vec::new();
        let mut page = String::new();
        for _ in 0..MAX_PAGES {
            // Not each time on its own: only those that are not as the series has them.
            let mut query = vec![
                ("iCalUID", event.uid.as_str()),
                ("showDeleted", "true"),
                ("maxResults", "2500"),
            ];
            if !page.is_empty() {
                query.push(("pageToken", &page));
            }
            let answer = self.0.get(&path, &query)?;
            let items = answer["items"].as_array().into_iter().flatten();
            for item in items.filter(|item| item["recurringEventId"] == series) {
                let at = when(&item["originalStartTime"]);
                alone.push(at.ok_or_else(|| anyhow!("Google's answer was not readable"))?);
            }
            page = text(&answer["nextPageToken"]);
            if page.is_empty() {
                return Ok(Some(alone));
            }
        }
        Err(self.0.too_long())
    }

    fn delete(&self, event: &Event, times: Times) -> Result<()> {
        if times == Times::Following && event.series.is_some() && self.ends_series(event)? {
            return Ok(());
        }
        let path = Self::event_path(&event.calendar, times.id_of(event)?);
        deleted(twice(|| {
            let mut now = Value::Null;
            if event.mine {
                now = self.0.get(&path, &[])?;
                let known = self.there(&event.calendar, &now)?;
                names_every_guest(&now)?;
                knows_who_loses(event, &known.guests, times)?;
            }
            let tell = [("sendUpdates", "all")];
            self.0.ask("DELETE", &path, &tell, &version(&now), None)
        }))
    }

    fn answer(&self, event: &Event, answer: Answer, times: Times) -> Result<()> {
        if !self.is_own(&event.calendar) {
            return Err(NotAllowed.into());
        }
        let path = Self::event_path(&event.calendar, times.id_of(event)?);
        // Invited by another of their addresses, the user answers for that one.
        let now = self.0.get(&path, &[])?;
        let before = own(&now).cloned().ok_or(NotAllowed)?;
        let address = text(&before["email"]);
        // `attendeesOmitted`: only this guest's answer changes, the others stay as they are.
        let body = json!({
            "attendeesOmitted": true,
            "attendees": [{"email": address, "responseStatus": status(answer)}],
        });
        let tell = || {
            self.0
                .ask("PATCH", &path, &[("sendUpdates", "all")], &[], Some(&body))
        };
        match tell() {
            // Asked twice, whoever is told would hear it twice: it is only when the answer
            // reads as it was before.
            Err(error) if error.is::<Unsure>() => {
                let now = self.0.get(&path, &[]).unwrap_or_default();
                let said = own(&now).map(|own| (&own["email"], &own["responseStatus"]));
                let was = (&before["email"], &before["responseStatus"]);
                match said {
                    Some((whose, said)) if whose == was.0 && said == status(answer) => Ok(()),
                    Some(said) if said == was && was.1.is_string() => tell().map(drop),
                    _ => Err(error),
                }
            }
            told => told.map(drop),
        }
    }

    fn notes_are_text(&self, event: &Event) -> Result<bool> {
        let id = Times::This.id_of(event)?;
        let now = self.0.get(&Self::event_path(&event.calendar, id), &[])?;
        let known = self.again(event, &now)?;
        Ok(known.notes.trim() == event.notes.trim() && is_plain(&text(&now["description"])))
    }

    fn ways(&self, event: &Event) -> Result<super::moving::Ways> {
        self.ways_of(event)
    }

    fn move_to(&self, event: &Event, calendar: &str) -> Result<Event> {
        self.moved(event, calendar)
    }

    fn copy(&self, _: &Event, calendar: &str, draft: &Draft) -> Result<Event> {
        self.copied(calendar, draft)
    }
}

/// Changed only while it is the version just read.
/// What Google says of one person. Someone whose calendar the user may not see is `notFound`,
/// beside no busy time at all.
fn seen(person: &Value, asked: super::busy::Span) -> Seen {
    let errors = person["errors"].as_array().map_or(&[][..], Vec::as_slice);
    if !errors.is_empty() {
        return match errors.iter().all(|error| error["reason"] == "notFound") {
            true => Seen::Hidden,
            false => Seen::Unread,
        };
    }
    let at = |value: &Value| Some(DateTime::parse_from_rfc3339(value.as_str()?).ok()?.to_utc());
    let time = |time: &Value| at(&time["start"]).zip(at(&time["end"]));
    match person["busy"].as_array() {
        Some(times) => Seen::of(times.iter().map(time), asked),
        None => Seen::Unread,
    }
}

fn version(now: &Value) -> Vec<(&str, &str)> {
    now["etag"]
        .as_str()
        .map(|etag| ("If-Match", etag))
        .into_iter()
        .collect()
}

/// `NotAllowed` when Google leaves guests out of `now`: they would hear of what is done to it,
/// and the user cannot know who they are.
fn names_every_guest(now: &Value) -> Result<()> {
    match now["attendeesOmitted"] == true {
        true => Err(NotAllowed.into()),
        false => Ok(()),
    }
}

/// The user among the guests, as the calendar this copy is in.
fn own(item: &Value) -> Option<&Value> {
    let guests = item["attendees"].as_array()?;
    guests.iter().find(|guest| guest["self"] == true)
}

fn transparency(free: bool) -> &'static str {
    if free { "transparent" } else { "opaque" }
}

fn visibility(marked_private: bool) -> &'static str {
    if marked_private { "private" } else { "default" }
}

fn reminders(all: Vec<Value>) -> Value {
    json!({"useDefault": false, "overrides": all})
}

fn when(value: &Value) -> Option<When> {
    if let Some(day) = value["date"].as_str() {
        return NaiveDate::parse_from_str(day, "%Y-%m-%d")
            .ok()
            .map(When::Day);
    }
    let at = DateTime::parse_from_rfc3339(value["dateTime"].as_str()?).ok()?;
    Some(When::At(at.with_timezone(&Utc)))
}

fn time(when: When, zone: &str) -> Value {
    match when {
        When::Day(day) => json!({"date": day.to_string(), "dateTime": null}),
        When::At(at) => json!({
            "dateTime": at.with_timezone(&Local).to_rfc3339_opts(SecondsFormat::Secs, false),
            "timeZone": zone,
            "date": null,
        }),
    }
}

fn answer(status: &Value) -> Answer {
    match status.as_str() {
        Some("accepted") => Answer::Yes,
        Some("tentative") => Answer::Maybe,
        Some("declined") => Answer::No,
        _ => Answer::Waiting,
    }
}

fn status(answer: Answer) -> &'static str {
    match answer {
        Answer::Waiting => "needsAction",
        Answer::Yes => "accepted",
        Answer::Maybe => "tentative",
        Answer::No => "declined",
    }
}

fn person(value: &Value) -> Guest {
    Guest {
        unreached: false,
        email: line(&value["email"]),
        name: line(&value["displayName"]),
        answer: answer(&value["responseStatus"]),
        optional: value["optional"] == true,
    }
}

fn guest(guest: &Guest) -> Value {
    let mut value = json!({
        "email": guest.email,
        "optional": guest.optional,
        "responseStatus": status(guest.answer),
    });
    if !guest.name.is_empty() {
        value["displayName"] = json!(guest.name);
    }
    value
}

/// Whether notes are HTML: one tag that notes are written with is in them. An address or a
/// sum between `<` and `>` is text.
fn is_html(notes: &str) -> bool {
    const TAGS: [&str; 24] = [
        "a",
        "b",
        "br",
        "blockquote",
        "body",
        "code",
        "div",
        "em",
        "font",
        "h1",
        "h2",
        "h3",
        "hr",
        "html",
        "i",
        "img",
        "li",
        "ol",
        "p",
        "pre",
        "span",
        "strong",
        "u",
        "ul",
    ];
    notes.split('<').skip(1).any(|after| {
        let Some((tag, _)) = after.split_once('>') else {
            return false;
        };
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or_default();
        TAGS.iter().any(|known| known.eq_ignore_ascii_case(name))
    })
}

/// Notes that may be HTML, as text. A link keeps its address, after its text when that is
/// another: `Join (https://...)`.
pub(super) fn plain(notes: &str) -> String {
    let notes = crate::mail::prefix(notes, MOST_HTML);
    if !is_html(notes) {
        return notes.to_string();
    }
    // Written as text with a tag in it, its lines are what the user sees at the provider.
    let has_lines = ["<br", "<p", "<div", "<li", "<h", "<pre"]
        .iter()
        .any(|tag| notes.to_ascii_lowercase().contains(tag));
    let broken = (!has_lines).then(|| notes.replace('\n', "<br>"));
    let lines = html2text::config::rich()
        .lines_from_read(broken.as_deref().unwrap_or(notes).as_bytes(), 10_000)
        .unwrap_or_default();
    let mut text = String::new();
    for line in &lines {
        // The link being written, and where its text starts.
        let mut open: Option<(&str, usize)> = None;
        for part in line.tagged_strings() {
            let link = part.tag.iter().find_map(|tag| match tag {
                RichAnnotation::Link(url) => Some(url.as_str()),
                _ => None,
            });
            if open.map(|(url, _)| url) != link {
                close(&mut text, open);
                open = link.map(|url| (url, text.len()));
            }
            text.push_str(&part.s);
        }
        close(&mut text, open);
        text.push('\n');
    }
    text.trim().to_string()
}

/// Whether notes that may be HTML are no more than what `plain` reads of them, and would be
/// read as text again once written so.
pub(super) fn is_plain(notes: &str) -> bool {
    let read = plain(notes);
    if read.chars().count() >= MOST_NOTES {
        return false;
    }
    if !is_html(notes) {
        return true;
    }
    // A line that ends inside the text, and not between two tags, is not read as one.
    let mut before = "";
    let mut lines = notes.split('\n').map(str::trim).filter(|l| !l.is_empty());
    let has_lost_line = lines.any(|line| {
        let is_lost = !before.is_empty() && !before.ends_with('>') && !line.starts_with('<');
        before = line;
        is_lost
    });
    notes.len() <= MOST_HTML
        && !has_lost_line
        && !is_html(&read)
        && is_only_text(notes, !read.is_empty())
}

/// Ends a link in `text`: its address goes after it, unless it is what the link says.
fn close(text: &mut String, open: Option<(&str, usize)>) {
    let Some((url, from)) = open else {
        return;
    };
    let said = text[from..].trim();
    let bare = |url: &str| url.trim_end_matches('/').to_string();
    let is_said = bare(said) == bare(url) || url.strip_prefix("mailto:") == Some(said);
    let is_address = ["https://", "http://", "mailto:"]
        .iter()
        .any(|scheme| url.starts_with(scheme));
    if is_said || !is_address {
        return;
    }
    match said.is_empty() {
        true => text.push_str(url),
        false => text.push_str(&format!(" ({url})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::MOST_IN_A_LINE;
    use crate::calendar::api::for_tests;
    use crate::calendar::busy::tests::{asked as asked_span, at};
    use crate::calendar::repeat::{On, Repeat};
    use crate::calendar::search::Words;
    use crate::fetching::serve::{Reply, Server};

    const EVENTS: &str = "/calendar/v3/calendars/ana%40example.com/events";

    fn google() -> Google {
        Google(for_tests(Service::Google))
    }

    fn invited() -> Value {
        json!({
            "id": "e1_20261222T090000Z",
            "recurringEventId": "e1",
            "iCalUID": "e1@google.com",
            "status": "confirmed",
            "etag": "\"7\"",
            "originalStartTime": {"dateTime": "2026-12-22T10:00:00+01:00"},
            "summary": "Roadmap",
            "description": "<p>Bring <b>notes</b></p>",
            "start": {"dateTime": "2026-12-22T10:00:00+01:00", "timeZone": "Europe/Paris"},
            "end": {"dateTime": "2026-12-22T11:00:00+01:00", "timeZone": "Europe/Paris"},
            "htmlLink": "https://www.google.com/calendar/event?eid=1",
            "organizer": {"email": "leo@example.com", "displayName": "Leo"},
            "attendees": [
                {"email": "leo@example.com", "responseStatus": "accepted", "organizer": true},
                {"email": "ana@example.com", "self": true, "responseStatus": "needsAction"},
                {"email": "room@resource.calendar.google.com", "resource": true},
            ],
            "conferenceData": {"entryPoints": [
                {"entryPointType": "phone", "uri": "tel:+33"},
                {"entryPointType": "video", "uri": "https://meet.google.com/abc"},
            ]},
        })
    }

    #[test]
    fn a_calendar_that_organises_is_not_written_to_but_who_made_the_event_is() {
        let asked = |creator: Value| {
            let mut item = invited();
            item["organizer"] =
                json!({"email": "c_12@group.calendar.google.com", "displayName": "Team"});
            item["creator"] = creator;
            let event = google().read("ana@example.com", &item).unwrap();
            assert_eq!(event.organizer.as_ref().unwrap().name, "Team");
            event
                .to_ask()
                .map(|who| (who.email.clone(), who.name.clone()))
        };
        let zoe = ("zoe@example.com".to_string(), "Zoe Martin".to_string());
        let named = json!({"email": "zoe@example.com", "displayName": "Zoe Martin"});
        assert_eq!(asked(named), Some(zoe));
        for nobody in [
            Value::Null,
            json!({"displayName": "Zoe"}),
            json!({"email": "ana@example.com", "self": true}),
            json!({"email": "c_12@group.calendar.google.com"}),
            json!({"email": "bot@rooms.iam.gserviceaccount.com"}),
        ] {
            assert_eq!(asked(nobody.clone()), None, "{nobody}");
        }
        // A person who organises is who is written to, whoever made it for them.
        let mut item = invited();
        item["creator"] = json!({"email": "zoe@example.com"});
        let event = google().read("ana@example.com", &item).unwrap();
        assert_eq!(event.to_ask().unwrap().email, "leo@example.com");
        assert_eq!(event.made_by, None);
    }

    #[test]
    fn an_invitation_says_who_asked_and_that_it_waits_for_an_answer() {
        let event = google().read("ana@example.com", &invited()).unwrap();
        assert_eq!(event.title, "Roadmap");
        assert_eq!(event.notes, "Bring notes".to_string());
        assert_eq!(event.answer, Some(Answer::Waiting));
        assert!(!event.mine);
        assert_eq!(event.series.as_deref(), Some("e1"));
        assert_eq!(event.original, Some(event.start));
        assert_eq!(event.join.as_deref(), Some("https://meet.google.com/abc"));
        let guests: Vec<&str> = event.guests.iter().map(|g| g.email.as_str()).collect();
        assert_eq!(guests, ["leo@example.com"]);
        assert_eq!(
            event.start,
            When::At("2026-12-22T09:00:00Z".parse().unwrap())
        );
        let mut cancelled = invited();
        cancelled["status"] = json!("cancelled");
        assert!(google().read("c", &cancelled).is_none());
    }

    #[test]
    fn every_page_is_read_with_each_time_of_a_repeating_event_on_its_own() {
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|asked| {
            let next = asked.path.contains("pageToken=p2");
            Some(Reply::json(
                200,
                &if next {
                    json!({"items": [{"id": "d", "summary": "Day off",
                        "start": {"date": "2026-12-24"}, "end": {"date": "2026-12-26"}}]})
                } else {
                    json!({"items": [invited()], "nextPageToken": "p2"})
                },
            ))
        });
        let (from, to) = (
            "2026-12-01T00:00:00Z".parse().unwrap(),
            "2027-01-01T00:00:00Z".parse().unwrap(),
        );
        let events = google().events("ana@example.com", from, to).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(
            (events[1].start, events[1].end),
            (
                When::Day("2026-12-24".parse().unwrap()),
                When::Day("2026-12-26".parse().unwrap())
            )
        );
        let asked = &server.log()[0].path;
        assert!(asked.starts_with(EVENTS), "{asked}");
        for part in [
            "singleEvents=true",
            "timeMin=2026-12-01T00%3A00%3A00Z",
            "timeMax=2027-01-01T00%3A00%3A00Z",
        ] {
            assert!(asked.contains(part), "{part} in {asked}");
        }
        assert!(!asked.contains("workingLocation"));
    }

    #[test]
    fn a_colleagues_calendar_the_user_may_write_in_is_not_their_time() {
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|_| {
            Some(Reply::json(
                200,
                &json!({"items": [
                    {"id": "ana@example.com", "accessRole": "owner", "primary": true},
                    {"id": "gym@group.calendar.google.com", "accessRole": "owner"},
                    {"id": "leo@example.com", "accessRole": "owner"},
                    {"id": "team@group.calendar.google.com", "accessRole": "writer"},
                    {"id": "fr#holiday@group.v.calendar.google.com", "accessRole": "reader"},
                ]}),
            ))
        });
        let calendars = google().calendars().unwrap();
        let what = calendars.iter().map(|c| (c.own, c.answers, c.writable));
        assert_eq!(
            what.collect::<Vec<_>>(),
            [
                (true, true, true),
                (true, false, true),
                (false, false, true),
                (false, false, true),
                (false, false, false),
            ]
        );
    }

    fn draft() -> Draft {
        let start = "2026-12-22T09:00:00Z".parse().unwrap();
        Draft {
            key: "0a1b2c3d".into(),
            title: "Roadmap".into(),
            start: When::At(start),
            end: When::At(start + chrono::Duration::hours(1)),
            place: String::new(),
            notes: String::new(),
            guests: vec![Guest {
                email: "leo@example.com".into(),
                ..Guest::default()
            }],
            repeat: Some(Repeat::new(1, On::Weeks([1].into()))),
            reminder: Some(10),
            color: None,
            free: false,
            marked_private: false,
            video: true,
            was: None,
            agreed: 0,
        }
    }

    fn sent(server: &Server) -> Vec<crate::fetching::serve::Asked> {
        let mut log = server.log();
        log.retain(|asked| asked.method != "GET");
        log
    }

    #[test]
    fn whole_days_are_sent_with_the_day_after_the_last() {
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|_| Some(Reply::json(200, &invited())));
        // The clocks change over the first ones in Europe, and over the others in America.
        for (first, after) in [("2027-03-27", "2027-03-29"), ("2027-11-06", "2027-11-08")] {
            let days = Draft {
                start: When::Day(first.parse().unwrap()),
                end: When::Day(after.parse().unwrap()),
                repeat: None,
                ..draft()
            };
            google().create("ana@example.com", &days).unwrap();
            let sent = sent(&server).pop().unwrap().json();
            assert_eq!(sent["start"]["date"], first);
            assert_eq!(sent["end"]["date"], after);
        }
    }

    #[test]
    fn a_new_event_invites_its_guests_and_keeps_the_user_in_it() {
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|_| Some(Reply::json(200, &invited())));
        google().create("ana@example.com", &draft()).unwrap();
        let asked = &server.log()[0];
        assert_eq!(asked.method, "POST");
        assert!(asked.path.contains("sendUpdates=all"));
        assert!(asked.path.contains("conferenceDataVersion=1"));
        let sent = asked.json();
        assert_eq!(sent["attendees"][0]["email"], "leo@example.com");
        assert_eq!(sent["attendees"][1]["email"], "ana@example.com");
        assert_eq!(sent["attendees"][1]["responseStatus"], "accepted");
        assert_eq!(
            sent["recurrence"],
            json!(["RRULE:FREQ=WEEKLY;INTERVAL=1;BYDAY=TU"])
        );
        assert_eq!(sent["reminders"]["overrides"][0]["minutes"], 10);
        assert!(sent["start"]["timeZone"].is_string());
    }

    #[test]
    fn an_event_asked_for_twice_is_made_once() {
        let server = Server::start(&["www.googleapis.com"]);
        let made = std::sync::Mutex::new(false);
        server.handle(move |asked| {
            let mut made = made.lock().unwrap();
            Some(match (asked.method.as_str(), *made) {
                ("POST", false) => {
                    *made = true;
                    Reply::status(502)
                }
                ("POST", true) => Reply::status(409),
                _ => Reply::json(200, &invited()),
            })
        });
        let event = google().create("ana@example.com", &draft()).unwrap();
        assert_eq!(event.title, "Roadmap");
        let log = server.log();
        assert_eq!(log.len(), 4);
        assert_eq!(log[0].json()["id"], "0a1b2c3d");
        assert_eq!(log[1].json()["id"], "0a1b2c3d");
        assert!(log[2].path.ends_with("/0a1b2c3d"));
        assert!(log[3].path.contains("/instances?"));
    }

    #[test]
    fn a_room_invited_by_its_address_is_not_taken_for_left_out() {
        let mut draft = draft();
        draft.guests[0].email = "room@resource.example.com".into();
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|asked| {
            let mut made = invited();
            made["attendees"] = asked.json()["attendees"].clone();
            made["attendees"][0]["resource"] = json!(true);
            made["attendees"][1]["self"] = json!(true);
            Some(Reply::json(200, &made))
        });
        draft.repeat = None;
        let made = google().create("ana@example.com", &draft).unwrap();
        assert_eq!(made.guests.len(), 1);
        assert_eq!(made.guests[0].email, draft.guests[0].email);
    }

    #[test]
    fn a_new_event_whose_answer_got_lost_is_never_said_not_to_be_made() {
        // Asked for again, Google is busy, or it is there and cannot be read.
        for (again, there) in [(429, 200), (429, 500), (409, 500), (409, 429), (502, 200)] {
            let server = Server::start(&["www.googleapis.com"]);
            let posts = std::sync::atomic::AtomicUsize::new(0);
            server.handle(move |asked| {
                let mut one = invited();
                one["id"] = json!("0a1b2c3d");
                let status = match asked.method.as_str() {
                    "POST" if posts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 => 502,
                    "POST" => again,
                    _ if there == 200 => return Some(Reply::json(200, &one)),
                    _ => there,
                };
                let mut reply = Reply::status(status);
                reply.headers.push(("Retry-After".into(), "600".into()));
                Some(reply)
            });
            let mut once = draft();
            once.repeat = None;
            match google().create("ana@example.com", &once) {
                Ok(event) => assert_eq!((event.id.as_str(), there), ("0a1b2c3d", 200)),
                Err(error) => assert!(error.is::<Unsure>() && there != 200, "{again} {there}"),
            }
        }
    }

    #[test]
    fn moving_an_event_touches_nothing_else_of_it() {
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|_| Some(Reply::json(200, &invited())));
        let event = google().read("ana@example.com", &invited()).unwrap();
        let mut draft = Draft::of(&event);
        draft.start = When::At("2026-12-22T13:00:00Z".parse().unwrap());
        draft.end = When::At("2026-12-22T14:00:00Z".parse().unwrap());
        google().update(&event, &draft, Times::This).unwrap();
        let asked = &sent(&server)[0];
        assert_eq!(asked.method, "PATCH");
        assert_eq!(asked.header("if-match"), Some("\"7\""));
        let sent = asked.json();
        let fields: Vec<&String> = sent.as_object().unwrap().keys().collect();
        assert_eq!(fields, ["end", "start"]);
        assert_eq!(sent["start"]["timeZone"], "Europe/Paris");
    }

    #[test]
    fn a_change_made_elsewhere_meanwhile_is_not_undone() {
        let server = Server::start(&["www.googleapis.com"]);
        let mut moved = invited();
        moved["start"]["dateTime"] = json!("2026-12-23T10:00:00+01:00");
        moved["end"]["dateTime"] = json!("2026-12-23T11:00:00+01:00");
        let now = moved.clone();
        server.handle(move |_| Some(Reply::json(200, &now)));
        let event = google().read("ana@example.com", &invited()).unwrap();
        let mut renamed = Draft::of(&event);
        renamed.title = "Plans".into();
        google().update(&event, &renamed, Times::This).unwrap();
        assert_eq!(sent(&server)[0].json(), json!({"summary": "Plans"}));
        let mut later = Draft::of(&event);
        later.start = When::At("2026-12-22T13:00:00Z".parse().unwrap());
        later.end = When::At("2026-12-22T14:00:00Z".parse().unwrap());
        let refused = google().update(&event, &later, Times::This).unwrap_err();
        assert!(refused.is::<crate::calendar::Changed>());
        assert_eq!(sent(&server).len(), 1);
    }

    #[test]
    fn inviting_someone_keeps_the_room_and_what_the_others_answered() {
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|_| Some(Reply::json(200, &invited())));
        let mut event = google().read("ana@example.com", &invited()).unwrap();
        event.guests[0].answer = Answer::Waiting;
        let mut draft = Draft::of(&event);
        draft.guests.push(Guest {
            email: "zoe@example.com".into(),
            ..Guest::default()
        });
        google().update(&event, &draft, Times::This).unwrap();
        let mut everyone = invited()["attendees"].as_array().unwrap().clone();
        everyone.push(json!({
            "email": "zoe@example.com", "optional": false, "responseStatus": "needsAction"}));
        assert_eq!(sent(&server)[0].json(), json!({"attendees": everyone}));
        draft.guests.remove(0);
        google().update(&event, &draft, Times::This).unwrap();
        everyone.remove(0);
        assert_eq!(sent(&server)[1].json(), json!({"attendees": everyone}));
    }

    #[test]
    fn a_reminder_alone_tells_no_guest() {
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|_| Some(Reply::json(200, &invited())));
        let event = google().read("ana@example.com", &invited()).unwrap();
        let mut draft = Draft::of(&event);
        google().update(&event, &draft, Times::This).unwrap();
        assert!(sent(&server).is_empty());
        draft.reminder = Some(5);
        google().update(&event, &draft, Times::This).unwrap();
        assert!(sent(&server)[0].path.ends_with("sendUpdates=none"));
    }

    #[test]
    fn a_color_is_read_changed_and_taken_away_without_telling_a_guest() {
        let server = Server::start(&["www.googleapis.com"]);
        let mut item = invited();
        item["colorId"] = json!("11");
        let red = item.clone();
        server.handle(move |_| Some(Reply::json(200, &red)));
        let event = google().read("ana@example.com", &item).unwrap();
        assert_eq!(event.color, Some(0xd50000));
        let mut draft = Draft::of(&event);
        for (color, id) in [(Some(0x33b679), json!("2")), (None, Value::Null)] {
            draft.color = color;
            google().update(&event, &draft, Times::This).unwrap();
            let sent = sent(&server).pop().unwrap();
            assert_eq!(sent.json(), json!({"colorId": id}));
            assert!(sent.path.ends_with("sendUpdates=none"));
        }
        // Changed elsewhere to another one meanwhile.
        let blue = Event {
            color: Some(0x3f51b5),
            ..event
        };
        let refused = google().update(&blue, &draft, Times::This).unwrap_err();
        assert!(refused.is::<crate::calendar::Changed>());
        // One Google adds later is no colour known here, and is left as it is.
        item["colorId"] = json!("24");
        assert_eq!(google().read("c", &item).unwrap().color, None);
    }

    #[test]
    fn available_and_private_are_written_alone_without_telling_a_guest() {
        let server = Server::start(&["www.googleapis.com"]);
        for (transparency, visibility, free, marked) in [
            (Value::Null, Value::Null, false, false),
            (json!("opaque"), json!("public"), false, false),
            (json!("transparent"), json!("private"), true, true),
            (json!("transparent"), json!("confidential"), true, true),
        ] {
            let mut item = alone_with_guests();
            item["transparency"] = transparency;
            item["visibility"] = visibility;
            let now = item.clone();
            server.handle(move |_| Some(Reply::json(200, &now)));
            let event = google().read("ana@example.com", &item).unwrap();
            assert_eq!((event.free, event.marked_private), (free, marked));
            assert!(event.can_set_free && event.can_set_private && !event.private);
            let last = |draft: &Draft| {
                google().update(&event, draft, Times::This).unwrap();
                sent(&server).pop().unwrap()
            };
            let renamed = last(&Draft {
                title: "Later".into(),
                ..Draft::of(&event)
            });
            assert_eq!(renamed.json(), json!({"summary": "Later"}));
            let asked = last(&Draft {
                free: !free,
                ..Draft::of(&event)
            });
            let word = if free { "opaque" } else { "transparent" };
            assert_eq!(asked.json(), json!({"transparency": word}));
            assert!(asked.path.ends_with("sendUpdates=none"));
            let asked = last(&Draft {
                marked_private: !marked,
                ..Draft::of(&event)
            });
            let word = if marked { "default" } else { "private" };
            assert_eq!(asked.json(), json!({"visibility": word}));
            assert!(asked.path.ends_with("sendUpdates=none"));
        }
    }

    #[test]
    fn a_new_event_names_available_and_private_only_when_it_is() {
        let new = google().made("ana@example.com", &draft());
        assert!(new.get("transparency").is_none() && new.get("visibility").is_none());
        let new = google().made(
            "ana@example.com",
            &Draft {
                free: true,
                marked_private: true,
                ..draft()
            },
        );
        assert_eq!(new["transparency"], "transparent");
        assert_eq!(new["visibility"], "private");
    }

    #[test]
    fn one_time_of_a_series_is_not_made_private_alone() {
        let server = Server::start(&["www.googleapis.com"]);
        let mut item = invited();
        item["organizer"] = json!({"email": "ana@example.com", "self": true});
        let now = item.clone();
        server.handle(move |_| Some(Reply::json(200, &now)));
        let event = google().read("ana@example.com", &item).unwrap();
        let draft = Draft {
            marked_private: true,
            ..Draft::of(&event)
        };
        let refused = google().update(&event, &draft, Times::This).unwrap_err();
        assert!(refused.is::<NotAllowed>() && sent(&server).is_empty());
        // Of someone else's series, it is not theirs to say.
        let theirs = google().read("ana@example.com", &invited()).unwrap();
        assert!(theirs.can_set_free && !theirs.can_set_private);
    }

    #[test]
    fn a_private_event_is_the_users_own_or_hidden_from_them() {
        let mut item = alone_with_guests();
        item["visibility"] = json!("private");
        item["summary"] = Value::Null;
        let own = google().read("ana@example.com", &item).unwrap();
        assert!(own.marked_private && !own.private && own.can_change);
        item["organizer"] = Value::Null;
        let hidden = google().read("leo@example.com", &item).unwrap();
        assert!(hidden.private && !hidden.marked_private);
    }

    #[test]
    fn a_kind_of_event_that_has_no_choice_offers_none() {
        for (kind, free, private) in [
            ("default", true, true),
            ("fromGmail", true, true),
            ("outOfOffice", false, true),
            ("focusTime", false, true),
            ("birthday", false, false),
        ] {
            let mut item = alone_with_guests();
            item["eventType"] = json!(kind);
            let event = google().read("ana@example.com", &item).unwrap();
            let can = (event.can_set_free, event.can_set_private);
            assert_eq!(can, (free, private), "{kind}");
        }
    }

    #[test]
    fn a_calendar_where_the_user_would_not_see_it_keeps_nothing_private() {
        let server = Server::start(&["www.googleapis.com"]);
        let roles = ["owner", "writer", "writerWithoutPrivateAccess"];
        let items = roles.map(|role| json!({"id": role, "accessRole": role}));
        server.handle(move |_| Some(Reply::json(200, &json!({"items": items}))));
        let calendars = google().calendars().unwrap();
        assert!(calendars.iter().all(|one| one.writable));
        let keeps: Vec<bool> = calendars.iter().map(|one| one.keeps_private).collect();
        assert_eq!(keeps, [true, true, false]);
    }

    /// A meeting of the user's that is there once.
    fn alone_with_guests() -> Value {
        let mut item = invited();
        item["organizer"] = json!({"email": "ana@example.com", "self": true});
        item["recurringEventId"] = Value::Null;
        item["originalStartTime"] = Value::Null;
        item
    }

    #[test]
    fn a_new_event_has_the_color_it_was_given_or_its_calendars() {
        let mut new = draft();
        let id = |draft: &Draft| google().made("ana@example.com", draft)["colorId"].clone();
        assert!(id(&new).is_null());
        for (known, color) in colors::COLORS {
            new.color = Some(color);
            assert_eq!(id(&new), known);
        }
    }

    #[test]
    fn a_reminder_is_the_calendars_own_until_it_is_changed_and_the_others_stay() {
        let server = Server::start(&["www.googleapis.com"]);
        let mut item = invited();
        item["reminders"] = json!({"useDefault": true});
        let now = item.clone();
        server.handle(move |asked| {
            let one = asked.path.contains("/events/");
            Some(Reply::json(
                200,
                &match one {
                    true => now.clone(),
                    false => json!({"items": [now], "defaultReminders": [
                    {"method": "email", "minutes": 60}, {"method": "popup", "minutes": 30}]}),
                },
            ))
        });
        let at = "2026-12-22T00:00:00Z".parse().unwrap();
        let event = google()
            .events("ana@example.com", at, at)
            .unwrap()
            .remove(0);
        assert_eq!(event.reminder, Some(30));
        let mut draft = Draft::of(&event);
        draft.title = "Plans".into();
        google().update(&event, &draft, Times::This).unwrap();
        assert_eq!(sent(&server)[0].json(), json!({"summary": "Plans"}));
        draft = Draft::of(&event);
        draft.reminder = Some(5);
        google().update(&event, &draft, Times::This).unwrap();
        let popup = json!({"method": "popup", "minutes": 5});
        let email = json!({"method": "email", "minutes": 60});
        assert_eq!(
            sent(&server)[1].json(),
            json!({"reminders": {"useDefault": false, "overrides": [popup, email]}})
        );
        assert!(sent(&server)[1].path.ends_with("sendUpdates=none"));
    }

    #[test]
    fn only_the_reminder_shown_changes_and_none_leaves_none() {
        let popup = |minutes: u32| json!({"method": "popup", "minutes": minutes});
        let email = |minutes: u32| json!({"method": "email", "minutes": minutes});
        let there = json!([popup(10), email(10), email(1440)]);
        assert_eq!(REMINDERS.shown(&there), Some(10));
        for (chosen, left) in [
            (Some(5), vec![popup(5), email(10), email(1440)]),
            (Some(2000), vec![popup(2000), email(10), email(1440)]),
            (None, vec![]),
        ] {
            assert_eq!(REMINDERS.with(&there, chosen), left);
        }
        // An email that is the last one stays an email.
        let last = json!([popup(10), email(5)]);
        assert_eq!(REMINDERS.shown(&last), Some(5));
        assert_eq!(REMINDERS.with(&last, Some(15)), [email(15), popup(10)]);
        assert_eq!(REMINDERS.with(&last, Some(10)), [email(10), popup(10)]);
        assert_eq!(REMINDERS.with(&json!([]), Some(15)), [popup(15)]);
        // Chosen twice, it is there once.
        let two = json!([popup(10), popup(60)]);
        assert_eq!(REMINDERS.with(&two, Some(60)), [popup(60)]);
        // Google takes five at most.
        let five = json!([popup(10), popup(20), popup(30), email(40), email(50)]);
        assert_eq!(REMINDERS.with(&five, Some(0)).len(), 5);
    }

    #[test]
    fn a_reminder_before_another_whose_reply_got_lost_is_not_said_to_be_changed_elsewhere() {
        let server = Server::start(&["www.googleapis.com"]);
        let mut item = invited();
        item["reminders"] = json!({"useDefault": false, "overrides": [
            {"method": "popup", "minutes": 10}, {"method": "email", "minutes": 60}]});
        let event = google().read("ana@example.com", &item).unwrap();
        let now = std::sync::Mutex::new(item);
        server.handle(move |asked| {
            let mut now = now.lock().unwrap();
            if asked.method != "PATCH" {
                return Some(Reply::json(200, &now));
            }
            now["reminders"] = asked.json()["reminders"].clone();
            Some(Reply::status(502))
        });
        let mut draft = Draft::of(&event);
        draft.reminder = Some(1440);
        google().update(&event, &draft, Times::This).unwrap();
        assert_eq!(sent(&server).len(), 1);
    }

    #[test]
    fn a_new_event_has_the_reminder_chosen_or_none_at_all() {
        let made = |reminder| {
            let draft = Draft {
                reminder,
                ..draft()
            };
            google().made("ana@example.com", &draft)["reminders"].clone()
        };
        let popup = json!([{"method": "popup", "minutes": 30}]);
        assert_eq!(
            made(Some(30)),
            json!({"useDefault": false, "overrides": popup})
        );
        assert_eq!(made(None), json!({"useDefault": false, "overrides": []}));
    }

    #[test]
    fn a_calendar_says_what_it_reminds_by_and_a_guest_sets_their_own() {
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|_| {
            Some(Reply::json(
                200,
                &json!({"items": [
                    {"id": "ana@example.com", "accessRole": "owner", "primary": true,
                     "defaultReminders": [{"method": "popup", "minutes": 30}]},
                    {"id": "gym@group.calendar.google.com", "accessRole": "owner",
                     "defaultReminders": []},
                    {"id": "leo@example.com", "accessRole": "writer"},
                ]}),
            ))
        });
        let calendars = google().calendars().unwrap();
        let reminds: Vec<_> = calendars.iter().map(|c| c.reminds).collect();
        assert_eq!(
            reminds,
            [Reminds::Before(30), Reminds::Never, Reminds::Unsaid]
        );
        let event = google().read("ana@example.com", &invited()).unwrap();
        assert!(!event.editable(&calendars[0]) && event.remindable(&calendars[0]));
        assert!(!event.remindable(&calendars[2]), "a colleague's");
        let mut whole = invited();
        whole["recurringEventId"] = json!(null);
        whole["recurrence"] = json!(["RRULE:FREQ=WEEKLY"]);
        let whole = google().read("ana@example.com", &whole).unwrap();
        assert!(!whole.remindable(&calendars[0]), "every time at once");
    }

    #[test]
    fn a_change_whose_reply_got_lost_is_not_made_twice() {
        let mut mine = invited();
        mine["organizer"] = json!({"email": "ana@example.com", "self": true});
        let event = google().read("ana@example.com", &mine).unwrap();
        let mut draft = Draft::of(&event);
        draft.title = "Plans ".into();
        draft.notes = "Bring notes\n".into();
        draft.guests[0].email = "zoe@example.com".into();
        let server = Server::start(&["www.googleapis.com"]);
        let now = std::sync::Mutex::new(mine);
        server.handle(move |asked| {
            let mut now = now.lock().unwrap();
            if asked.method != "PATCH" {
                return Some(Reply::json(200, &now));
            }
            for (field, value) in asked.json().as_object().unwrap() {
                now[field] = value.clone();
            }
            Some(Reply::status(502))
        });
        let changed = google().update(&event, &draft, Times::This).unwrap();
        assert_eq!(changed.title, "Plans");
        assert_eq!(changed.guests[0].email, "zoe@example.com");
        let sent = sent(&server);
        assert_eq!(sent.len(), 1, "the guests hear of it once");
        assert_eq!(sent[0].json()["attendees"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn a_new_repeating_event_is_its_first_time_and_never_the_whole() {
        for is_read in [true, false] {
            let server = Server::start(&["www.googleapis.com"]);
            server.handle(move |asked| {
                let mut whole = invited();
                whole["id"] = json!("e1");
                whole["organizer"] = json!({"email": "ana@example.com", "self": true});
                whole["recurringEventId"] = json!(null);
                whole["recurrence"] = json!(["RRULE:FREQ=WEEKLY"]);
                let mut second = invited();
                second["id"] = json!("e1_20261229T090000Z");
                second["start"]["dateTime"] = json!("2026-12-29T10:00:00+01:00");
                second["end"]["dateTime"] = json!("2026-12-29T11:00:00+01:00");
                Some(match (asked.path.contains("/instances"), is_read) {
                    (true, true) => Reply::json(200, &json!({"items": [second, invited()]})),
                    (true, false) => Reply::status(500),
                    _ => Reply::json(200, &whole),
                })
            });
            let event = google().create("ana@example.com", &draft()).unwrap();
            assert_eq!(event.series.as_deref(), Some("e1"));
            let mut moved = Draft::of(&event);
            moved.title = "Moved".into();
            let before = sent(&server).len();
            if is_read {
                assert_eq!(event.id, "e1_20261222T090000Z");
                continue;
            }
            // Only the series is known: one time of it cannot be meant.
            assert!(!event.can_change);
            assert!(google().update(&event, &moved, Times::This).is_err());
            assert!(google().delete(&event, Times::This).is_err());
            assert_eq!(sent(&server).len(), before);
        }
    }

    #[test]
    fn notes_of_plain_lines_are_written_over_and_formatted_ones_are_not() {
        for (kept, is_text) in [
            ("One\nTwo\n", true),
            ("5 < 6 & more", true),
            ("One<br>Two<br><br>Three &amp; four", true),
            ("<p>One</p>\n<p>Two</p>", true),
            ("", true),
            ("<p>Bring <b>notes</b></p>", false),
            ("<ul><li>One</li></ul>", false),
            (
                "One<br><a href=\"https://example.com/a\">the agenda</a>",
                false,
            ),
            ("One\nTwo<br>Three", false),
            // Written as text, it would become a tag.
            ("One<br>&lt;b&gt;Two&lt;/b&gt;", false),
        ] {
            let server = Server::start(&["www.googleapis.com"]);
            let mut item = invited();
            item["description"] = json!(kept);
            let event = google().read("ana@example.com", &item).unwrap();
            server.handle(move |_| Some(Reply::json(200, &item)));
            assert_eq!(google().notes_are_text(&event).unwrap(), is_text, "{kept}");
            let mut draft = Draft::of(&event);
            draft.title = "Another title".into();
            google().update(&event, &draft, Times::This).unwrap();
            assert!(sent(&server)[0].json()["description"].is_null(), "{kept}");
            draft.notes = "Mine\n\nin lines".into();
            let written = google().update(&event, &draft, Times::This);
            assert_eq!(written.is_ok(), is_text, "{kept}");
            let sent = sent(&server);
            assert_eq!(sent.len(), 1 + usize::from(is_text), "{kept}");
            if is_text {
                assert_eq!(sent[1].json()["description"], "Mine\n\nin lines");
            } else {
                assert!(written.unwrap_err().is::<NotAllowed>(), "{kept}");
            }
        }
    }

    #[test]
    fn notes_too_long_to_be_read_whole_are_not_written_over() {
        let server = Server::start(&["www.googleapis.com"]);
        let mut item = invited();
        item["description"] = json!("a".repeat(MOST_NOTES + 5));
        let event = google().read("ana@example.com", &item).unwrap();
        server.handle(move |_| Some(Reply::json(200, &item)));
        let mut draft = Draft::of(&event);
        draft.notes = "Short".into();
        let refused = google().update(&event, &draft, Times::This).unwrap_err();
        assert!(refused.is::<NotAllowed>());
        assert!(sent(&server).is_empty());
    }

    #[test]
    fn someone_invited_since_to_a_single_meeting_does_not_hear_it_is_deleted() {
        let server = Server::start(&["www.googleapis.com"]);
        let mut mine = invited();
        mine["organizer"] = json!({"email": "ana@example.com", "self": true});
        mine["recurringEventId"] = json!(null);
        let event = google().read("ana@example.com", &mine).unwrap();
        mine["attendees"]
            .as_array_mut()
            .unwrap()
            .push(json!({"email": "eve@example.com"}));
        server.handle(move |_| Some(Reply::json(200, &mine)));
        let refused = google().delete(&event, Times::All).unwrap_err();
        assert!(refused.is::<crate::calendar::Changed>());
        assert!(sent(&server).is_empty());
    }

    #[test]
    fn an_answer_is_for_the_address_invited_and_never_a_colleagues() {
        let server = Server::start(&["www.googleapis.com"]);
        let mut item = invited();
        item["attendees"][1]["email"] = json!("ana.b@example.com");
        let now = item.clone();
        server.handle(move |_| Some(Reply::json(200, &now)));
        let event = google().read("ana@example.com", &item).unwrap();
        google().answer(&event, Answer::Yes, Times::This).unwrap();
        let told = sent(&server)[0].json();
        assert_eq!(told["attendeesOmitted"], true);
        assert_eq!(
            told["attendees"],
            json!([{"email": "ana.b@example.com", "responseStatus": "accepted"}])
        );
        let theirs = google().read("pat@example.com", &item).unwrap();
        let refused = google().answer(&theirs, Answer::No, Times::This);
        assert!(refused.unwrap_err().is::<NotAllowed>());
        assert_eq!(sent(&server).len(), 1);
        // The whole series is answered by its own id.
        google().answer(&event, Answer::No, Times::All).unwrap();
        let ids: Vec<bool> = sent(&server)
            .iter()
            .map(|asked| asked.path.contains("/events/e1?"))
            .collect();
        assert_eq!(ids, [false, true]);
    }

    #[test]
    fn an_answer_whose_reply_got_lost_is_looked_at_before_it_is_sent_again() {
        let event = google().read("ana@example.com", &invited()).unwrap();
        for (taken, times) in [(true, 1), (false, 2)] {
            let server = Server::start(&["www.googleapis.com"]);
            server.handle(move |asked| {
                let mut now = invited();
                if taken {
                    now["attendees"][1]["responseStatus"] = json!("declined");
                }
                Some(match asked.method.as_str() {
                    "PATCH" => Reply::status(502),
                    _ => Reply::json(200, &now),
                })
            });
            let told = google().answer(&event, Answer::No, Times::This);
            assert_eq!(told.is_ok(), taken);
            assert_eq!(sent(&server).len(), times);
        }
    }

    #[test]
    fn an_answer_is_not_sent_again_when_what_it_was_before_cannot_be_read() {
        let event = google().read("ana@example.com", &invited()).unwrap();
        type Edit = fn(&mut Value);
        let edits: [Edit; 4] = [
            |own| own["responseStatus"] = json!(null),
            |own| own["email"] = json!("ana@example.org"),
            |own| own["responseStatus"] = json!("tentative"),
            |own| own["self"] = json!(false),
        ];
        for edit in edits {
            let server = Server::start(&["www.googleapis.com"]);
            let asked_for = std::sync::atomic::AtomicBool::new(false);
            server.handle(move |asked| {
                let mut now = invited();
                if asked.method == "PATCH" {
                    asked_for.store(true, std::sync::atomic::Ordering::SeqCst);
                    return Some(Reply::status(502));
                }
                if asked_for.load(std::sync::atomic::Ordering::SeqCst) {
                    edit(&mut now["attendees"][1]);
                }
                Some(Reply::json(200, &now))
            });
            let told = google().answer(&event, Answer::No, Times::This);
            assert!(told.unwrap_err().is::<Unsure>());
            assert_eq!(sent(&server).len(), 1);
        }
    }

    #[test]
    fn someone_invited_elsewhere_meanwhile_hears_of_nothing() {
        let mut mine = invited();
        mine["organizer"] = json!({"email": "ana@example.com", "self": true});
        let event = google().read("ana@example.com", &mine).unwrap();
        let eve = json!({"email": "eve@example.com", "responseStatus": "needsAction"});
        mine["attendees"].as_array_mut().unwrap().push(eve);
        let mut left_out = mine.clone();
        left_out["attendees"].as_array_mut().unwrap().pop();
        left_out["attendeesOmitted"] = json!(true);
        for now in [mine, left_out] {
            let server = Server::start(&["www.googleapis.com"]);
            server.handle(move |_| Some(Reply::json(200, &now)));
            let mut draft = Draft::of(&event);
            draft.title = "Raises".into();
            assert!(google().update(&event, &draft, Times::This).is_err());
            draft.guests.push(Guest {
                email: "pat@example.com".into(),
                ..Guest::default()
            });
            assert!(google().update(&event, &draft, Times::This).is_err());
            assert!(google().delete(&event, Times::This).is_err());
            assert!(sent(&server).is_empty());
        }
    }

    #[test]
    fn someone_invited_here_and_elsewhere_is_no_stranger() {
        let server = Server::start(&["www.googleapis.com"]);
        let mut mine = invited();
        mine["organizer"] = json!({"email": "ana@example.com", "self": true});
        let event = google().read("ana@example.com", &mine).unwrap();
        let pat = json!({"email": "Pat@example.com", "responseStatus": "needsAction"});
        mine["attendees"].as_array_mut().unwrap().push(pat);
        server.handle(move |_| Some(Reply::json(200, &mine)));
        let mut draft = Draft::of(&event);
        draft.title = "Raises".into();
        draft.guests.push(Guest {
            email: "pat@example.com".into(),
            ..Guest::default()
        });
        google().update(&event, &draft, Times::This).unwrap();
        assert_eq!(sent(&server)[0].json()["summary"], "Raises");
    }

    #[test]
    fn more_guests_than_are_read_hear_of_nothing() {
        let server = Server::start(&["www.googleapis.com"]);
        let mut mine = invited();
        mine["organizer"] = json!({"email": "ana@example.com", "self": true});
        let many = (0..=MOST_GUESTS).map(|i| json!({"email": format!("g{i}@example.com")}));
        mine["attendees"] = many.collect();
        let event = google().read("ana@example.com", &mine).unwrap();
        server.handle(move |_| Some(Reply::json(200, &mine)));
        let mut draft = Draft::of(&event);
        draft.title = "Raises".into();
        let renamed = google().update(&event, &draft, Times::This).unwrap_err();
        let deleted = google().delete(&event, Times::This).unwrap_err();
        for refused in [renamed, deleted] {
            assert!(refused.is::<NotAllowed>());
        }
        assert!(sent(&server).is_empty());
    }

    #[test]
    fn a_meeting_is_deleted_as_it_was_just_read_and_never_when_it_cannot_be() {
        let mut mine = invited();
        mine["organizer"] = json!({"email": "ana@example.com", "self": true});
        let event = google().read("ana@example.com", &mine).unwrap();
        let mut unreadable = mine.clone();
        unreadable["start"] = json!({"dateTime": "tomorrow"});
        let mut called_off = mine.clone();
        called_off["status"] = json!("cancelled");
        for (now, is_done, asked) in [
            (mine, true, 1),
            (unreadable, false, 0),
            (called_off, true, 0),
        ] {
            let server = Server::start(&["www.googleapis.com"]);
            let etag = now["etag"].as_str().map(String::from);
            assert!(etag.is_some());
            server.handle(move |_| Some(Reply::json(200, &now)));
            assert_eq!(google().delete(&event, Times::This).is_ok(), is_done);
            let sent = sent(&server);
            assert_eq!(sent.len(), asked);
            assert!(
                sent.iter()
                    .all(|asked| asked.header("if-match") == etag.as_deref())
            );
        }
    }

    #[test]
    fn guests_the_user_has_not_seen_hear_of_nothing() {
        let server = Server::start(&["www.googleapis.com"]);
        let mut mine = invited();
        mine["organizer"] = json!({"email": "ana@example.com", "self": true});
        let now = mine.clone();
        server.handle(move |_| Some(Reply::json(200, &now)));
        mine["attendees"] = json!(null);
        let event = google().read("ana@example.com", &mine).unwrap();
        let mut draft = Draft::of(&event);
        draft.title = "Raises".into();
        let renamed = google().update(&event, &draft, Times::This).unwrap_err();
        let deleted = google().delete(&event, Times::This).unwrap_err();
        for refused in [renamed, deleted] {
            assert!(refused.is::<crate::calendar::Changed>());
        }
        assert!(sent(&server).is_empty());
        draft = Draft::of(&event);
        draft.reminder = Some(5);
        google().update(&event, &draft, Times::This).unwrap();
        assert!(sent(&server)[0].path.ends_with("sendUpdates=none"));
    }

    #[test]
    fn a_guest_who_may_change_a_meeting_is_still_a_guest() {
        let mut item = invited();
        item["guestsCanModify"] = json!(true);
        let event = google().read("ana@example.com", &item).unwrap();
        assert!(event.can_change && !event.mine);
        assert_eq!(event.answer, Some(Answer::Waiting));
    }

    #[test]
    fn a_whole_series_is_deleted_by_its_own_id_and_what_is_gone_is_deleted() {
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|_| Some(Reply::status(204)));
        let event = google().read("ana@example.com", &invited()).unwrap();
        google().delete(&event, Times::This).unwrap();
        google().delete(&event, Times::All).unwrap();
        let paths: Vec<String> = server.log().into_iter().map(|asked| asked.path).collect();
        assert_eq!(
            paths,
            [
                format!("{EVENTS}/e1_20261222T090000Z?sendUpdates=all"),
                format!("{EVENTS}/e1?sendUpdates=all")
            ]
        );
        server.handle(|_| Some(Reply::status(410)));
        google().delete(&event, Times::This).unwrap();
    }

    #[test]
    fn what_cannot_be_an_event_is_left_out_and_what_is_too_long_is_cut() {
        let mut item = invited();
        item["summary"] = json!("é".repeat(5_000));
        let event = google().read("ana@example.com", &item).unwrap();
        assert_eq!(event.title.chars().count(), MOST_IN_A_LINE);
        item["end"] = json!({"date": "2026-12-23"});
        assert!(google().read("ana@example.com", &item).is_none());
        item["end"] = json!({"dateTime": "2026-12-22T09:00:00+01:00"});
        assert!(google().read("ana@example.com", &item).is_none());
    }

    #[test]
    fn notes_are_html_only_with_a_tag_in_them() {
        assert_eq!(plain("see <img src=x> there"), "see there");
        for text in [
            "2 < 3 and 5 > 4",
            "Ana <ana@example.com>",
            "<https://a.example>",
        ] {
            assert_eq!(plain(text), text);
        }
    }

    #[test]
    fn a_link_in_the_notes_keeps_its_address() {
        let url = "https://us02web.zoom.us/j/1?pwd=x";
        let said = format!("Join: <a href=\"{url}\">{url}</a><br>Bye");
        assert_eq!(plain(&said), format!("Join: {url}\nBye"));
        let named = format!("<p><a href=\"{url}\">Join <b>Zoom</b></a> now</p>");
        assert_eq!(plain(&named), format!("Join Zoom ({url}) now"));
        for notes in [said, named] {
            let mut item = invited();
            item["conferenceData"] = json!(null);
            item["description"] = json!(notes);
            let event = google().read("ana@example.com", &item).unwrap();
            assert_eq!(event.join.as_deref(), Some(url));
        }
        assert_eq!(
            plain("<a href=\"mailto:leo@example.com\">leo@example.com</a>"),
            "leo@example.com"
        );
        assert_eq!(plain("<a href=\"javascript:x()\">Open</a>"), "Open");
        assert_eq!(plain("One\n<b>Two</b>\nThree"), "One\nTwo\nThree");
    }

    #[test]
    fn more_pages_than_are_read_is_no_answer() {
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|_| {
            Some(Reply::json(
                200,
                &json!({"items": [], "nextPageToken": "more"}),
            ))
        });
        let at = "2026-12-01T00:00:00Z".parse().unwrap();
        assert!(google().events("c", at, at).is_err());
        assert_eq!(server.requests(), MAX_PAGES);
    }

    fn asked(words: &Words) -> Asked<'_> {
        Asked {
            words,
            now: "2026-12-22T09:00:00Z".parse().unwrap(),
            wanted: &|| true,
        }
    }

    #[test]
    fn a_search_reads_any_time_and_gives_a_series_its_next_time() {
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|asked| {
            let mut one = invited();
            let answer = if asked.path.contains("iCalUID=") {
                one["id"] = json!("whole_20261228T100000Z");
                one["recurringEventId"] = json!("whole");
                json!({"items": [one]})
            } else {
                let mut whole = invited();
                whole["id"] = json!("whole");
                whole["recurrence"] = json!(["RRULE:FREQ=WEEKLY"]);
                let mut other = invited();
                other["summary"] = json!("Out of office");
                other["description"] = json!("");
                json!({"items": [one, whole, other]})
            };
            Some(Reply::json(200, &answer))
        });
        let title = invited()["summary"].as_str().unwrap().to_uppercase();
        let words = Words::new(&title).unwrap();
        let found = google().search("ana@example.com", &asked(&words)).unwrap();
        assert_eq!(found.limits, Default::default());
        let ids: Vec<&str> = found.events.iter().map(|event| event.id.as_str()).collect();
        assert_eq!(ids.len(), 2, "what does not have the words is left out");
        assert_eq!(ids[1], "whole_20261228T100000Z");
        let log = server.log();
        assert_eq!(log.len(), 2);
        assert!(log[0].path.contains("q=") && !log[0].path.contains("timeMin"));
        assert!(log[1].path.contains("timeMin=2026-12-22T09"));
        assert!(log[1].path.contains("orderBy=startTime"));
    }

    #[test]
    fn a_series_that_is_over_is_found_at_its_last_time() {
        let server = Server::start(&["www.googleapis.com"]);
        server.handle(|asked| {
            let at = |id: &str| {
                let mut one = invited();
                one["id"] = json!(id);
                one
            };
            Some(Reply::json(
                200,
                &match asked.path.contains("timeMax") {
                    true => json!({"items": [at("first"), at("last")]}),
                    false => json!({"items": []}),
                },
            ))
        });
        let now = "2026-12-22T09:00:00Z".parse().unwrap();
        let last = google().next_of("ana@example.com", "u", now, &|| true);
        assert_eq!(last.unwrap().unwrap().id, "last");
        let requests = server.requests();
        let none = google().next_of("ana@example.com", "u", now, &|| false);
        assert_eq!(none.unwrap(), None);
        assert_eq!(server.requests(), requests, "nobody waits for it");
    }

    fn people(emails: &[&str]) -> Vec<String> {
        emails.iter().map(|email| email.to_string()).collect()
    }

    #[test]
    fn a_guest_whose_calendar_is_not_seen_is_never_free() {
        let server = Server::start(&["www.googleapis.com"]);
        server.reply(
            "/calendar/v3/freeBusy",
            Reply::json(
                200,
                &json!({"calendars": {
                    "Jonah@example.com": {"busy": [
                        {"start": "2026-12-22T10:00:00+01:00", "end": "2026-12-22T11:00:00+01:00"},
                    ]},
                    "free@example.com": {"busy": []},
                    "out@other.org": {
                        "errors": [{"domain": "global", "reason": "notFound"}], "busy": [],
                    },
                    "down@example.com": {
                        "errors": [{"domain": "global", "reason": "internalError"}], "busy": [],
                    },
                    "odd@example.com": {"busy": [{"start": "soon", "end": "later"}]},
                }}),
            ),
        );
        let (from, to) = asked_span();
        let asked = people(&[
            "jonah@example.com",
            "free@example.com",
            "out@other.org",
            "down@example.com",
            "odd@example.com",
            "missing@example.com",
        ]);
        let seen = google().busy(&asked, from, to).unwrap();
        let ten = (at("2026-12-22T09:00:00Z"), at("2026-12-22T10:00:00Z"));
        assert_eq!(
            seen,
            [
                Seen::Busy(vec![ten]),
                Seen::Busy(Vec::new()),
                Seen::Hidden,
                Seen::Unread,
                Seen::Unread,
                Seen::Unread,
            ]
        );
        let sent: Value = serde_json::from_slice(&server.log()[0].body).unwrap();
        assert_eq!(sent["items"].as_array().unwrap().len(), asked.len());
        assert_eq!(sent["timeMin"], "2026-12-21T00:00:00Z");
    }

    #[test]
    fn many_guests_are_asked_about_by_fifty_and_an_old_sign_in_says_so() {
        let server = Server::start(&["www.googleapis.com"]);
        server.reply(
            "/calendar/v3/freeBusy",
            Reply::json(200, &json!({"calendars": {}})),
        );
        let (from, to) = asked_span();
        let many: Vec<String> = (0..70).map(|n| format!("g{n}@example.com")).collect();
        assert_eq!(google().busy(&many, from, to).unwrap().len(), 70);
        assert_eq!(server.requests(), 2);
        let refused = json!({"error": {"errors": [{"reason": "insufficientPermissions"}]}});
        server.reply("/calendar/v3/freeBusy", Reply::json(403, &refused));
        let error = google().busy(&many, from, to).unwrap_err();
        assert!(error.is::<crate::calendar::SignInAgain>());
        // Nothing was changed: a lost answer is only offline.
        server.reply("/calendar/v3/freeBusy", Reply::status(502));
        let error = google().busy(&many, from, to).unwrap_err();
        assert!(error.is::<crate::mail::Offline>());
    }
}
