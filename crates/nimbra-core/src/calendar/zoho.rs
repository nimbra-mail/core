//! Zoho Calendar (API v1), with `ZohoCalendar.calendar.READ` and `ZohoCalendar.event.ALL`, and
//! `ZohoCalendar.calendar.CREATE` and `.DELETE` and `ZohoCalendar.freebusy.READ`, which a
//! sign-in may lack. An event is written as JSON in the `eventdata` parameter. It is changed
//! with PATCH, which leaves what is not named as it is, but for its reminders, which go: they
//! are always said again. PATCH adds guests and takes none away, which PUT does, with all that
//! is not named. An empty list, of guests or of reminders, is refused: none is not to name them.
//!
//! Times of repeating events are listed without their guests, but for the user, and without
//! reminders: those are in the list of whole events (`Zoho::between`).
//!
//! An invitation is not answered from here: what Zoho documents for it writes to every
//! guest, and does not say whether the organizer hears.
//!
//! The notes it is given are HTML to it: what looks like a tag goes, without a word. They are
//! sent escaped (`escaped`), and come back as they were typed.
//!
//! A calendar can be left out of what others see of when the user is busy
//! (`include_infreebusy`). Every event there is said to leave the user available, whatever was
//! asked: what is said of it is dropped as it is read (`Zoho::heard`), and never sent.
//!
//! The guests are written to when `notify_attendee` is there, even as `0`, and `false` is
//! refused: for a change nobody is to hear of, it is not named (`tell`).
//!
//! A group invited as one is apart from the guests, with its members. They are guests here:
//! they hear of a change like the others.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use anyhow::{Result, anyhow};
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, Utc};
use serde_json::{Value, json};

use super::api::{Api, is_no, segment, text};
use super::busy::{Seen, Span};
use super::google::{is_plain, plain};
use super::moving::is_only_text;
use super::remind::Way;
use super::repeat::from_its_first;
use super::search::{Asked, Found, Scanned};
use super::{
    Answer, Calendar, Changed, Changes, Draft, Event, Gone, Guest, MOST_GUESTS, MOST_NOTES,
    NotAllowed, Provider, Reminds, Repeat, Repeats, Service, Times, Unsure, When, series, stretch,
    twice, zone,
};
use super::{
    anew, color, colors, deleted, join_in, knows_who_hears, knows_who_loses, line, link, manage,
    one_line, same_address, short,
};
use crate::mail::RateLimited;
use anew::Anew;
use series::{Refused, Rule};

/// The longest stretch of events Zoho gives at once.
const RANGE: Duration = Duration::days(31);
/// How many of those are read to find an event in, before the one today is in and from it on:
/// half a year back and a year ahead, a few at a time (`MOST_AT_ONCE`).
const SEARCHED: (i64, i64) = (6, 13);
/// How much a search reads at once for each of its calendars, and how much is read in a while, all
/// told, before a search asks for no more: Zoho refuses requests once it had many.
/// What was read is known for the next letter typed, which goes on from there.
const MOST_AT_ONCE: usize = 8;
const MOST_LATELY: usize = 60;
/// The longest event sent. A longer address is refused before it leaves, and nothing would
/// tell that from an answer that got lost.
const LONGEST: usize = 60_000;
/// Asks for the notes too.
const WITH_NOTES: [(&str, &str); 1] = [("Accept", "application/json+large")];

/// Whether each calendar, by its account and its id, counts in when the user is busy, as the
/// list of calendars last said. Kept for as long as the app runs: Zoho refuses requests once
/// it had many.
static COUNTED: LazyLock<Mutex<HashMap<(String, String), bool>>> = LazyLock::new(Mutex::default);

mod moving;

/// How far a search has read a calendar.
struct Look<'a> {
    calendar: &'a str,
    between: Option<(DateTime<Utc>, DateTime<Utc>)>,
    is_over: bool,
    has_failed: bool,
}

impl<'a> Look<'a> {
    fn new(calendar: &'a str) -> Self {
        Look {
            calendar,
            between: None,
            is_over: false,
            has_failed: false,
        }
    }
}

pub(super) struct Zoho(pub Api, pub Scanned);

impl Zoho {
    fn known_to_count(&self, calendar: &str) -> Option<bool> {
        let known = COUNTED.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (self.0.account.clone(), calendar.to_string());
        known.get(&key).copied()
    }

    fn remember(&self, calendar: &str, counts: bool) {
        let mut known = COUNTED.lock().unwrap_or_else(PoisonError::into_inner);
        known.insert((self.0.account.clone(), calendar.to_string()), counts);
    }

    /// Whether what `calendar` says of the user being available is about its events. The list
    /// of calendars is asked for only when it was not read yet.
    fn counts(&self, calendar: &str) -> Result<bool> {
        if let Some(counts) = self.known_to_count(calendar) {
            return Ok(counts);
        }
        self.calendars()?;
        let counts = self.known_to_count(calendar).unwrap_or(true);
        // One that is not listed is not asked about again.
        self.remember(calendar, counts);
        Ok(counts)
    }

    /// Takes out of `items`, read in `calendar`, an availability that is not theirs. Only one
    /// that says the user is available is worth a request.
    fn heard(&self, calendar: &str, items: &mut [Value]) -> Result<()> {
        let counts = match items.iter().any(is_free) {
            true => self.counts(calendar)?,
            false => self.known_to_count(calendar).unwrap_or(true),
        };
        if !counts {
            items
                .iter_mut()
                .for_each(|item| forget(item, "transparency"));
        }
        Ok(())
    }

    /// `draft` as `calendar` can have it.
    fn fitting(&self, calendar: &str, draft: &Draft) -> Result<Draft> {
        Ok(Draft {
            free: draft.free && self.counts(calendar)?,
            ..draft.clone()
        })
    }

    /// Zoho has no search of events, and gives them 31 days at a time: those around today are
    /// read, and searched here. The nearest are read in every calendar before the next are in
    /// any: there may be too much for one go.
    fn look_around(&self, calendars: &[String], asked: &Asked) -> (Found, Option<anyhow::Error>) {
        // The same stretches whenever it is asked, to know those read before.
        let starts = |stretch: i64| DateTime::UNIX_EPOCH + RANGE * stretch as i32;
        let today = (asked.now - DateTime::UNIX_EPOCH)
            .num_days()
            .div_euclid(RANGE.num_days());
        let mut stretches: Vec<i64> = (today - SEARCHED.0..today + SEARCHED.1).collect();
        // What comes before what is over.
        stretches.sort_by_key(|stretch| ((stretch - today).abs(), stretch < &today));
        let mut looks: Vec<Look> = calendars
            .iter()
            .map(|calendar| Look::new(calendar))
            .collect();
        let (mut found, mut failed) = (Found::default(), None);
        let before = self.0.read_lately();
        let most = MOST_AT_ONCE * calendars.len();
        let mut is_refused = false;
        for stretch in stretches {
            let (from, to) = (starts(stretch), starts(stretch + 1));
            looks.retain_mut(|look| {
                if look.is_over || !(asked.wanted)() {
                    return true;
                }
                let lately = self.0.read_lately();
                let is_enough =
                    is_refused || lately >= MOST_LATELY || lately.saturating_sub(before) >= most;
                if is_enough && !self.1.knows(look.calendar, stretch) {
                    look.is_over = true;
                    return true;
                }
                let read = || self.events(look.calendar, from, to);
                match self.1.read(look.calendar, stretch, read, asked.words) {
                    Ok(events) => {
                        let (first, last) = look.between.unwrap_or((from, to));
                        look.between = Some((first.min(from), last.max(to)));
                        for event in events {
                            let is_it = |known: &Event| {
                                (&known.calendar, &known.id) == (&event.calendar, &event.id)
                            };
                            if !found.events.iter().any(is_it) {
                                found.events.push(event);
                            }
                        }
                    }
                    Err(error) if error.is::<RateLimited>() => {
                        (is_refused, look.is_over) = (true, true);
                    }
                    // Gone since the list was read, or refused for good.
                    Err(error) if error.is::<Gone>() || error.is::<NotAllowed>() => return false,
                    Err(error) => {
                        (look.is_over, look.has_failed) = (true, true);
                        failed.get_or_insert(error);
                    }
                }
                true
            });
        }
        // Where all of them were searched.
        let between = looks.iter().map(|look| look.between);
        found.limits.between = between
            .reduce(|one, other| {
                let ((from, to), (first, last)) = (one?, other?);
                Some((from.max(first), to.min(last)))
            })
            .flatten();
        let is_unread = |look: &Look| look.between.is_none() && !look.has_failed;
        found.limits.unread = looks.iter().any(is_unread);
        (found, failed)
    }

    fn path(calendar: &str, id: &str) -> String {
        format!("/calendars/{}/events/{}", segment(calendar), segment(id))
    }

    pub(super) fn read(&self, calendar: &str, item: &Value) -> Option<Event> {
        if is_deleted(item) {
            return None;
        }
        let uid = item["uid"].as_str()?.to_string();
        let times = &item["dateandtime"];
        let day = item["isallday"] == true;
        let start = when(&times["start"], day).or_else(|| when(&item["start"], day))?;
        let end = match (
            start,
            when(&times["end"], day).or_else(|| when(&item["end"], day))?,
        ) {
            // Zoho names the day after the last, or the first again for a single one.
            (When::Day(first), When::Day(after)) => When::Day(after.max(first.succ_opt()?)),
            (_, end) => end,
        };
        let (start, end) = stretch(start, end)?;
        let mut everyone: Vec<Guest> = Vec::new();
        let invited = item["attendees"].as_array().into_iter().flatten();
        for guest in invited.chain(in_groups(item)).map(person) {
            let is_there = |known: &Guest| same_address(&known.email, &guest.email);
            if !guest.email.is_empty()
                && everyone.len() < MOST_GUESTS
                && !everyone.iter().any(is_there)
            {
                everyone.push(guest);
            }
        }
        let organizer = text(&item["organizer"]);
        let own = |email: &str| email.eq_ignore_ascii_case(&self.0.email);
        let mine = item["role"] == "organizer" || organizer.is_empty() || own(&organizer);
        let answer = (!mine)
            .then(|| everyone.iter().find(|guest| own(&guest.email)))
            .flatten()
            .map(|guest| guest.answer);
        // Named in any way at all, it is one time of a repeating event.
        let named = match &item["recurrenceid"] {
            Value::Null => String::new(),
            Value::String(id) => id.trim().to_string(),
            other => other.to_string(),
        };
        let repeats =
            !named.is_empty() || item["rrule"].as_str().is_some_and(|rule| !rule.is_empty());
        let recurrence = match named {
            id if id.is_empty() && repeats => stamp(start),
            id => id,
        };
        let original =
            when(&json!(recurrence), day).filter(|at| repeats && at.is_day() == start.is_day());
        let private = item["title"].is_null();
        let place = line(&item["location"]);
        let notes = short(notes_of(item), MOST_NOTES);
        Some(Event {
            // Zoho names every time of a repeating event by the same `uid`: which time it is
            // goes after it.
            id: if repeats {
                format!("{uid}\n{recurrence}")
            } else {
                uid.clone()
            },
            account: self.0.account.clone(),
            calendar: calendar.to_string(),
            series: repeats.then(|| uid.clone()),
            uid,
            original,
            changed_alone: repeats && is_changed_alone(item),
            title: line(&item["title"]),
            start,
            end,
            join: [
                &item["conference_data"]["meetingdata"]["meeting_link"],
                &item["app_data"]["meetingdata"]["meetinglink"],
                &item["conf_data"]["joinLink"],
            ]
            .into_iter()
            .find_map(|url| link(url.as_str()?))
            .or_else(|| join_in(&place, &notes)),
            place,
            notes,
            page: item["viewEventURL"].as_str().and_then(link),
            made_by: None,
            organizer: (!organizer.is_empty()).then(|| Guest {
                answer: Answer::Yes,
                email: organizer.clone(),
                ..Guest::default()
            }),
            guests: everyone
                .into_iter()
                .filter(|guest| !own(&guest.email))
                .collect(),
            mine,
            // Which time it is could not be read: a change would be made to every one.
            can_change: mine && (!repeats || original.is_some()),
            answer,
            free: is_free(item),
            private,
            marked_private: !private && item["isprivate"] == true,
            // Where Zoho does not say, what is shown could be wrong.
            can_set_free: !item["transparency"].is_null(),
            can_set_private: item["isprivate"].is_boolean(),
            reminder: REMINDERS.shown(&item["reminders"]),
            color: None,
        })
    }

    /// What `calendar` has between two moments, as Zoho says it, each time of a repeating
    /// event with the guests and the reminders of the whole, and what else Zoho leaves out of
    /// it: 31 days at most.
    fn between(
        &self,
        calendar: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<Value>> {
        let whole = self.listed(calendar, from, to, false)?;
        let repeats = |item: &Value| {
            let is_blank = super::moving::is_blank;
            !is_blank(&item["rrule"]) || !is_blank(&item["recurrenceid"])
        };
        // Zoho refuses requests once it had many: the times are asked for where there are some.
        if !whole.iter().any(repeats) {
            return Ok(whole);
        }
        let mut items = self.listed(calendar, from, to, true)?;
        for item in &mut items {
            let Some(whole) = whole_of(&whole, item) else {
                continue;
            };
            for name in ["attendees", "group_attendees", "group_list", "reminders"] {
                if !whole[name].is_null() {
                    item[name] = whole[name].clone();
                }
            }
            for name in ["isprivate", "transparency"] {
                if item[name].is_null() && !whole[name].is_null() {
                    item[name] = whole[name].clone();
                }
            }
        }
        Ok(items)
    }

    /// The times of what `calendar` has between two moments (`each`), or the events they are
    /// of: a repeating one once, and each of its times changed alone.
    fn listed(
        &self,
        calendar: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        each: bool,
    ) -> Result<Vec<Value>> {
        let range = json!({"start": stamp(When::At(from)), "end": stamp(When::At(to))});
        let answer = self.0.ask(
            "GET",
            &format!("/calendars/{}/events", segment(calendar)),
            &[
                ("range", &range.to_string()),
                ("byinstance", if each { "true" } else { "false" }),
            ],
            &WITH_NOTES,
            None,
        )?;
        let mut items = answer["events"].as_array().cloned().unwrap_or_default();
        for item in &mut items {
            // Whether a list says it of formatted notes is not known: nothing is not taken for
            // a no, as it is of an event asked for alone.
            if item["richtext_description"].is_null() {
                forget(item, "richtext_description");
            }
        }
        self.heard(calendar, &mut items)?;
        Ok(items)
    }

    /// `event` as it is by now, read the way it was first: a time of a repeating event has
    /// its own start only there. It is looked for where it was, then where it is `moved` to.
    /// `Changed` when it is in neither, `Gone` when it is nowhere.
    fn now(&self, event: &Event, moved: Option<When>) -> Result<(Event, Value)> {
        let places = [Some(event.start), moved.filter(|to| *to != event.start)];
        for place in places.into_iter().flatten() {
            let start = place.moment().to_utc();
            let around = self.between(
                &event.calendar,
                start - Duration::days(1),
                start + Duration::days(1),
            )?;
            let found = around.into_iter().find_map(|item| {
                let known = self.read(&event.calendar, &item)?;
                (known.id == event.id).then_some((known, item))
            });
            if let Some(found) = found {
                return Ok(found);
            }
        }
        let alone = self.alone(event, event.original)?;
        match is_deleted(&alone) {
            true => Err(Gone.into()),
            false => Err(Changed.into()),
        }
    }

    /// The event asked for by itself: one `time` of it, or the whole of it.
    fn alone(&self, event: &Event, time: Option<When>) -> Result<Value> {
        let time = time.map(stamp);
        let query: Vec<(&str, &str)> = time
            .iter()
            .map(|time| ("recurrenceid", time.as_str()))
            .collect();
        let mut answer = self
            .0
            .get(&Self::path(&event.calendar, &event.uid), &query)?;
        let found = answer["events"].get_mut(0);
        let mut found = found.map(Value::take).unwrap_or_default();
        self.heard(&event.calendar, std::slice::from_mut(&mut found))?;
        Ok(found)
    }

    /// The series `event` is one of. Asked for alone, Zoho gives a time of it that was changed
    /// or deleted by itself when there is one, without the rule.
    fn series(&self, event: &Event) -> Result<Value> {
        let alone = self.alone(event, None)?;
        if !is_changed_alone(&alone) && !super::moving::is_blank(&alone["rrule"]) {
            return Ok(alone);
        }
        let from = event.original.unwrap_or(event.start).moment().to_utc() - Duration::days(1);
        let around = self.listed(&event.calendar, from, from + RANGE, false)?;
        whole_of(&around, &json!({"uid": event.uid}))
            .cloned()
            .ok_or_else(|| anyhow!("Zoho did not say what the series is"))
    }

    /// Everyone invited, with what each is allowed: only the event asked for `alone` says it.
    /// `known` is the same event as the calendar has it: a guest it names and this answer
    /// does not would be left out of what is written, and one the user has not seen would
    /// hear of it. With those of them, and of the groups, who would hear.
    fn everyone(
        &self,
        event: &Event,
        known: &Event,
        draft: &Draft,
        changes: &Changes,
        alone: &Value,
    ) -> Result<(Vec<Value>, Vec<Guest>)> {
        names_groups(alone)?;
        let everyone = alone["attendees"].as_array();
        let everyone: Vec<Value> = everyone.into_iter().flatten().map(kept_guest).collect();
        // Nobody is taken out of a group from here.
        if in_groups(alone).any(|member| {
            let mut gone = changes.uninvited.iter();
            gone.any(|gone| same_address(gone, &text(&member["email"])))
        }) {
            return Err(NotAllowed.into());
        }
        let others = self.others(everyone.iter().chain(in_groups(alone)));
        let is_there = |guest: &Guest| {
            let mut others = others.iter();
            others.any(|other| same_address(&other.email, &guest.email))
        };
        if !known.guests.iter().all(is_there) {
            return Err(anyhow!("Zoho did not say who is invited"));
        }
        knows_who_hears(event, &draft.guests, &others)?;
        Ok((everyone, others))
    }

    /// The guests among an event's attendees, who can have the user among them.
    fn others<'a>(&self, attendees: impl Iterator<Item = &'a Value>) -> Vec<Guest> {
        attendees
            .map(person)
            .filter(|guest| !guest.email.is_empty() && !same_address(&guest.email, &self.0.email))
            .take(MOST_GUESTS)
            .collect()
    }

    /// Names the event that is meant, and which time of a repeating one. Without that, Zoho
    /// takes it for every time.
    fn named(event: &Event, times: Times) -> Result<Value> {
        let mut data = json!({"uid": event.uid});
        if times != Times::All && event.series.is_some() {
            let time = event
                .original
                .ok_or_else(|| anyhow!("Zoho did not say which time of the event this is"))?;
            data["recurrenceid"] = json!(stamp(time));
            data["recurrence_edittype"] = json!(match times {
                Times::Following => "following",
                _ => "only",
            });
        }
        Ok(data)
    }

    /// Zoho takes an event in the address it is asked by, which cannot be of any length.
    fn change(&self, method: &str, path: &str, data: &Value) -> Result<Value> {
        self.1.forget();
        let data = data.to_string();
        let escaped: String = url::form_urlencoded::byte_serialize(data.as_bytes()).collect();
        if escaped.len() > LONGEST {
            return Err(anyhow!("This event is too long for Zoho."));
        }
        self.0.ask(method, path, &[("eventdata", &data)], &[], None)
    }

    fn changed(&self, calendar: &str, answer: &Value) -> Result<Event> {
        let mut items = answer["events"].as_array().cloned().unwrap_or_default();
        // The change is made: no other request may fail now. Whether the calendar counts was
        // read before asking for an available event, so not known, none was asked for.
        if self.known_to_count(calendar) != Some(true) && items.iter().any(is_free) {
            items
                .iter_mut()
                .for_each(|item| forget(item, "transparency"));
        }
        items
            .iter()
            .find_map(|item| self.read(calendar, item))
            .ok_or_else(|| anyhow!("Zoho's answer was not readable"))
    }
}

impl Zoho {
    /// The guests of `draft`, just saved, without those Zoho left out: it says nothing of an
    /// address that is the user's own there too, and invites nobody. An answer that lacks
    /// someone can be one that does not say it all: the event is read `again`, and what cannot
    /// be read is not taken for a no.
    fn kept(
        &self,
        draft: &Draft,
        answer: &Value,
        again: impl FnOnce() -> Result<Value>,
    ) -> Vec<Guest> {
        let kept = |listed: Option<&[String]>| super::guests_kept(draft, &self.0.email, listed);
        let said = listed_in(answer);
        if said.is_some() && kept(said.as_deref()).len() == draft.guests.len() {
            return draft.guests.clone();
        }
        match again() {
            Ok(item) if item["uid"].is_string() && !is_deleted(&item) => {
                kept(Some(&listed_in(&item).or(said).unwrap_or_default()))
            }
            _ => draft.guests.clone(),
        }
    }

    /// The same for all of the series that was `item`: one still as it was then is not read
    /// as it is now.
    fn kept_in_series(&self, event: &Event, draft: &Draft, item: &Value) -> Vec<Guest> {
        self.kept(draft, &Value::Null, || {
            let now = self.series(event)?;
            match number(&now["etag"]) == number(&item["etag"]) {
                true => Err(Unsure.into()),
                false => Ok(now),
            }
        })
    }

    /// `made`, a new event as Zoho `answer`ed, with its guests.
    fn with_kept(&self, made: Event, draft: &Draft, answer: &Value) -> Event {
        if draft.guests.is_empty() {
            return made;
        }
        let guests = self.kept(draft, &answer["events"][0], || self.alone(&made, None));
        Event { guests, ..made }
    }
}

/// The address of everyone in `item`. `None` when it names nobody at all.
fn listed_in(item: &Value) -> Option<Vec<String>> {
    let invited = item["attendees"].as_array().into_iter().flatten();
    let listed = invited.chain(in_groups(item));
    let listed: Vec<String> = listed.map(|guest| text(&guest["email"])).collect();
    (!listed.is_empty()).then_some(listed)
}

/// The one of `whole`, events listed as wholes, that `item` is a time of.
fn whole_of<'a>(whole: &'a [Value], item: &Value) -> Option<&'a Value> {
    let is_alone = is_changed_alone(item);
    whole.iter().find(|one| {
        one["uid"] == item["uid"]
            && !is_deleted(one)
            && is_changed_alone(one) == is_alone
            && (!is_alone || one["recurrenceid"] == item["recurrenceid"])
    })
}

/// A time of a repeating event that was changed by itself.
fn is_changed_alone(item: &Value) -> bool {
    item["isbrk"] == true
}

fn is_deleted(item: &Value) -> bool {
    item["estatus"] == "deleted" || item["estatus"] == "CANCELLED"
}

/// Whether Zoho says that the event leaves the user available.
fn is_free(item: &Value) -> bool {
    item["transparency"] == 1 || item["transparency"] == "1"
}

fn forget(item: &mut Value, name: &str) {
    if let Some(item) = item.as_object_mut() {
        item.remove(name);
    }
}

/// Notes as Zoho takes them, which reads them as HTML.
fn escaped(notes: &str) -> String {
    notes
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Whether the notes of `item` are text as they are: Zoho says there is no formatted version
/// of them, or nothing in them is written like a tag (neither `a<b and c>d` nor an address is).
fn are_text(item: &Value) -> bool {
    let is_tag = |after: &str| {
        after.split_once('>').is_some_and(|(tag, _)| {
            let tag = tag.trim_matches('/').trim_end();
            let (name, more) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
            !name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric())
                && (more.is_empty() || more.contains('='))
        })
    };
    let has_no_other = item.get("richtext_description") == Some(&Value::Null);
    has_no_other || !text(&item["description"]).split('<').skip(1).any(is_tag)
}

fn notes_of(item: &Value) -> String {
    let notes = text(&item["description"]);
    match are_text(item) {
        true => notes,
        false => plain(&notes),
    }
}

/// Whether the notes of an event are no more than the text read of them.
fn has_plain_notes(item: &Value) -> bool {
    let notes = notes_of(item);
    let is_whole = match are_text(item) {
        true => notes.chars().count() < MOST_NOTES,
        false => is_plain(&text(&item["description"])),
    };
    is_whole
        && item["richtext_description"]
            .as_str()
            .is_none_or(|html| is_only_text(html, !notes.is_empty()))
}

/// Those of the groups invited, `{"<group>": [guests]}`.
fn in_groups(item: &Value) -> impl Iterator<Item = &Value> {
    item["group_attendees"]
        .as_object()
        .into_iter()
        .flat_map(|groups| groups.values())
        .filter_map(Value::as_array)
        .flatten()
}

/// Without the members of each group invited, nobody knows who would hear of a change.
fn names_groups(item: &Value) -> Result<()> {
    let groups = &item["group_attendees"];
    let is_named = |id: &str| groups[id].as_array().is_some_and(|all| !all.is_empty());
    let listed = item["group_list"].as_array().into_iter().flatten();
    let are_listed_named = listed
        .map(|group| match &group["id"] {
            Value::String(id) => id.clone(),
            id => id.to_string(),
        })
        .all(|id| is_named(&id));
    let are_named = match groups {
        Value::Null => true,
        Value::Object(groups) => groups.keys().all(|id| is_named(id)),
        Value::Array(groups) => groups.is_empty(),
        _ => false,
    };
    match are_listed_named && are_named {
        true => Ok(()),
        false => Err(anyhow!("Zoho did not say who is in a group invited")),
    }
}

/// Has Zoho write to the guests when the change `is_heard`. Named at all, even as `0`, it does.
fn tell(data: &mut Value, is_heard: bool) {
    if is_heard {
        data["notify_attendee"] = json!(1);
    }
}

/// Writes `changes` in `data`, for the event as it is `now`, and its reminders whatever
/// changes: Zoho takes away those that are not said again.
fn write(data: &mut Value, changes: &Changes, now: &Value, everyone: &[Value]) {
    if let Some(title) = changes.title {
        data["title"] = json!(title);
    }
    if let Some((start, end)) = changes.times {
        let zone = now["dateandtime"]["timezone"]
            .as_str()
            .map_or_else(zone, String::from);
        data["isallday"] = json!(start.is_day());
        data["dateandtime"] = times(start, end, &zone);
    }
    if let Some(place) = changes.place {
        data["location"] = json!(place);
    }
    if let Some(notes) = changes.notes {
        data["description"] = json!(escaped(notes));
    }
    if let Some(free) = changes.free {
        data["transparency"] = json!(i32::from(free));
    }
    if let Some(marked) = changes.marked_private {
        data["isprivate"] = json!(marked);
    }
    let mut reminders = match changes.reminder {
        Some(reminder) => REMINDERS.with(&now["reminders"], reminder),
        None => now["reminders"].as_array().cloned().unwrap_or_default(),
    };
    for reminder in &mut reminders {
        if let Some(minutes) = number(&reminder["minutes"]) {
            reminder["minutes"] = json!(minutes);
        }
    }
    if !reminders.is_empty() {
        data["reminders"] = json!(reminders);
    }
    if changes.change_guests() {
        let everyone = changes.invite(
            &json!(everyone),
            |known| text(&known["email"]),
            |known, optional| known["attendance"] = attendance(optional),
            new_guest,
        );
        if !everyone.is_empty() {
            data["attendees"] = json!(everyone);
        }
    }
}

/// Says in `data` when the event is, as `known` has it, if it does not say so yet. A time of a
/// repeating event always needs it: without it, Zoho puts that time on the day of the first.
/// With it, Zoho writes to the guests the first time that one is changed by itself, whatever
/// is asked (`series::is_heard`), and to nobody after that.
fn placed(data: &mut Value, known: &Event, now: &Value) {
    if data["dateandtime"].is_null() {
        let there = now["dateandtime"]["timezone"].as_str();
        let zone = there.map_or_else(zone, String::from);
        data["isallday"] = json!(known.start.is_day());
        data["dateandtime"] = times(known.start, known.end, &zone);
    }
}

/// How `data`, written for `changes`, is asked for. To take a guest out, the event is put
/// whole in place of what it is `now`: what `data` does not name is said as it is.
/// `NotAllowed` when Zoho does not say all there is in it.
fn asked_by(
    changes: &Changes,
    data: &mut Value,
    now: &Value,
    known: &Event,
    times: Times,
) -> Result<&'static str> {
    if changes.uninvited.is_empty() {
        return Ok("PATCH");
    }
    let rule = (times == Times::All).then_some("rrule");
    put_whole(data, now, known, times, rule)
}

/// Says in `data` all that the event is `now` and `data` does not say, `rule` with it when it
/// goes on repeating so: it takes the place of the event.
fn put_whole(
    data: &mut Value,
    now: &Value,
    known: &Event,
    times: Times,
    rule: Option<&str>,
) -> Result<&'static str> {
    let is_blank = super::moving::is_blank;
    let more = [
        "conference_data",
        "app_data",
        "conf_data",
        "attach",
        "group_attendees",
        "group_list",
    ];
    let has_more = more.iter().any(|name| !is_blank(&now[name])) || now["has_attachment"] == true;
    if times == Times::Following || has_more {
        return Err(NotAllowed.into());
    }
    if data["description"].is_null() {
        // The formatted version is HTML already, and the other is text.
        if !now["richtext_description"].is_null() {
            data["richtext_description"] = now["richtext_description"].clone();
        } else if !are_text(now) {
            // From a list, which may not say that they are formatted.
            return Err(NotAllowed.into());
        } else if let Some(notes) = now["description"].as_str() {
            data["description"] = json!(escaped(notes));
        }
    }
    let kept = ["title", "location", "color", "isprivate", "url"];
    for name in kept.into_iter().chain(rule) {
        if data[name].is_null() && !now[name].is_null() {
            data[name] = now[name].clone();
        }
    }
    if data["transparency"].is_null()
        && let Some(shown) = number(&now["transparency"])
    {
        data["transparency"] = json!(shown);
    }
    placed(data, known, now);
    data["etag"] = json!(number(&now["etag"]).ok_or(Changed)?);
    Ok("PUT")
}

impl Zoho {
    /// All of a repeating event, or this time and those after it, which Zoho parts by itself
    /// (`recurrence_edittype`): one request, that is done whole or not at all.
    fn update_series(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        let (known, now) = self.now(event, Some(draft.start))?;
        let changes = Changes::between(event, draft, &known)?;
        if changes.is_none() {
            return Ok(known);
        }
        if !series::choices(Service::Zoho, event, Some(draft)).contains(&times) {
            return Err(NotAllowed.into());
        }
        let item = self.series(event)?;
        if changes.notes.is_some() && !(has_plain_notes(&now) && has_plain_notes(&item)) {
            return Err(NotAllowed.into());
        }
        let unreadable = || anyhow!("Zoho's answer was not readable");
        let whole = self.read(&event.calendar, &item).ok_or_else(unreadable)?;
        series::same_guests(&known, &whole)?;
        let original = event.original.ok_or(Refused::Rule)?;
        let zone = match original.is_day() {
            true => chrono_tz::UTC,
            false => series::zone(&text(&item["dateandtime"]["timezone"]))?,
        };
        let shift = series::shift(event, draft, &known, zone)?;
        // Zoho does not say which times were changed by themselves, nor what it does to them.
        series::agrees(series::lost(None, event, draft, times), draft)?;
        let concerns = changes.concern_guests();
        let (everyone, others) = match concerns {
            true => self.everyone(event, &whole, draft, &changes, &item)?,
            false => Default::default(),
        };
        let mut wanted = series::for_whole(event, draft, &whole);
        let mut data = Self::named(event, times)?;
        let mut rule = None;
        if times == Times::All {
            // Named in no way, it is all of them: Zoho documents `all` for that, and refuses it.
            if let Some(shift) = &shift {
                (wanted.start, wanted.end) = shift.times(whole.start)?;
                let was = Rule::parse(&text(&item["rrule"]))?;
                let is = was.moved(whole.start, original, shift)?;
                rule = (is != was).then_some(is);
            }
            write(
                &mut data,
                &Changes::between(&whole, &wanted, &whole)?,
                &item,
                &everyone,
            );
            if let Some(rule) = &rule {
                data["rrule"] = json!(rule.to_string());
            }
        } else {
            // A day of its rule cannot be said for a part of it.
            if shift.is_some_and(|shift| shift.days != 0) {
                return Err(Refused::Rule.into());
            }
            write(&mut data, &changes, &now, &everyone);
            placed(&mut data, &known, &now);
            // Left alone, Zoho gives the part as many times as the whole series had.
            let was = Rule::parse(&text(&item["rrule"]))?;
            let part = was.from(whole.start, original, zone)?;
            if part != was {
                data["rrule"] = json!(part.to_string());
            }
        }
        let method = asked_by(&changes, &mut data, &item, &whole, times)?;
        let is_heard = !others.is_empty() || (concerns && !changes.invited.is_empty());
        tell(&mut data, is_heard);
        data["etag"] = json!(number(&item["etag"]).ok_or(Changed)?);
        let path = Self::path(&event.calendar, &event.uid);
        let ask = || self.change(method, &path, &data);
        if times == Times::Following {
            // Asked for twice, it could be parted twice.
            ask()?;
        } else {
            series::surely(
                &item,
                |item| json!(number(&item["etag"])),
                || self.series(event),
                |now| {
                    let read = self.read(&event.calendar, now);
                    read.is_some_and(|read| series::has_all(&whole, &wanted, &read))
                        && rule.as_ref().is_none_or(|rule| {
                            let now = Rule::parse(&text(&now["rrule"]));
                            now.is_ok_and(|now| now.is_like(rule))
                        })
                },
                ask,
            )?;
        }
        Ok(Event {
            title: draft.title.clone(),
            start: draft.start,
            end: draft.end,
            place: draft.place.clone(),
            notes: draft.notes.clone(),
            guests: match times == Times::All && !changes.invited.is_empty() {
                true => self.kept_in_series(event, draft, &item),
                false => draft.guests.clone(),
            },
            reminder: draft.reminder,
            free: draft.free,
            marked_private: draft.marked_private,
            // What it does to those changed alone is not said.
            changed_alone: false,
            ..known
        })
    }
}

/// How the series `item`, first at `first`, repeats.
fn repeats_of(item: &Value, first: When) -> Repeats {
    let written = text(&item["rrule"]);
    let read = || {
        let zone = zone_of(item, first).ok()?;
        let read = anew::read_rule(&Rule::parse(&written).ok()?, first, zone)?;
        // Said back, it would lose the day weeks start on where that counts.
        let said = Repeat {
            week_start: chrono::Weekday::Mon,
            ..read.clone()
        };
        read.is_like(&said).then_some(said)
    };
    Repeats::Series(anew::Series::new(read(), first, written, Service::Zoho))
}

/// The time zone a series stays at its hours in. Whole days have none to be in.
fn zone_of(item: &Value, first: When) -> Result<chrono_tz::Tz> {
    match first.is_day() {
        true => Ok(chrono_tz::UTC),
        false => series::zone(&text(&item["dateandtime"]["timezone"])),
    }
}

fn has_rule(item: &Value, rule: &Rule) -> bool {
    Rule::parse(&text(&item["rrule"])).is_ok_and(|now| now.is_like(rule))
}

impl Zoho {
    /// Changes how `event` repeats, with all else that `draft` changes.
    fn update_repeat(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        let (known, now) = self.now(event, Some(draft.start))?;
        if !series::choices(Service::Zoho, event, Some(draft)).contains(&times) {
            return Err(NotAllowed.into());
        }
        let item = self.series(event)?;
        let unreadable = || anyhow!("Zoho's answer was not readable");
        let whole = self.read(&event.calendar, &item).ok_or_else(unreadable)?;
        series::same_guests(&known, &whole)?;
        let plan = anew::plan(
            (event, draft, times),
            (&known, &whole),
            &repeats_of(&item, whole.start),
            zone_of(&item, whole.start)?,
            Service::Zoho,
        )?;
        if plan.anew == Anew::Done {
            return Ok(known);
        }
        let is_all = event.original == Some(whole.start);
        let meant = if is_all { Times::All } else { times };
        series::agrees(series::lost(None, event, draft, meant), draft)?;
        let was = Rule::parse(&text(&item["rrule"]))?;
        let changes = Changes::between(event, draft, &known)?;
        if changes.notes.is_some() && !(has_plain_notes(&now) && has_plain_notes(&item)) {
            return Err(NotAllowed.into());
        }
        let (everyone, others) = self.everyone(event, &whole, draft, &changes, &item)?;
        let is_heard = !others.is_empty() || !changes.invited.is_empty();
        let there = item["dateandtime"]["timezone"].as_str();
        let there = there.map_or_else(zone, String::from);
        let rule_of = |repeat: &Repeat, start| Rule::parse(&repeat.rule(start, Service::Zoho));
        let path = Self::path(&event.calendar, &event.uid);
        let etag = json!(number(&item["etag"]).ok_or(Changed)?);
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
            original: known.original.filter(|_| series.is_some()),
            changed_alone: false,
            series,
            ..known.clone()
        };
        // Changes all of it, and asks again only when that was surely not done.
        let change_whole = |method: &str, data: &Value, rule: Option<&Rule>, wanted: &Draft| {
            series::surely(
                &item,
                |item| json!(number(&item["etag"])),
                || match rule {
                    Some(_) => self.series(event),
                    None => self.alone(event, None),
                },
                |now| {
                    let read = self.read(&event.calendar, now);
                    let is_so = match rule {
                        Some(rule) => has_rule(now, rule),
                        None => read.as_ref().is_some_and(|read| read.series.is_none()),
                    };
                    is_so && read.is_some_and(|read| series::has_all(&whole, wanted, &read))
                },
                || self.change(method, &path, data),
            )
        };
        let mut wanted = series::for_whole(event, draft, &whole);
        match &plan.anew {
            Anew::Done => Ok(known),
            Anew::EndsBefore(cut) => {
                if was.is_over_before(*cut) {
                    return Ok(known);
                }
                let ended = was.ended_before(*cut);
                let mut data = Self::named(event, Times::All)?;
                let same = Draft::of(&whole);
                let nothing = Changes::between(&whole, &same, &whole)?;
                write(&mut data, &nothing, &item, &everyone);
                placed(&mut data, &whole, &item);
                data["rrule"] = json!(ended.to_string());
                tell(&mut data, is_heard);
                data["etag"] = etag;
                change_whole("PATCH", &data, Some(&ended), &same)?;
                Ok(known)
            }
            Anew::Whole(repeat) => {
                (wanted.start, wanted.end) = plan.times;
                let changes = Changes::between(&whole, &wanted, &whole)?;
                let mut data = Self::named(event, Times::All)?;
                write(&mut data, &changes, &item, &everyone);
                placed(&mut data, &whole, &item);
                let rule = repeat.as_ref().map(|one| rule_of(one, plan.times.0));
                let rule = rule.transpose()?;
                let method = match &rule {
                    Some(rule) => {
                        data["rrule"] = json!(rule.to_string());
                        asked_by(&changes, &mut data, &item, &whole, Times::All)?
                    }
                    // Put whole without its rule: that is how Zoho has it repeat no more.
                    None => {
                        if !changes.change_guests() && !everyone.is_empty() {
                            data["attendees"] = json!(everyone);
                        }
                        data["isrep"] = json!(false);
                        put_whole(&mut data, &item, &whole, Times::All, None)?
                    }
                };
                tell(&mut data, is_heard);
                data["etag"] = etag;
                change_whole(method, &data, rule.as_ref(), &wanted)?;
                let guests = match (changes.invited.is_empty(), &rule) {
                    (true, _) => draft.guests.clone(),
                    (_, Some(_)) => self.kept_in_series(event, draft, &item),
                    (_, None) => self.kept(draft, &Value::Null, || self.alone(event, None)),
                };
                if rule.is_none() {
                    return Ok(Event {
                        id: event.uid.clone(),
                        guests,
                        ..written(None, plan.times)
                    });
                }
                let shown = if is_all {
                    plan.times
                } else {
                    (draft.start, draft.end)
                };
                Ok(Event {
                    guests,
                    ..written(event.series.clone(), shown)
                })
            }
            Anew::New(repeat) => {
                let zone = zone_of(&item, whole.start)?;
                let day = |when| series::clock(when, zone).date();
                let original = event.original.ok_or(Refused::Rule)?;
                let mut data = Self::named(event, Times::Following)?;
                write(&mut data, &changes, &now, &everyone);
                data["isallday"] = json!(plan.times.0.is_day());
                data["dateandtime"] = self::times(plan.times.0, plan.times.1, &there);
                data["rrule"] = match repeat {
                    Some(repeat) => {
                        if day(plan.times.0) != day(original) {
                            return Err(Refused::Rule.into());
                        }
                        json!(rule_of(repeat, plan.times.0)?.to_string())
                    }
                    // A part of a series has a rule: this one is there once.
                    None => json!("FREQ=DAILY;INTERVAL=1;COUNT=1"),
                };
                asked_by(&changes, &mut data, &item, &whole, Times::Following)?;
                tell(&mut data, is_heard);
                data["etag"] = etag;
                // Asked for twice, it could be parted twice.
                self.change("PATCH", &path, &data)?;
                Ok(written(event.series.clone(), plan.times))
            }
        }
    }

    /// An event that is there once repeats from now on: the same one, for its guests too.
    fn repeat_from_now(&self, event: &Event, draft: &Draft) -> Result<Event> {
        let draft = &from_its_first(draft, Service::Zoho)?;
        let repeat = draft.repeat.as_ref().ok_or(NotAllowed)?;
        let rule = Rule::parse(&repeat.rule(draft.start, Service::Zoho))?;
        let alone = self.alone(event, None)?;
        let is_done = |now: &Value| {
            let read = self.read(&event.calendar, now);
            has_rule(now, &rule) && read.is_some_and(|read| series::has_all(event, draft, &read))
        };
        let mut guests = draft.guests.clone();
        if !is_done(&alone) {
            let (known, now) = self.now(event, None)?;
            let is_single = super::moving::is_blank(&alone["rrule"]) && known.series.is_none();
            if !is_single || draft.was != Some(Repeats::Once) {
                return Err(Changed.into());
            }
            let changes = Changes::between(event, draft, &known)?;
            if changes.notes.is_some() && !(has_plain_notes(&now) && has_plain_notes(&alone)) {
                return Err(NotAllowed.into());
            }
            let (everyone, others) = self.everyone(event, &known, draft, &changes, &alone)?;
            let mut data = Self::named(event, Times::All)?;
            write(&mut data, &changes, &now, &everyone);
            // Its days are chosen here: it stays at its hour here all year.
            data["isallday"] = json!(draft.start.is_day());
            data["dateandtime"] = times(draft.start, draft.end, &zone());
            data["rrule"] = json!(rule.to_string());
            let method = asked_by(&changes, &mut data, &alone, &known, Times::All)?;
            let is_heard = !others.is_empty() || !changes.invited.is_empty();
            tell(&mut data, is_heard);
            data["etag"] = json!(number(&alone["etag"]).ok_or(Changed)?);
            series::surely(
                &alone,
                |item| json!(number(&item["etag"])),
                || self.alone(event, None),
                is_done,
                || self.change(method, &Self::path(&event.calendar, &event.uid), &data),
            )?;
            if !changes.invited.is_empty() {
                guests = self.kept_in_series(event, draft, &alone);
            }
        }
        Ok(Event {
            id: format!("{}\n{}", event.uid, stamp(draft.start)),
            title: draft.title.clone(),
            start: draft.start,
            end: draft.end,
            place: draft.place.clone(),
            notes: draft.notes.clone(),
            guests,
            reminder: draft.reminder,
            free: draft.free,
            marked_private: draft.marked_private,
            series: Some(event.uid.clone()),
            original: Some(draft.start),
            ..event.clone()
        })
    }
}

/// `event` in a calendar that does not count in when the user is busy.
fn busy_there(event: &Event) -> Event {
    Event {
        free: false,
        can_set_free: false,
        ..event.clone()
    }
}

/// A new event, as Zoho takes it.
fn made(draft: &Draft) -> Value {
    let mut data = json!({
        "title": draft.title,
        "location": draft.place,
        "description": escaped(&draft.notes),
        "isallday": draft.start.is_day(),
        "dateandtime": times(draft.start, draft.end, &zone()),
    });
    // Zoho refuses the whole event for an empty list.
    if draft.reminder.is_some() {
        data["reminders"] = json!(REMINDERS.with(&Value::Null, draft.reminder));
    }
    if !draft.guests.is_empty() {
        data["attendees"] = draft.guests.iter().map(new_guest).collect();
    }
    tell(&mut data, !draft.guests.is_empty());
    if draft.free {
        data["transparency"] = json!(1);
    }
    if draft.marked_private {
        data["isprivate"] = json!(true);
    }
    if let Some(repeat) = &draft.repeat {
        data["rrule"] = json!(repeat.rule(draft.start, Service::Zoho));
    }
    data
}

fn times(start: When, end: When, zone: &str) -> Value {
    json!({
        "timezone": zone,
        "start": stamp(start),
        "end": stamp(end),
    })
}

/// Zoho counts them from the start: ten minutes before is `-10`, and `+5` is once it has
/// started.
const REMINDERS: Way = Way {
    kind: "action",
    before: |one| {
        let minutes = number(&one["minutes"]).filter(|minutes| *minutes <= 0)?;
        u32::try_from(minutes.unsigned_abs()).ok()
    },
    minutes: |minutes| json!(-i64::from(minutes)),
};

fn attendance(optional: bool) -> Value {
    json!(if optional { 2 } else { 1 })
}

fn new_guest(guest: &Guest) -> Value {
    json!({
        "email": guest.email,
        "permission": 1,
        "attendance": attendance(guest.optional),
        "status": status(guest.answer),
    })
}

/// A guest as they are, in the words Zoho takes them in: what it calls `privilege` when read
/// is `permission` when written.
fn kept_guest(known: &Value) -> Value {
    let mut guest = json!({"email": known["email"]});
    for (name, value) in [
        ("status", &known["status"]),
        ("attendance", &known["attendance"]),
        ("permission", &known["privilege"]),
        ("permission", &known["permission"]),
    ] {
        // The organizer's is one it gives and does not take.
        let is_taken = name != "permission" || number(value).is_some_and(|n| n <= 3);
        if !value.is_null() && is_taken {
            guest[name] = value.clone();
        }
    }
    guest
}

/// Zoho wants a colour for a new calendar: the first of these that no other has.
const COLORS: [&str; 6] = [
    "#8CBF40", "#2F8FD8", "#E0852B", "#A514D8", "#E0508C", "#1FA97A",
];

impl Provider for Zoho {
    /// One person at a time. Zoho does not say which zone it reads the times it is asked
    /// about in: a day more is asked for on each side.
    fn busy(&self, people: &[String], from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Seen>> {
        let day = Duration::days(1);
        let time = |at: DateTime<Utc>| at.format("%Y%m%dT%H%M%S").to_string();
        let (first, last) = (time(from - day), time(to + day));
        let mut seen = Vec::with_capacity(people.len());
        for email in people {
            let query = [
                ("uemail", email.as_str()),
                ("sdate", &first),
                ("edate", &last),
                ("ftype", "eventbased"),
            ];
            match self.0.get("/calendars/freebusy", &query) {
                Ok(answer) => seen.push(busy_in(&answer, (from, to))),
                Err(error) if is_no(&error) => seen.push(Seen::Hidden),
                // Those already read are not lost with it.
                Err(error) if is_passing(&error) && !seen.is_empty() => {
                    seen.resize(people.len(), Seen::Unread);
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(seen)
    }

    fn create_calendar(&self, name: &str) -> Result<Calendar> {
        let most = self.0.service.longest_calendar_name();
        if name.chars().count() > most {
            return Err(anyhow!("Zoho takes {most} characters at most in a name."));
        }
        let taken = self.calendars()?;
        let is_free = |hex: &&&str| !taken.iter().any(|c| c.color == color(hex));
        let color = COLORS.iter().find(is_free).unwrap_or(&COLORS[0]);
        // Without the last, whether an event leaves the user available cannot be said there.
        let data = json!({"name": name, "color": color, "timezone": zone(),
            "include_infreebusy": true})
        .to_string();
        let query = [("calendarData", data.as_str())];
        let ask = || self.0.ask("POST", "/calendars", &query, &[], None);
        manage::make(self, name, ask, |made| {
            made["calendars"][0]["uid"].as_str().map(String::from)
        })
    }

    fn delete_calendar(&self, calendar: &str) -> Result<()> {
        let path = format!("/calendars/{}", segment(calendar));
        manage::delete(self, calendar, || {
            self.0.ask("DELETE", &path, &[], &[], None)
        })
    }

    fn calendars(&self) -> Result<Vec<Calendar>> {
        let answer = self.0.get(
            "/calendars",
            &[("category", "all"), ("showhiddencal", "true")],
        )?;
        Ok(answer["calendars"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let privilege = text(&item["privilege"]).to_ascii_lowercase();
                let id = item["uid"].as_str()?.to_string();
                let counts = item["include_infreebusy"] != false;
                self.remember(&id, counts);
                Some(Calendar {
                    id,
                    account: self.0.account.clone(),
                    name: line(&item["name"]),
                    color: item["color"].as_str().and_then(color),
                    writable: matches!(
                        privilege.as_str(),
                        "owner" | "edit" | "delegate" | "moderate"
                    ),
                    // The others who may write there do not see what is private.
                    keeps_private: matches!(privilege.as_str(), "owner" | "delegate"),
                    keeps_free: counts,
                    primary: item["isdefault"] == true,
                    shown: item["visibility"] != false,
                    video: false,
                    own: matches!(privilege.as_str(), "" | "owner"),
                    answers: false,
                    invites: true,
                    // What Zoho lists there is not documented as given to new events, nor a
                    // guest's reminder as theirs alone.
                    reminds: Reminds::Unsaid,
                    own_reminders: false,
                    deletable: item["isdefault"] != true
                        && privilege == "owner"
                        && item["category"] == "own",
                })
            })
            .collect())
    }

    fn events(&self, calendar: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Event>> {
        let mut events: Vec<Event> = Vec::new();
        let mut start = from;
        while start < to {
            let end = (start + RANGE).min(to);
            for item in self.between(calendar, start, end)? {
                if let Some(event) = self.read(calendar, &item)
                    && !events.iter().any(|known| known.id == event.id)
                {
                    events.push(event);
                }
            }
            start = end;
        }
        Ok(events)
    }

    fn search(&self, calendar: &str, asked: &Asked) -> Result<Found> {
        match self.look_around(&[calendar.to_string()], asked) {
            (_, Some(error)) => Err(error),
            (found, None) => Ok(found),
        }
    }

    fn search_together(
        &self,
        calendars: &[String],
        asked: &Asked,
    ) -> Option<(Found, Option<anyhow::Error>)> {
        Some(self.look_around(calendars, asked))
    }

    fn create(&self, calendar: &str, draft: &Draft) -> Result<Event> {
        if draft.color.is_some() {
            return colors::made(draft, |draft| self.create(calendar, draft));
        }
        let draft = &from_its_first(&self.fitting(calendar, draft)?, Service::Zoho)?;
        let path = format!("/calendars/{}/events", segment(calendar));
        match self.change("POST", &path, &made(draft)) {
            // Zoho has no name of ours for it: whether it was made is looked at, and it is
            // not asked for twice.
            Err(error) if error.is::<Unsure>() => {
                let start = draft.start.moment().to_utc();
                self.between(
                    calendar,
                    start - Duration::days(1),
                    start + Duration::days(1),
                )
                .unwrap_or_default()
                .iter()
                .filter_map(|item| self.read(calendar, item))
                .find(|event| {
                    event.mine
                        && event.title == one_line(&draft.title)
                        && (event.start, event.end) == (draft.start, draft.end)
                })
                .map(|made| Event {
                    guests: draft.guests.clone(),
                    ..made
                })
                .ok_or(error)
            }
            answer => {
                let answer = answer?;
                let made = self.changed(calendar, &answer)?;
                Ok(self.with_kept(made, draft, &answer))
            }
        }
    }

    fn repeats(&self, event: &Event) -> Result<Repeats> {
        if event.series.is_none() {
            return Ok(Repeats::Once);
        }
        let item = self.series(event)?;
        let whole = self.read(&event.calendar, &item);
        let whole = whole.ok_or_else(|| anyhow!("Zoho's answer was not readable"))?;
        Ok(repeats_of(&item, whole.start))
    }

    fn update(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        if event.color.is_some() || draft.color.is_some() {
            return colors::updated(event, draft, |event, draft| {
                self.update(event, draft, times)
            });
        }
        if (event.free || draft.free) && !self.counts(&event.calendar)? {
            let event = busy_there(event);
            let draft = Draft {
                free: false,
                ..draft.clone()
            };
            return self.update(&event, &draft, times);
        }
        if draft.was.is_some() {
            return match event.series {
                Some(_) => self.update_repeat(event, draft, times),
                None => self.repeat_from_now(event, draft),
            };
        }
        if times != Times::This && event.series.is_some() {
            return self.update_series(event, draft, times);
        }
        twice(|| {
            let (mut known, now) = self.now(event, Some(draft.start))?;
            if REMINDERS.is_made(&now["reminders"], event.reminder, draft.reminder) {
                known.reminder = draft.reminder;
            }
            let changes = Changes::between(event, draft, &known)?;
            if changes.is_none() {
                return Ok(known);
            }
            let alone = match changes.concern_guests() {
                true => self.alone(event, event.original)?,
                false => Value::Null,
            };
            if changes.notes.is_some() && !(has_plain_notes(&now) && has_plain_notes(&alone)) {
                return Err(NotAllowed.into());
            }
            let (everyone, others) = match changes.concern_guests() {
                true => self.everyone(event, &known, draft, &changes, &alone)?,
                false => Default::default(),
            };
            let mut data = Self::named(event, Times::This)?;
            write(&mut data, &changes, &now, &everyone);
            if event.series.is_some() {
                placed(&mut data, &known, &now);
            }
            let method = asked_by(&changes, &mut data, &alone, &known, Times::This)?;
            let is_heard = !others.is_empty() || !changes.invited.is_empty();
            tell(&mut data, is_heard);
            let answer = self.change(method, &Self::path(&event.calendar, &event.uid), &data)?;
            let made = self.changed(&event.calendar, &answer)?;
            Ok(Event {
                // What the answer does not say is as it was asked for.
                free: match made.can_set_free {
                    true => made.free,
                    false => changes.free.unwrap_or(known.free),
                },
                marked_private: match made.can_set_private {
                    true => made.marked_private,
                    false => changes.marked_private.unwrap_or(known.marked_private),
                },
                can_set_free: known.can_set_free,
                can_set_private: known.can_set_private,
                guests: match changes.change_guests() {
                    true if changes.invited.is_empty() => draft.guests.clone(),
                    true => self.kept(draft, &answer["events"][0], || {
                        self.alone(event, event.original)
                    }),
                    false => known.guests,
                },
                reminder: changes.reminder.unwrap_or(known.reminder),
                changed_alone: event.series.is_some(),
                ..made
            })
        })
    }

    fn delete(&self, event: &Event, times: Times) -> Result<()> {
        let asked = std::cell::Cell::new(false);
        deleted(twice(|| {
            let mut data = Self::named(event, times)?;
            let (known, now) = match self.now(event, None) {
                // It was there a moment ago: the answer that it is deleted got lost.
                Err(error) if asked.get() && error.is::<Changed>() => return Ok(Value::Null),
                now => now?,
            };
            let is_series = times != Times::This && event.series.is_some();
            let series = is_series.then(|| self.series(event)).transpose()?;
            let version = series.as_ref().unwrap_or(&now)["etag"].clone();
            if event.mine {
                knows_who_loses(event, &known.guests, times)?;
                // Those only the event alone names would hear of it as well.
                let alone = match series {
                    Some(series) => series,
                    None => self.alone(event, event.original)?,
                };
                names_groups(&alone)?;
                let invited = alone["attendees"].as_array().into_iter().flatten();
                let invited = invited.chain(in_groups(&alone));
                knows_who_loses(event, &self.others(invited), times)?;
            }
            data["etag"] = json!(number(&version).ok_or(Changed)?);
            tell(&mut data, event.mine && !event.guests.is_empty());
            asked.set(true);
            self.change("DELETE", &Self::path(&event.calendar, &event.uid), &data)
        }))
    }

    fn answer(&self, _: &Event, _: Answer, _: Times) -> Result<()> {
        Err(NotAllowed.into())
    }

    fn notes_are_text(&self, event: &Event) -> Result<bool> {
        let (known, now) = self.now(event, None)?;
        let alone = self.alone(event, event.original)?;
        Ok(known.notes.trim() == event.notes.trim()
            && has_plain_notes(&now)
            && has_plain_notes(&alone))
    }

    fn ways(&self, event: &Event) -> Result<super::moving::Ways> {
        self.ways_of(event)
    }

    fn move_to(&self, event: &Event, calendar: &str) -> Result<Event> {
        if event.free && !self.counts(calendar)? {
            return self.moved(&busy_there(event), calendar);
        }
        self.moved(event, calendar)
    }

    fn copy(&self, _: &Event, calendar: &str, draft: &Draft) -> Result<Event> {
        colors::made(draft, |draft| {
            self.copied(calendar, &self.fitting(calendar, draft)?)
        })
    }
}

/// `20170718T205000+0530`, `20170718T152000Z`, or `20170718` for a whole day, `20170718Z` in
/// the times people are busy. The same with its dashes and colons is read too.
fn when(value: &Value, day: bool) -> Option<When> {
    let text = value.as_str()?;
    if let Ok(at) = DateTime::parse_from_rfc3339(text) {
        return Some(match day {
            true => When::Day(at.date_naive()),
            false => When::At(at.with_timezone(&Utc)),
        });
    }
    if day || text.trim_end_matches('Z').len() == 8 {
        return NaiveDate::parse_from_str(text.get(..8)?, "%Y%m%d")
            .ok()
            .map(When::Day);
    }
    if let Some(utc) = text.strip_suffix('Z') {
        return NaiveDateTime::parse_from_str(utc, "%Y%m%dT%H%M%S")
            .ok()
            .map(|at| When::At(at.and_utc()));
    }
    DateTime::parse_from_str(text, "%Y%m%dT%H%M%S%z")
        .ok()
        .map(|at| When::At(at.with_timezone(&Utc)))
}

/// What Zoho says of one person. Anything it does not call free is busy. It answers with
/// nothing at all for someone who has nothing then, and says when it knows no calendar of
/// theirs.
fn busy_in(answer: &Value, asked: Span) -> Seen {
    if answer.as_object().is_some_and(|said| said.is_empty()) {
        return Seen::Busy(Vec::new());
    }
    if answer["NODATA"] == "nocal" {
        return Seen::Hidden;
    }
    let Some(times) = answer["freebusy"].as_array() else {
        return Seen::Unread;
    };
    let time = |time: &Value| {
        let from = when(&time["startTime"], false)?;
        let to = match when(&time["endTime"], false)? {
            // One whole day, should it be said by that day alone.
            When::Day(last) if from == When::Day(last) => When::Day(last.succ_opt()?),
            to => to,
        };
        Some((from.moment().to_utc(), to.moment().to_utc()))
    };
    let is_free = |time: &&Value| text(&time["fbtype"]).eq_ignore_ascii_case("free");
    Seen::of(times.iter().filter(|t| !is_free(t)).map(time), asked)
}

fn is_passing(error: &anyhow::Error) -> bool {
    error.is::<crate::mail::Offline>() || error.is::<crate::mail::RateLimited>()
}

fn stamp(when: When) -> String {
    match when {
        When::Day(day) => day.format("%Y%m%d").to_string(),
        When::At(at) => at.format("%Y%m%dT%H%M%SZ").to_string(),
    }
}

/// A number, as a number or as text (`"-10"`).
fn number(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

fn answer(status: &Value) -> Answer {
    match status.as_str() {
        Some("ACCEPTED") => Answer::Yes,
        Some("TENTATIVE") => Answer::Maybe,
        Some("DECLINED") => Answer::No,
        _ => Answer::Waiting,
    }
}

fn status(answer: Answer) -> &'static str {
    match answer {
        Answer::Waiting => "NEEDS-ACTION",
        Answer::Yes => "ACCEPTED",
        Answer::Maybe => "TENTATIVE",
        Answer::No => "DECLINED",
    }
}

fn person(value: &Value) -> Guest {
    Guest {
        unreached: false,
        email: line(&value["email"]),
        name: line(&value["dName"]),
        answer: answer(&value["status"]),
        optional: number(&value["attendance"]) == Some(2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::api::for_tests;
    use crate::calendar::busy::tests::{asked as asked_span, at};
    use crate::calendar::repeat::{On, Repeat};
    use crate::calendar::search::Words;
    use crate::fetching::serve::{Asked, Reply, Server};

    fn zoho() -> Zoho {
        Zoho(for_tests(Service::Zoho), Scanned::default())
    }

    fn repeating() -> Value {
        json!({
            "uid": "05bc@zoho.com",
            "title": "Stand-up",
            "role": "participant",
            "organizer": "leo@example.com",
            "attendees": [
                {"email": "ana@example.com", "status": "NEEDS-ACTION"},
                {"email": "zoe@example.com", "status": "DECLINED", "attendance": 2},
            ],
            "isallday": false,
            "rrule": "FREQ=WEEKLY;INTERVAL=1;BYDAY=TU",
            "recurrenceid": "20261222T090000Z",
            "reminders": [{"minutes": "-10", "action": "popup"}],
            "etag": 1500358633876_i64,
            "dateandtime": {
                "timezone": "Europe/Paris",
                "start": "20261222T100000+0100",
                "end": "20261222T101500+0100",
            },
        })
    }

    fn eventdata(asked: &Asked) -> Value {
        let url = url::Url::parse(&format!("https://x{}", asked.path)).unwrap();
        let (_, data) = url
            .query_pairs()
            .find(|(key, _)| key == "eventdata")
            .unwrap();
        serde_json::from_str(&data).unwrap()
    }

    #[test]
    fn each_time_of_a_repeating_event_is_an_event_of_its_own() {
        let event = zoho().read("c", &repeating()).unwrap();
        assert_eq!(event.id, "05bc@zoho.com\n20261222T090000Z");
        assert_eq!(event.series.as_deref(), Some("05bc@zoho.com"));
        assert_eq!(event.original, Some(event.start));
        assert_eq!(
            event.start,
            When::At("2026-12-22T09:00:00Z".parse().unwrap())
        );
        assert_eq!(event.answer, Some(Answer::Waiting));
        assert_eq!(event.reminder, Some(10));
        assert_eq!(event.guests.len(), 1);
        assert!(event.guests[0].optional);
    }

    #[test]
    fn a_whole_day_ends_the_day_after_its_last() {
        let mut item = repeating();
        item["isallday"] = json!(true);
        item["multiday"] = json!(false);
        item["dateandtime"] = json!({"start": "20261224", "end": "20261224"});
        let one = zoho().read("c", &item).unwrap();
        assert_eq!(one.start, When::Day("2026-12-24".parse().unwrap()));
        assert_eq!(one.end, When::Day("2026-12-25".parse().unwrap()));
        item["multiday"] = json!(true);
        item["dateandtime"]["end"] = json!("20261226");
        let three = zoho().read("c", &item).unwrap();
        assert_eq!(three.end, When::Day("2026-12-26".parse().unwrap()));
    }

    /// What Zoho gives of a weekly meeting of the user's with one guest, one time of which was
    /// put in another place: its times without their guests, and that time for the series.
    fn with_one_changed(server: &Server) {
        let base = |start: &str| {
            json!({
                "uid": "s1@zoho.com", "title": "Roadmap", "role": "organizer",
                "organizer": "ana@example.com", "isallday": false, "etag": "8",
                "dateandtime": {"timezone": "Europe/Paris", "start": format!("{start}T100000+0100"),
                    "end": format!("{start}T110000+0100")},
                "attendees": [{"email": "ana@example.com", "status": "ACCEPTED", "privilege": 4}],
            })
        };
        let time = move |day: &str| {
            let mut one = base(day);
            one["recurrenceid"] = json!(format!("{day}T090000Z"));
            one
        };
        let with_guests = |mut one: Value| {
            let zoe = json!({"email": "zoe@example.com", "status": "DECLINED", "privilege": 1});
            one["attendees"].as_array_mut().unwrap().push(zoe);
            one["reminders"] = json!([{"minutes": "-10", "action": "popup"}]);
            one["location"] = json!("Room 2");
            one
        };
        let mut whole = with_guests(base("20261201"));
        whole["rrule"] = json!("FREQ=WEEKLY;INTERVAL=1;BYDAY=TU;COUNT=6");
        let mut alone = time("20261215");
        (alone["isbrk"], alone["etag"]) = (json!(true), json!("7"));
        let times = json!([time("20261208"), alone, time("20261222")]);
        server.handle(move |asked| {
            let path = &asked.path;
            let events = if path.contains("byinstance=true") {
                times.clone()
            } else if path.contains("byinstance=false") {
                json!([alone, whole])
            } else if path.contains("recurrenceid=20261222") {
                json!([with_guests(time("20261222"))])
            } else {
                json!([alone])
            };
            Some(Reply::json(200, &json!({"events": events})))
        });
    }

    fn december(zoho: &Zoho) -> Vec<Event> {
        let (from, to) = ("2026-12-05T00:00:00Z", "2026-12-28T00:00:00Z");
        let [from, to] = [from, to].map(|at| at.parse().unwrap());
        zoho.events("c", from, to).unwrap()
    }

    #[test]
    fn each_time_has_the_guests_and_the_reminder_of_its_series() {
        let server = Server::start(&["calendar.zoho.com"]);
        with_one_changed(&server);
        let events = december(&zoho());
        let shown: Vec<_> = events
            .iter()
            .map(|e| (e.guests.len(), e.reminder))
            .collect();
        assert_eq!(shown, [(1, Some(10)), (0, None), (1, Some(10))]);
    }

    #[test]
    fn a_series_with_a_time_changed_alone_is_still_changed_and_deleted_whole() {
        let server = Server::start(&["calendar.zoho.com"]);
        with_one_changed(&server);
        let event = december(&zoho()).pop().unwrap();
        let mut draft = Draft::of(&event);
        draft.title = "Plans".into();
        draft.agreed = usize::MAX;
        // The mock says nothing of it changing: only what was asked counts.
        let _ = zoho().update(&event, &draft, Times::All);
        let _ = zoho().update(&event, &draft, Times::Following);
        zoho().delete(&event, Times::All).unwrap();
        let sent = sent(&server);
        assert!(sent.iter().all(|(_, data)| data["etag"] == 8), "{sent:?}");
        // The fourth of six: three are left for the part.
        assert_eq!(
            sent[1].1["rrule"],
            "FREQ=WEEKLY;INTERVAL=1;BYDAY=TU;COUNT=3"
        );
    }

    #[test]
    fn a_series_with_a_time_deleted_alone_is_still_deleted_whole() {
        let server = Server::start(&["calendar.zoho.com"]);
        let mut whole = repeating();
        whole["recurrenceid"] = Value::Null;
        server.handle(move |asked| {
            let path = &asked.path;
            let event = if path.contains("byinstance=true") {
                repeating()
            } else if path.contains("byinstance=false") {
                whole.clone()
            } else {
                // What Zoho gives of the series asked for by itself.
                json!({"uid": "05bc@zoho.com", "estatus": "deleted", "recurrenceid": "20261229T090000Z"})
            };
            Some(Reply::json(200, &json!({"events": [event]})))
        });
        let event = zoho().read("c", &repeating()).unwrap();
        zoho().delete(&event, Times::All).unwrap();
        assert_eq!(sent(&server)[0].1["etag"], 1500358633876_i64);
    }

    #[test]
    fn a_guest_is_taken_out_by_putting_all_the_rest_again() {
        let server = Server::start(&["calendar.zoho.com"]);
        with_one_changed(&server);
        let event = december(&zoho()).pop().unwrap();
        let mut draft = Draft::of(&event);
        draft.guests.clear();
        let made = zoho().update(&event, &draft, Times::This).unwrap();
        assert!(made.guests.is_empty());
        let (method, data) = sent(&server).remove(0);
        assert_eq!(method, "PUT");
        assert_eq!(
            (&data["title"], &data["location"]),
            (&json!("Roadmap"), &json!("Room 2"))
        );
        assert_eq!(data["dateandtime"]["start"], "20261222T090000Z");
        assert_eq!(
            data["reminders"],
            json!([{"minutes": -10, "action": "popup"}])
        );
        assert_eq!(data["recurrence_edittype"], "only");
        assert_eq!((&data["etag"], &data["rrule"]), (&json!(8), &Value::Null));
        // The user is there still, without the rights Zoho gives them and refuses to be told.
        assert_eq!(
            data["attendees"],
            json!([{"email": "ana@example.com", "status": "ACCEPTED"}])
        );
    }

    #[test]
    fn a_long_stretch_is_asked_for_in_months_and_an_event_in_two_is_one() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|_| Some(Reply::json(200, &json!({"events": [repeating()]}))));
        let (from, to) = (
            "2026-12-01T00:00:00Z".parse().unwrap(),
            "2027-01-15T00:00:00Z".parse().unwrap(),
        );
        assert_eq!(zoho().events("c", from, to).unwrap().len(), 1);
        // Each month for its times, then for the events they are of.
        assert_eq!(server.requests(), 4);
        assert_eq!(
            server.signed_in()[0].as_deref(),
            Some("Zoho-oauthtoken t0k")
        );
    }

    fn sent(server: &Server) -> Vec<(String, Value)> {
        let log = server.log();
        let changes = log.iter().filter(|asked| asked.method != "GET");
        changes
            .map(|asked| (asked.method.clone(), eventdata(asked)))
            .collect()
    }

    #[test]
    fn a_change_names_what_changes_in_that_time_and_nothing_else() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|_| Some(Reply::json(200, &json!({"events": [repeating()]}))));
        let event = zoho().read("c", &repeating()).unwrap();
        let mut draft = Draft::of(&event);
        zoho().update(&event, &draft, Times::This).unwrap();
        assert!(sent(&server).is_empty());
        draft.title = "Later".into();
        zoho().update(&event, &draft, Times::This).unwrap();
        assert_eq!(
            sent(&server),
            [(
                "PATCH".into(),
                json!({
                    "uid": "05bc@zoho.com",
                    "title": "Later",
                    // Not said, Zoho would put it on the day of the first one.
                    "isallday": false,
                    "dateandtime": {"timezone": "Europe/Paris", "start": "20261222T090000Z",
                        "end": "20261222T091500Z"},
                    // Not said again, they would be taken away.
                    "reminders": [{"minutes": -10, "action": "popup"}],
                    "recurrenceid": "20261222T090000Z",
                    "recurrence_edittype": "only",
                    "notify_attendee": 1,
                })
            )]
        );
    }

    #[test]
    fn inviting_someone_keeps_what_each_guest_may_do() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|_| {
            let mut whole = repeating();
            whole["attendees"][1]["privilege"] = json!(3);
            Some(Reply::json(200, &json!({"events": [whole]})))
        });
        let event = zoho().read("c", &repeating()).unwrap();
        let mut draft = Draft::of(&event);
        draft.guests.push(Guest {
            email: "leo@example.com".into(),
            ..Guest::default()
        });
        zoho().update(&event, &draft, Times::This).unwrap();
        assert_eq!(
            sent(&server)[0].1["attendees"],
            json!([
                {"email": "ana@example.com", "status": "NEEDS-ACTION"},
                {"email": "zoe@example.com", "status": "DECLINED", "attendance": 2, "permission": 3},
                {"email": "leo@example.com", "status": "NEEDS-ACTION", "attendance": 1, "permission": 1},
            ])
        );
    }

    #[test]
    fn one_time_or_the_whole_series_is_deleted_in_its_newest_version() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|_| Some(Reply::json(200, &json!({"events": [repeating()]}))));
        let event = zoho().read("c", &repeating()).unwrap();
        zoho().delete(&event, Times::This).unwrap();
        zoho().delete(&event, Times::All).unwrap();
        let sent = sent(&server);
        assert_eq!(sent[0].1["recurrenceid"], "20261222T090000Z");
        assert_eq!(sent[0].1["recurrence_edittype"], "only");
        assert_eq!(
            sent[1],
            (
                "DELETE".into(),
                json!({"uid": "05bc@zoho.com", "etag": 1500358633876_i64})
            )
        );
    }

    #[test]
    fn a_time_that_cannot_be_told_apart_is_never_taken_for_the_series() {
        let server = Server::start(&["calendar.zoho.com"]);
        let mut item = repeating();
        item["role"] = json!("organizer");
        item["recurrenceid"] = json!("2026-12-22T09:00:00Z");
        let named = zoho().read("c", &item).unwrap();
        assert!(named.can_change);
        assert_eq!(named.original, Some(named.start));
        // Said as a number, and without the rule it repeats by, it is still one of several.
        item["rrule"] = json!(null);
        for id in [json!(1_766_394_000_000_i64), json!(20_261_222)] {
            item["recurrenceid"] = id;
            let one = zoho().read("c", &item).unwrap();
            assert!(!one.can_change && one.series.is_some());
        }
        item["recurrenceid"] = json!("the third one");
        let event = zoho().read("c", &item).unwrap();
        assert!(!event.can_change);
        let mut draft = Draft::of(&event);
        draft.title = "Later".into();
        let there = item.clone();
        server.handle(move |_| Some(Reply::json(200, &json!({"events": [there]}))));
        assert!(zoho().update(&event, &draft, Times::This).is_err());
        assert!(zoho().delete(&event, Times::This).is_err());
        assert!(sent(&server).is_empty());
    }

    #[test]
    fn guests_missing_from_an_answer_are_not_left_out() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|asked| {
            let listed = asked.path.contains("range=");
            let events = if listed {
                json!([repeating()])
            } else {
                json!([{}])
            };
            Some(Reply::json(200, &json!({"events": events})))
        });
        let event = zoho().read("c", &repeating()).unwrap();
        let mut draft = Draft::of(&event);
        draft.guests.push(Guest {
            email: "leo@example.com".into(),
            ..Guest::default()
        });
        assert!(zoho().update(&event, &draft, Times::This).is_err());
        assert!(sent(&server).is_empty());
    }

    #[test]
    fn a_guest_only_the_event_alone_names_hears_of_nothing() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|asked| {
            let mut item = repeating();
            if !asked.path.contains("range=") {
                let eve = json!({"email": "eve@example.com", "status": "NEEDS-ACTION"});
                item["attendees"].as_array_mut().unwrap().push(eve);
            }
            Some(Reply::json(200, &json!({"events": [item]})))
        });
        let event = zoho().read("c", &repeating()).unwrap();
        let mut draft = Draft::of(&event);
        draft.title = "Raises".into();
        let renamed = zoho().update(&event, &draft, Times::This).unwrap_err();
        draft.guests.push(Guest {
            email: "pat@example.com".into(),
            ..Guest::default()
        });
        let invited = zoho().update(&event, &draft, Times::This).unwrap_err();
        for refused in [renamed, invited] {
            assert!(refused.is::<Changed>());
        }
        assert!(sent(&server).is_empty());
    }

    /// The user's own meeting with one group, as Zoho's documentation shows it.
    fn with_group() -> Value {
        let mut item = repeating();
        item["role"] = json!("organizer");
        item["organizer"] = json!("ana@example.com");
        item["attendees"] = json!([{"email": "ana@example.com", "status": "ACCEPTED"}]);
        item["group_list"] = json!([{"name": "Studio", "id": 11_523_030}]);
        item["group_attendees"] = json!({"11523030": [
            {"email": "kim@example.com", "status": "TENTATIVE"},
            {"email": "Ana@example.com", "status": "ACCEPTED"},
        ]});
        item
    }

    #[test]
    fn those_of_a_group_are_guests_and_hear_of_a_change() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|_| Some(Reply::json(200, &json!({"events": [with_group()]}))));
        let event = zoho().read("c", &with_group()).unwrap();
        assert_eq!(event.guests.len(), 1);
        assert_eq!(event.guests[0].email, "kim@example.com");
        assert_eq!(event.guests[0].answer, Answer::Maybe);
        let mut draft = Draft::of(&event);
        draft.title = "Later".into();
        zoho().update(&event, &draft, Times::This).unwrap();
        zoho().delete(&event, Times::This).unwrap();
        for (_, data) in sent(&server) {
            assert_eq!(data["notify_attendee"], 1);
            assert!(data["attendees"].is_null());
        }
        // Invited too, someone else is; the group's stay the group's.
        draft.guests.push(Guest {
            email: "pat@example.com".into(),
            ..Guest::default()
        });
        zoho().update(&event, &draft, Times::This).unwrap();
        let invited = sent(&server).pop().unwrap().1["attendees"].clone();
        let emails: Vec<&Value> = invited
            .as_array()
            .unwrap()
            .iter()
            .map(|guest| &guest["email"])
            .collect();
        assert_eq!(emails, ["ana@example.com", "pat@example.com"]);
    }

    #[test]
    fn nobody_is_taken_out_of_a_group() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|_| Some(Reply::json(200, &json!({"events": [with_group()]}))));
        let event = zoho().read("c", &with_group()).unwrap();
        let mut draft = Draft::of(&event);
        draft.guests.clear();
        let refused = zoho().update(&event, &draft, Times::This).unwrap_err();
        assert!(refused.is::<NotAllowed>());
        assert!(sent(&server).is_empty());
    }

    #[test]
    fn a_group_whose_members_are_not_named_hears_of_nothing() {
        let server = Server::start(&["calendar.zoho.com"]);
        for members in [
            json!(null),
            json!({"11523030": []}),
            json!([{"zid": "11523030"}]),
        ] {
            let mut item = with_group();
            item["group_attendees"] = members;
            let there = item.clone();
            server.handle(move |_| Some(Reply::json(200, &json!({"events": [there]}))));
            let event = zoho().read("c", &item).unwrap();
            let mut draft = Draft::of(&event);
            draft.title = "Later".into();
            assert!(zoho().update(&event, &draft, Times::This).is_err());
            assert!(zoho().delete(&event, Times::This).is_err());
        }
        assert!(sent(&server).is_empty());
    }

    #[test]
    fn a_guest_only_the_event_alone_names_does_not_hear_it_is_deleted() {
        let server = Server::start(&["calendar.zoho.com"]);
        let mut mine = repeating();
        mine["role"] = json!("organizer");
        let there = mine.clone();
        server.handle(move |asked| {
            let mut item = there.clone();
            if !asked.path.contains("range=") {
                let eve = json!({"email": "eve@example.com", "status": "NEEDS-ACTION"});
                item["attendees"].as_array_mut().unwrap().push(eve);
            }
            Some(Reply::json(200, &json!({"events": [item]})))
        });
        let event = zoho().read("c", &mine).unwrap();
        assert!(event.mine);
        let refused = zoho().delete(&event, Times::This).unwrap_err();
        assert!(refused.is::<Changed>());
        // A series that seemed to have nobody.
        let mut nobody = event.clone();
        nobody.guests.clear();
        assert!(zoho().delete(&nobody, Times::All).is_err());
        assert!(sent(&server).is_empty());
        // Seen, everyone is told.
        let mut seen = event.clone();
        seen.guests.push(Guest {
            email: "eve@example.com".into(),
            ..Guest::default()
        });
        zoho().delete(&seen, Times::This).unwrap();
        assert_eq!(sent(&server)[0].1["notify_attendee"], 1);
    }

    #[test]
    fn a_time_already_deleted_is_deleted() {
        let event = zoho().read("c", &repeating()).unwrap();
        // By this, its answer lost, then by someone else before, then moved by them.
        for (lost, status, is_done) in [
            (true, "", true),
            (false, "deleted", true),
            (false, "", false),
        ] {
            let server = Server::start(&["calendar.zoho.com"]);
            let there = std::sync::atomic::AtomicBool::new(lost);
            server.handle(move |asked| {
                let is_there = there.load(std::sync::atomic::Ordering::SeqCst);
                if asked.method == "DELETE" {
                    there.store(false, std::sync::atomic::Ordering::SeqCst);
                    return Some(Reply::status(504));
                }
                let mut item = repeating();
                item["estatus"] = json!(status);
                let listed = asked.path.contains("range=");
                Some(Reply::json(
                    200,
                    &match listed && !is_there {
                        true => json!({"events": []}),
                        false => json!({"events": [item]}),
                    },
                ))
            });
            assert_eq!(zoho().delete(&event, Times::This).is_ok(), is_done);
            assert_eq!(sent(&server).len(), usize::from(lost));
        }
    }

    #[test]
    fn a_change_whose_reply_got_lost_is_not_made_twice() {
        let server = Server::start(&["calendar.zoho.com"]);
        let event = zoho().read("c", &repeating()).unwrap();
        let mut draft = Draft::of(&event);
        draft.start = When::At("2026-12-30T09:00:00Z".parse().unwrap());
        draft.end = When::At("2026-12-30T09:15:00Z".parse().unwrap());
        draft.guests.push(Guest {
            email: "pat@example.com".into(),
            ..Guest::default()
        });
        let now = std::sync::Mutex::new(repeating());
        server.handle(move |asked| {
            let mut now = now.lock().unwrap();
            if asked.method == "PATCH" {
                let data = eventdata(asked);
                now["dateandtime"] = data["dateandtime"].clone();
                now["attendees"] = data["attendees"].clone();
                return Some(Reply::status(504));
            }
            // Only a stretch it is in has it.
            let day = now["dateandtime"]["start"].as_str().unwrap()[..8].to_string();
            let other = if day == "20261222" {
                "20261229"
            } else {
                "20261221"
            };
            Some(Reply::json(
                200,
                &match asked.path.contains(other) {
                    true => json!({"events": []}),
                    false => json!({"events": [*now]}),
                },
            ))
        });
        let changed = zoho().update(&event, &draft, Times::This).unwrap();
        assert_eq!(changed.start, draft.start);
        assert_eq!(sent(&server).len(), 1, "the guests hear of it once");
    }

    #[test]
    fn notes_of_plain_lines_are_written_over_and_formatted_ones_are_not() {
        for (kept, rich, is_text) in [
            ("One\nTwo", Value::Null, true),
            ("One\nTwo", json!("<div>One<br>Two</div>"), true),
            (
                "One\nTwo",
                json!("<ul><li>One</li><li>Two</li></ul>"),
                false,
            ),
            ("<b>One</b>", Value::Null, false),
        ] {
            let server = Server::start(&["calendar.zoho.com"]);
            let mut item = repeating();
            item["description"] = json!(kept);
            let event = zoho().read("c", &item).unwrap();
            item["richtext_description"] = rich;
            let asked = item.clone();
            server.handle(move |_| Some(Reply::json(200, &json!({"events": [asked]}))));
            assert_eq!(zoho().notes_are_text(&event).unwrap(), is_text, "{item}");
            let mut draft = Draft::of(&event);
            draft.notes = "Mine\nin lines".into();
            let written = zoho().update(&event, &draft, Times::This);
            assert_eq!(written.is_ok(), is_text, "{item}");
            let sent = sent(&server);
            assert_eq!(sent.len(), usize::from(is_text), "{item}");
            if is_text {
                assert_eq!(sent[0].1["description"], "Mine\nin lines");
            }
        }
    }

    /// The notes as Zoho keeps them, from what it is sent: tags go, and the rest is decoded.
    fn kept_notes(sent: &str) -> String {
        let mut kept = String::new();
        let mut rest = sent;
        while let Some((before, after)) = rest.split_once('<') {
            kept.push_str(before);
            let is_tag = after.starts_with(|c: char| c.is_alphabetic());
            match is_tag.then(|| after.split_once('>').map_or("", |(_, after)| after)) {
                Some(after) => rest = after,
                None => {
                    kept.push('<');
                    rest = after;
                }
            }
        }
        kept.push_str(rest);
        kept.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    }

    /// One event of the user's, which takes each change as Zoho does. The calendars are listed
    /// as `calendars`, and those that do not count say every event leaves the user available.
    fn keeping(item: Value, calendars: Value) -> Server {
        let server = Server::start(&["calendar.zoho.com"]);
        let item = std::sync::Mutex::new(item);
        server.handle(move |asked| {
            if asked.path.starts_with("/api/v1/calendars?") {
                return Some(Reply::json(200, &json!({"calendars": calendars})));
            }
            let mut item = item.lock().unwrap();
            if asked.method != "GET" {
                let data = eventdata(asked);
                for (name, value) in data.as_object().unwrap() {
                    if !["uid", "recurrenceid", "etag", "dateandtime"].contains(&name.as_str()) {
                        item[name] = value.clone();
                    }
                }
                if let Some(sent) = data["description"].as_str() {
                    item["description"] = json!(kept_notes(sent));
                    item["richtext_description"] = Value::Null;
                }
            }
            let mut calendars = calendars.as_array().unwrap().iter();
            if calendars.any(|one| {
                one["include_infreebusy"] == false
                    && asked
                        .path
                        .contains(&format!("/{}/", one["uid"].as_str().unwrap()))
            }) {
                item["transparency"] = json!(1);
            }
            let mut said = item.clone();
            if asked.path.contains("byinstance=") {
                // Not known to be said in a list.
                forget(&mut said, "richtext_description");
            }
            Some(Reply::json(200, &json!({"events": [said]})))
        });
        server
    }

    fn mine() -> Value {
        let mut item = repeating();
        item["role"] = json!("organizer");
        item["organizer"] = json!("ana@example.com");
        item
    }

    const TYPED: &str = "x < y et a<b, <moi@ici.fr> & c>d\n&lt;balise&gt; fin";

    #[test]
    fn notes_come_back_as_they_were_typed_and_can_be_changed_again() {
        let server = keeping(mine(), json!([]));
        let seen = |event: &Event| {
            let read = december(&zoho()).pop().unwrap();
            assert_eq!(read.id, event.id);
            read
        };
        let mut draft = Draft::of(&zoho().read("c", &mine()).unwrap());
        draft.notes = TYPED.into();
        let made = zoho().create("c", &draft).unwrap();
        assert_eq!(made.notes, TYPED);
        let mut event = seen(&made);
        // The second has what looks like a tag, and is none.
        for notes in [TYPED, "a<b et c>d <leo@example.com>"] {
            let draft = Draft {
                notes: notes.into(),
                ..Draft::of(&event)
            };
            let changed = zoho().update(&event, &draft, Times::This).unwrap();
            assert_eq!(changed.notes, notes);
            event = seen(&changed);
            assert_eq!(event.notes, notes);
            assert!(zoho().notes_are_text(&event).unwrap());
        }
        // Said in the event alone, even a tag is text.
        let changed = zoho().update(
            &event,
            &Draft {
                notes: "A <b> fin".into(),
                ..Draft::of(&event)
            },
            Times::This,
        );
        assert_eq!(changed.unwrap().notes, "A <b> fin");
        // The title and the place are kept as they are sent.
        let draft = Draft {
            title: "a & <b>".into(),
            place: "<c> & d".into(),
            ..draft
        };
        let data = made_of(&server, &draft);
        assert_eq!(
            (&data["title"], &data["location"]),
            (&json!("a & <b>"), &json!("<c> & d"))
        );
    }

    fn made_of(server: &Server, draft: &Draft) -> Value {
        zoho().create("c", draft).unwrap();
        sent(server).pop().unwrap().1
    }

    #[test]
    fn notes_put_again_with_the_whole_event_are_not_lost() {
        for (rich, name, expected) in [
            (Value::Null, "description", json!(escaped(TYPED))),
            (
                json!("<b>x</b> &amp; y"),
                "richtext_description",
                json!("<b>x</b> &amp; y"),
            ),
        ] {
            let mut item = mine();
            item["description"] = json!(TYPED);
            item["richtext_description"] = rich;
            let server = keeping(item.clone(), json!([]));
            let event = zoho().read("c", &item).unwrap();
            let mut draft = Draft::of(&event);
            draft.guests.clear();
            zoho().update(&event, &draft, Times::This).unwrap();
            let (method, data) = sent(&server).pop().unwrap();
            assert_eq!((method.as_str(), &data[name]), ("PUT", &expected));
        }
    }

    #[test]
    fn a_change_to_the_notes_of_a_series_whose_answer_got_lost_is_known_to_be_made() {
        let server = Server::start(&["calendar.zoho.com"]);
        let item = std::sync::Mutex::new(mine());
        server.handle(move |asked| {
            let mut item = item.lock().unwrap();
            if asked.method != "GET" {
                let data = eventdata(asked);
                item["description"] = json!(kept_notes(data["description"].as_str().unwrap()));
                item["richtext_description"] = Value::Null;
                item["etag"] = json!(9);
                return Some(Reply::status(502));
            }
            Some(Reply::json(200, &json!({"events": [*item]})))
        });
        let event = zoho().read("c", &mine()).unwrap();
        let draft = Draft {
            notes: "A <b> & <moi@ici.fr>".into(),
            agreed: usize::MAX,
            ..Draft::of(&event)
        };
        let changed = zoho().update(&event, &draft, Times::All).unwrap();
        assert_eq!(changed.notes, draft.notes);
        assert_eq!(sent(&server).len(), 1);
    }

    fn listed(id: &str, counts: Option<bool>) -> Value {
        let mut one = json!({"uid": id, "name": id, "privilege": "owner", "category": "own"});
        if let Some(counts) = counts {
            one["include_infreebusy"] = json!(counts);
        }
        one
    }

    fn in_december(calendar: &str) -> Event {
        let [from, to] =
            ["2026-12-05T00:00:00Z", "2026-12-28T00:00:00Z"].map(|at| at.parse().unwrap());
        zoho().events(calendar, from, to).unwrap().pop().unwrap()
    }

    #[test]
    fn a_calendar_that_does_not_count_says_nothing_of_the_user_being_available() {
        // What is known of a calendar is kept from one test to another: each has its own.
        let calendars = json!([
            listed("uncounted", Some(false)),
            listed("counted", Some(true)),
            listed("unsaid", None),
        ]);
        let mut item = mine();
        item["transparency"] = json!(1);
        let server = keeping(item, calendars);
        let asked_calendars = || {
            let log = server.log();
            let lists = log
                .iter()
                .filter(|a| a.path.starts_with("/api/v1/calendars?"));
            lists.count()
        };
        for (calendar, free) in [("counted", true), ("unsaid", true), ("uncounted", false)] {
            let event = in_december(calendar);
            assert_eq!((event.free, event.can_set_free), (free, free), "{calendar}");
        }
        // Asked for once, for all of them and by all that ask.
        assert_eq!(asked_calendars(), 1);
        let calendars = zoho().calendars().unwrap();
        let keeps: Vec<bool> = calendars.iter().map(|one| one.keeps_free).collect();
        assert_eq!(keeps, [false, true, true]);
        let busy = in_december("uncounted");
        // As it was read before this was known, and as copied from elsewhere.
        let stale = Event {
            free: true,
            can_set_free: true,
            ..busy.clone()
        };
        for (event, free) in [(&stale, false), (&stale, true), (&busy, true)] {
            for times in [Times::This, Times::All, Times::Following] {
                let before = sent(&server).len();
                let draft = Draft {
                    free,
                    agreed: usize::MAX,
                    ..Draft::of(event)
                };
                let same = zoho().update(event, &draft, times).unwrap();
                assert!(!same.free && !same.can_set_free);
                assert_eq!(sent(&server).len(), before, "nothing is left to change");
                // With a guest out, all is put again but that.
                let draft = Draft {
                    title: format!("{before}"),
                    guests: match times {
                        Times::This => Vec::new(),
                        _ => draft.guests.clone(),
                    },
                    ..draft
                };
                let changed = zoho().update(event, &draft, times).unwrap();
                assert_eq!(changed.title, draft.title);
                assert!(!changed.free && !changed.can_set_free);
                let (_, data) = sent(&server).pop().unwrap();
                assert!(data.get("transparency").is_none(), "{data}");
                // As it was, for the next.
                let back = in_december("uncounted");
                let draft = Draft {
                    title: event.title.clone(),
                    guests: event.guests.clone(),
                    ..Draft::of(&back)
                };
                zoho().update(&back, &draft, Times::This).unwrap();
            }
        }
        assert_eq!(asked_calendars(), 2);
    }

    #[test]
    fn an_available_event_is_made_busy_in_a_calendar_that_does_not_count() {
        let server = keeping(mine(), json!([listed("fresh", Some(false))]));
        let draft = Draft {
            key: "0a1b".into(),
            free: true,
            ..Draft::of(&zoho().read("fresh", &mine()).unwrap())
        };
        let event = zoho().read("elsewhere", &mine()).unwrap();
        for made in [
            zoho().create("fresh", &draft).unwrap(),
            zoho().copy(&event, "fresh", &draft).unwrap(),
        ] {
            assert!(!made.free && !made.can_set_free);
        }
        for (_, data) in sent(&server) {
            assert!(data.get("transparency").is_none(), "{data}");
        }
        let free = Event {
            free: true,
            ..event
        };
        server.handle(|_| Some(Reply::json(200, &json!({"events": [mine()]}))));
        let moved = zoho().move_to(&free, "fresh").unwrap();
        assert!(!moved.free && !moved.can_set_free);
    }

    #[test]
    fn a_new_calendar_counts_in_when_the_user_is_busy() {
        let server = Server::start(&["calendar.zoho.com"]);
        let is_made = std::sync::atomic::AtomicBool::new(false);
        server.handle(move |asked| {
            use std::sync::atomic::Ordering::Relaxed;
            if asked.method == "POST" {
                is_made.store(true, Relaxed);
            }
            let all = match is_made.load(Relaxed) {
                true => vec![listed("made", Some(true))],
                false => Vec::new(),
            };
            Some(Reply::json(200, &json!({"calendars": all})))
        });
        assert_eq!(zoho().create_calendar("made").unwrap().id, "made");
        let log = server.log();
        let asked = log.iter().find(|asked| asked.method == "POST").unwrap();
        let url = url::Url::parse(&format!("https://x{}", asked.path)).unwrap();
        let (_, data) = url.query_pairs().next().unwrap();
        let data: Value = serde_json::from_str(&data).unwrap();
        assert_eq!(data["include_infreebusy"], true);
    }

    /// A weekly meeting of the user's since the first of December, or a single one, with a
    /// guest or nobody invited: the one of the 22nd.
    fn meeting(repeats: bool, is_with_guest: bool, first: &str) -> (Server, Event) {
        let item = move |day: &str| {
            let mut item = mine();
            let hours = [("start", "100000"), ("end", "101500")];
            for (name, hour) in hours {
                item["dateandtime"][name] = json!(format!("{day}T{hour}+0100"));
            }
            let guests = json!([{"email": "zoe@example.com", "status": "ACCEPTED"}]);
            item["attendees"] = if is_with_guest { guests } else { Value::Null };
            forget(&mut item, "recurrenceid");
            if !repeats {
                forget(&mut item, "rrule");
            }
            item
        };
        let (mut one, whole) = (item("20261222"), item(first));
        if repeats {
            one["recurrenceid"] = json!("20261222T090000Z");
        }
        let event = zoho().read("c", &one).unwrap();
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(move |asked| {
            let is_one = ["range=", "recurrenceid="]
                .iter()
                .any(|n| asked.path.contains(n));
            let item = if is_one { &one } else { &whole };
            Some(Reply::json(200, &json!({"events": [item]})))
        });
        (server, event)
    }

    #[test]
    fn the_guests_are_named_as_told_when_they_hear_of_it_and_never_otherwise() {
        const FIRST: &str = "20261201";
        let renamed = |event: &Event| Draft {
            title: "Plans".into(),
            agreed: usize::MAX,
            ..Draft::of(event)
        };
        let repeating_as = |event: &Event, repeat: Option<u32>| Draft {
            was: Some(zoho().repeats(event).unwrap()),
            repeat: repeat.map(|weeks| Repeat::new(weeks, On::Weeks([1].into()))),
            agreed: usize::MAX,
            ..Draft::of(event)
        };
        use Times::{All, Following, This};
        for is_with_guest in [false, true] {
            let is_told = |server: &Server, method: &str, path: &str| {
                let sent = sent(server);
                assert_eq!(sent.len(), 1, "{path}");
                assert_eq!(sent[0].0, method, "{path}");
                let told = sent[0].1.get("notify_attendee");
                let expected = is_with_guest.then(|| json!(1));
                assert_eq!(told, expected.as_ref(), "{path}, {is_with_guest}");
            };
            for (repeats, times) in [(false, This), (true, This), (true, All), (true, Following)] {
                let path = format!("{repeats}, {times:?}");
                let (server, event) = meeting(repeats, is_with_guest, FIRST);
                zoho().update(&event, &renamed(&event), times).unwrap();
                is_told(&server, "PATCH", &path);
                let (server, event) = meeting(repeats, is_with_guest, FIRST);
                zoho().delete(&event, times).unwrap();
                is_told(&server, "DELETE", &path);
            }
            // Another rule for all of it or a part, no more times after one, and none at all.
            for (first, repeat, times, method) in [
                (FIRST, Some(2), All, "PATCH"),
                (FIRST, Some(2), Following, "PATCH"),
                (FIRST, None, Following, "PATCH"),
                ("20261222", None, Following, "PUT"),
            ] {
                let (server, event) = meeting(true, is_with_guest, first);
                let draft = repeating_as(&event, repeat);
                zoho().update(&event, &draft, times).unwrap();
                is_told(&server, method, &format!("{first}, {repeat:?}, {times:?}"));
            }
            let (server, event) = meeting(false, is_with_guest, FIRST);
            let draft = repeating_as(&event, Some(1));
            zoho().update(&event, &draft, This).unwrap();
            is_told(&server, "PATCH", "repeats from now on");
            let (server, event) = meeting(false, is_with_guest, FIRST);
            zoho().create("c", &Draft::of(&event)).unwrap();
            is_told(&server, "POST", "made");
        }
        // What is the user's own is heard by no guest, and one who is taken out hears it.
        for (repeats, times) in [(false, This), (true, This), (true, All)] {
            let (server, event) = meeting(repeats, true, FIRST);
            let draft = Draft {
                reminder: Some(30),
                agreed: usize::MAX,
                ..Draft::of(&event)
            };
            zoho().update(&event, &draft, times).unwrap();
            let draft = Draft {
                guests: Vec::new(),
                ..draft
            };
            zoho().update(&event, &draft, times).unwrap();
            let sent = sent(&server);
            assert_eq!((sent[0].0.as_str(), sent[1].0.as_str()), ("PATCH", "PUT"));
            assert!(sent[0].1.get("notify_attendee").is_none(), "{times:?}");
            assert_eq!(sent[1].1["notify_attendee"], 1, "{times:?}");
        }
    }

    #[test]
    fn one_time_of_a_series_always_says_when_it_is_now() {
        type Change = fn(&mut Draft);
        let server = Server::start(&["calendar.zoho.com"]);
        // As it was made, and moved by itself to the next day.
        for day in ["20261222", "20261223"] {
            let mut item = mine();
            item["dateandtime"]["start"] = json!(format!("{day}T100000+0100"));
            item["dateandtime"]["end"] = json!(format!("{day}T101500+0100"));
            item["isbrk"] = json!(day != "20261222");
            (item["transparency"], item["isprivate"]) = (json!(0), json!(false));
            let now = item.clone();
            server.handle(move |_| Some(Reply::json(200, &json!({"events": [now]}))));
            let event = zoho().read("c", &item).unwrap();
            assert!(!event.guests.is_empty());
            assert_eq!(event.changed_alone, day != "20261222");
            let same = Draft::of(&event);
            let changed = |change: Change| {
                let mut draft = same.clone();
                change(&mut draft);
                let made = zoho().update(&event, &draft, Times::This).unwrap();
                assert_eq!(made.id, event.id);
                assert!(made.changed_alone, "from now on");
                let (method, data) = sent(&server).pop().unwrap();
                // Which time it is, by when it was first, wherever it was moved.
                assert_eq!(data["recurrenceid"], "20261222T090000Z");
                assert_eq!(data["recurrence_edittype"], "only");
                (method, data, made.start)
            };
            let silent: [Change; 4] = [
                |draft| draft.reminder = Some(30),
                |draft| draft.reminder = None,
                |draft| draft.free = true,
                |draft| draft.marked_private = true,
            ];
            for change in silent {
                let (method, data, start) = changed(change);
                assert_eq!((method.as_str(), start), ("PATCH", event.start));
                assert_eq!(data["isallday"], false);
                assert_eq!(data["dateandtime"]["start"], format!("{day}T090000Z"));
                assert!(data.get("notify_attendee").is_none(), "{data}");
            }
            let heard: [(Change, &str, String); 4] = [
                (
                    |draft| draft.title = "Plans".into(),
                    "PATCH",
                    format!("{day}T090000Z"),
                ),
                (
                    |draft| draft.guests.clear(),
                    "PUT",
                    format!("{day}T090000Z"),
                ),
                // With the user's own changes in the same save too.
                (
                    |draft| (draft.reminder, draft.place) = (Some(30), "Room 2".into()),
                    "PATCH",
                    format!("{day}T090000Z"),
                ),
                (
                    |draft| {
                        draft.start = When::At("2026-12-24T09:00:00Z".parse().unwrap());
                        draft.end = When::At("2026-12-24T10:00:00Z".parse().unwrap());
                    },
                    "PATCH",
                    "20261224T090000Z".to_string(),
                ),
            ];
            for (change, by, start) in heard {
                let (method, data, _) = changed(change);
                assert_eq!(method, by);
                assert_eq!(data["dateandtime"]["start"], start);
                assert_eq!(
                    (&data["isallday"], &data["notify_attendee"]),
                    (&json!(false), &json!(1))
                );
            }
        }
    }

    #[test]
    fn an_event_too_long_to_be_sent_is_not_said_to_be_perhaps_made() {
        let server = Server::start(&["calendar.zoho.com"]);
        let mut draft = Draft::of(&zoho().read("c", &repeating()).unwrap());
        draft.notes = "\u{4f1a}".repeat(8_000);
        assert!(!zoho().create("c", &draft).unwrap_err().is::<Unsure>());
        assert_eq!(server.requests(), 0);
    }

    #[test]
    fn a_new_event_is_sent_with_the_day_after_its_rule_and_its_guests() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|_| Some(Reply::json(200, &json!({"events": [repeating()]}))));
        let mut draft = Draft::of(&zoho().read("c", &repeating()).unwrap());
        draft.start = When::Day("2026-12-24".parse().unwrap());
        draft.end = When::Day("2026-12-26".parse().unwrap());
        draft.repeat = Some(Repeat::new(1, On::YearDate));
        zoho().create("c", &draft).unwrap();
        let (method, data) = sent(&server).remove(0);
        assert_eq!(method, "POST");
        assert_eq!(data["isallday"], true);
        assert_eq!(data["dateandtime"]["start"], "20261224");
        assert_eq!(data["dateandtime"]["end"], "20261226");
        assert_eq!(
            data["rrule"],
            "FREQ=YEARLY;INTERVAL=1;BYMONTH=12;BYMONTHDAY=24"
        );
        assert_eq!(data["notify_attendee"], 1);
        assert_eq!(data["attendees"][0]["email"], "zoe@example.com");
    }

    const HOME: &str = "ana@home.example";

    /// An event of the user's, or a series, as Zoho keeps it: without `HOME`, an address that
    /// is theirs there too. It answers a change with whoever is there, or `says` nothing of them.
    fn leaves_home_out(server: &Server, mut item: Value, says: bool) -> Event {
        item["role"] = json!("organizer");
        item["organizer"] = json!("ana@example.com");
        item.as_object_mut().unwrap().remove("attendees");
        let event = zoho().read("c", &item).unwrap();
        let kept = std::sync::Mutex::new(item);
        server.handle(move |asked| {
            let mut kept = kept.lock().unwrap();
            let is_change = asked.method != "GET";
            if is_change {
                let mut invited = eventdata(asked)["attendees"].clone();
                if let Some(all) = invited.as_array_mut() {
                    all.retain(|guest| guest["email"] != HOME);
                }
                kept["etag"] = json!(number(&kept["etag"]).unwrap() + 1);
                // With nobody left, Zoho does not name the list at all.
                kept["attendees"] = match super::super::moving::is_blank(&invited) {
                    true => Value::Null,
                    false => invited,
                };
            }
            let mut answer = kept.clone();
            if is_change && !says {
                answer["attendees"] = Value::Null;
            }
            Some(Reply::json(200, &json!({"events": [answer]})))
        });
        event
    }

    fn single() -> Value {
        let mut item = repeating();
        for name in ["rrule", "recurrenceid"] {
            item.as_object_mut().unwrap().remove(name);
        }
        item
    }

    fn inviting(event: &Event, people: &[&str]) -> Draft {
        let guest = |email: &&str| Guest {
            email: email.to_string(),
            ..Guest::default()
        };
        Draft {
            guests: people.iter().map(guest).collect(),
            ..Draft::of(event)
        }
    }

    fn emails(event: &Event) -> Vec<&str> {
        event.guests.iter().map(|g| g.email.as_str()).collect()
    }

    #[test]
    fn a_guest_zoho_leaves_out_is_not_said_to_be_invited() {
        const ZOE: &str = "zoe@example.com";
        let server = Server::start(&["calendar.zoho.com"]);
        for says in [true, false] {
            for (asked, there) in [(&[HOME][..], &[][..]), (&[HOME, ZOE], &[ZOE])] {
                let event = leaves_home_out(&server, single(), says);
                let draft = inviting(&event, asked);
                let made = zoho().create("c", &draft).unwrap();
                assert_eq!(emails(&made), there, "made, {says}");

                let event = leaves_home_out(&server, single(), says);
                let changed = zoho().update(&event, &draft, Times::This).unwrap();
                assert_eq!(emails(&changed), there, "changed, {says}");

                let mut anew = draft.clone();
                anew.was = Some(Repeats::Once);
                anew.repeat = Some(Repeat::new(1, On::Weeks([1].into())));
                let event = leaves_home_out(&server, single(), says);
                let repeats = zoho().update(&event, &anew, Times::This).unwrap();
                assert_eq!(emails(&repeats), there, "repeats, {says}");

                for times in [Times::This, Times::All] {
                    let event = leaves_home_out(&server, repeating(), says);
                    let draft = inviting(&event, asked);
                    let series = zoho().update(&event, &draft, times).unwrap();
                    assert_eq!(emails(&series), there, "{times:?}, {says}");
                }
            }
        }
    }

    #[test]
    fn a_guest_is_only_left_out_when_zoho_surely_says_so() {
        let server = Server::start(&["calendar.zoho.com"]);
        let is_changed = std::sync::atomic::AtomicBool::new(false);
        // The answer names nobody, and the event cannot be read after it.
        server.handle(move |asked| {
            let order = std::sync::atomic::Ordering::SeqCst;
            if asked.method != "GET" {
                is_changed.store(true, order);
            } else if is_changed.load(order) {
                return Some(Reply::status(404));
            }
            Some(Reply::json(200, &json!({"events": [single_mine()]})))
        });
        let event = zoho().read("c", &single_mine()).unwrap();
        let draft = inviting(&event, &["zoe@example.com"]);
        let changed = zoho().update(&event, &draft, Times::This).unwrap();
        assert_eq!(emails(&changed), ["zoe@example.com"]);
        let made = zoho().create("c", &draft).unwrap();
        assert_eq!(emails(&made), ["zoe@example.com"]);
        // A series read as it was before the change says nothing of who was invited.
        let mut series = repeating();
        series["role"] = json!("organizer");
        series.as_object_mut().unwrap().remove("attendees");
        let event = zoho().read("c", &series).unwrap();
        server.handle(move |_| Some(Reply::json(200, &json!({"events": [series]}))));
        let draft = inviting(&event, &["zoe@example.com"]);
        let changed = zoho().update(&event, &draft, Times::All).unwrap();
        assert_eq!(emails(&changed), ["zoe@example.com"]);
    }

    fn single_mine() -> Value {
        let mut item = single();
        item["role"] = json!("organizer");
        item.as_object_mut().unwrap().remove("attendees");
        item
    }

    #[test]
    fn a_color_is_given_back_and_asks_zoho_for_nothing() {
        let server = Server::start(&["calendar.zoho.com"]);
        let mut item = repeating();
        item["role"] = json!("organizer");
        let now = item.clone();
        server.handle(move |_| Some(Reply::json(200, &json!({"events": [now]}))));
        let event = zoho().read("c", &item).unwrap();
        let mut draft = Draft::of(&event);
        draft.color = Some(0xd50000);
        for times in [Times::This, Times::All] {
            let red = zoho().update(&event, &draft, times).unwrap();
            assert_eq!(red.color, Some(0xd50000));
        }
        assert!(sent(&server).is_empty());
    }

    #[test]
    fn available_and_private_are_read_and_written_alone_without_telling_a_guest() {
        let server = Server::start(&["calendar.zoho.com"]);
        let mut item = repeating();
        item["role"] = json!("organizer");
        // Said by neither, neither can be shown.
        let unsaid = zoho().read("c", &item).unwrap();
        assert!(!unsaid.can_set_free && !unsaid.can_set_private);
        for (free, marked) in [(false, false), (true, true)] {
            item["transparency"] = json!(i32::from(free));
            item["isprivate"] = json!(marked);
            let now = item.clone();
            server.handle(move |_| Some(Reply::json(200, &json!({"events": [now]}))));
            let event = zoho().read("c", &item).unwrap();
            assert_eq!((event.free, event.marked_private), (free, marked));
            assert!(event.can_set_free && event.can_set_private && !event.private);
            let last = |draft: &Draft| {
                zoho().update(&event, draft, Times::This).unwrap();
                sent(&server).pop().unwrap().1
            };
            let data = last(&Draft {
                title: "Later".into(),
                ..Draft::of(&event)
            });
            assert!(data.get("transparency").is_none() && data.get("isprivate").is_none());
            let data = last(&Draft {
                free: !free,
                ..Draft::of(&event)
            });
            assert_eq!(data["transparency"], i32::from(!free));
            assert!(data.get("isprivate").is_none());
            assert!(data.get("notify_attendee").is_none(), "{data}");
            let data = last(&Draft {
                marked_private: !marked,
                ..Draft::of(&event)
            });
            assert_eq!(data["isprivate"], !marked);
            assert!(data.get("transparency").is_none());
            assert!(data.get("notify_attendee").is_none(), "{data}");
            // Put whole to take a guest out, it keeps both but for what is changed.
            let data = last(&Draft {
                guests: Vec::new(),
                free: !free,
                ..Draft::of(&event)
            });
            assert_eq!(data["transparency"], i32::from(!free));
            assert_eq!(data["isprivate"], marked);
            let new = made(&Draft::of(&event));
            assert_eq!(new.get("transparency"), free.then(|| json!(1)).as_ref());
            assert_eq!(new.get("isprivate"), marked.then_some(json!(true)).as_ref());
        }
    }

    #[test]
    fn what_the_times_of_a_series_do_not_say_is_said_by_the_series() {
        let server = Server::start(&["calendar.zoho.com"]);
        let mut whole = repeating();
        whole["isprivate"] = json!(true);
        whole["transparency"] = json!(1);
        server.handle(move |asked| {
            let is_each = asked.path.contains("byinstance=true");
            let item = if is_each { repeating() } else { whole.clone() };
            Some(Reply::json(200, &json!({"events": [item]})))
        });
        let event = december(&zoho()).pop().unwrap();
        assert!(event.free && event.marked_private);
        assert!(event.can_set_free && event.can_set_private);
    }

    #[test]
    fn a_calendar_where_the_user_would_not_see_it_keeps_nothing_private() {
        let server = Server::start(&["calendar.zoho.com"]);
        let all = ["owner", "delegate", "edit", "moderate"]
            .map(|privilege| json!({"uid": privilege, "name": "C", "privilege": privilege}));
        server.handle(move |_| Some(Reply::json(200, &json!({"calendars": all}))));
        let calendars = zoho().calendars().unwrap();
        let keeps: Vec<bool> = calendars.iter().map(|one| one.keeps_private).collect();
        assert_eq!(keeps, [true, true, false, false]);
    }

    #[test]
    fn an_event_with_nobody_invited_names_no_guests() {
        // Zoho answers a list of nobody with `ARRAY_SIZE_OUT_OF_RANGE` and makes nothing.
        let mut draft = Draft::of(&zoho().read("c", &repeating()).unwrap());
        draft.guests.clear();
        let data = made(&draft);
        assert!(data.get("attendees").is_none());
        assert!(data.get("notify_attendee").is_none());
    }

    #[test]
    fn a_group_calendar_the_user_moderates_takes_events() {
        let server = Server::start(&["calendar.zoho.com"]);
        let listed = |privilege: &str| {
            json!({"uid": privilege, "name": privilege, "privilege": privilege,
                "category": "group", "caltype": "group", "isdefault": false})
        };
        let all = json!({"calendars": [listed("moderate"), listed("view")]});
        server.handle(move |_| Some(Reply::json(200, &all)));
        let calendars = zoho().calendars().unwrap();
        let writable: Vec<bool> = calendars.iter().map(|one| one.writable).collect();
        assert_eq!(writable, [true, false]);
        assert!(!calendars.iter().any(|one| one.deletable || one.own));
    }

    #[test]
    fn a_reminder_is_before_the_start_and_tells_no_guest() {
        let server = Server::start(&["calendar.zoho.com"]);
        let mut item = repeating();
        item["role"] = json!("organizer");
        item["reminders"] = json!([
            {"minutes": "-10", "action": "popup"}, {"minutes": "+5", "action": "email"},
            {"minutes": "-60", "action": "email"}]);
        let now = item.clone();
        server.handle(move |_| Some(Reply::json(200, &json!({"events": [now]}))));
        let event = zoho().read("c", &item).unwrap();
        assert_eq!(event.reminder, Some(10));
        let kept = [
            json!({"minutes": 5, "action": "email"}),
            json!({"minutes": -60, "action": "email"}),
        ];
        let with = |minutes: i64| {
            let popup = json!({"minutes": minutes, "action": "popup"});
            json!([popup, kept[0], kept[1]])
        };
        for (reminder, sent_as) in [
            (Some(30), with(-30)),
            (Some(0), with(0)),
            (None, Value::Null),
        ] {
            let draft = Draft {
                reminder,
                ..Draft::of(&event)
            };
            zoho().update(&event, &draft, Times::This).unwrap();
            let (_, data) = sent(&server).pop().unwrap();
            let mut expected = json!({
                "uid": "05bc@zoho.com",
                "recurrenceid": "20261222T090000Z",
                "recurrence_edittype": "only",
                "isallday": false,
                "dateandtime": {"timezone": "Europe/Paris", "start": "20261222T090000Z",
                    "end": "20261222T091500Z"},
            });
            // An empty list is refused: with none said, none is left.
            if !sent_as.is_null() {
                expected["reminders"] = sent_as;
            }
            assert_eq!(data, expected);
            let new = reminder
                .map(|minutes: u32| json!({"minutes": -i64::from(minutes), "action": "popup"}));
            assert_eq!(
                made(&draft).get("reminders"),
                new.map(|new| json!([new])).as_ref()
            );
        }
    }

    #[test]
    fn an_email_that_reminds_stays_one_at_another_time() {
        let server = Server::start(&["calendar.zoho.com"]);
        let mut item = repeating();
        item["role"] = json!("organizer");
        item["reminders"] = json!([
            {"minutes": "-10", "action": "popup"}, {"minutes": "-5", "action": "email"}]);
        let now = item.clone();
        server.handle(move |_| Some(Reply::json(200, &json!({"events": [now]}))));
        let event = zoho().read("c", &item).unwrap();
        assert_eq!(event.reminder, Some(5));
        let draft = Draft {
            reminder: Some(15),
            ..Draft::of(&event)
        };
        zoho().update(&event, &draft, Times::This).unwrap();
        let (_, data) = sent(&server).pop().unwrap();
        assert_eq!(
            data["reminders"],
            json!([{"minutes": -15, "action": "email"}, {"minutes": -10, "action": "popup"}])
        );
    }

    #[test]
    fn an_answer_that_would_write_to_every_guest_is_not_given() {
        let server = Server::start(&["calendar.zoho.com"]);
        let event = zoho().read("c", &repeating()).unwrap();
        let refused = zoho().answer(&event, Answer::Yes, Times::This).unwrap_err();
        assert!(refused.is::<NotAllowed>());
        assert_eq!(server.requests(), 0);
    }

    #[test]
    fn an_event_whose_answer_got_lost_is_looked_for_and_not_made_twice() {
        let server = Server::start(&["calendar.zoho.com"]);
        let mut mine = repeating();
        mine["role"] = json!("organizer");
        let there = mine.clone();
        server.handle(move |asked| {
            Some(match asked.method.as_str() {
                "POST" => Reply::status(504),
                _ => Reply::json(200, &json!({"events": [there]})),
            })
        });
        let mut draft = Draft::of(&zoho().read("c", &mine).unwrap());
        assert_eq!(zoho().create("c", &draft).unwrap().title, "Stand-up");
        draft.title = "Another".into();
        assert!(zoho().create("c", &draft).unwrap_err().is::<Unsure>());
        assert_eq!(sent(&server).len(), 2);
    }

    #[test]
    fn a_zoho_meeting_can_be_joined() {
        let mut item = repeating();
        let url = "https://meeting.zoho.com/meeting/meeting-start?key=1";
        item["app_data"] = json!({"meetingdata": {"meetinglink": url}});
        let event = zoho().read("c", &item).unwrap();
        assert_eq!(event.join.as_deref(), Some(url));
    }

    #[test]
    fn a_month_where_nothing_repeats_is_asked_for_once() {
        let server = Server::start(&["calendar.zoho.com"]);
        let mut once = repeating();
        (once["rrule"], once["recurrenceid"]) = (Value::Null, Value::Null);
        server.handle(move |_| Some(Reply::json(200, &json!({"events": [once]}))));
        let events = december(&zoho());
        assert_eq!((events.len(), events[0].reminder), (1, Some(10)));
        assert_eq!(server.requests(), 1);
    }

    #[test]
    fn a_search_reads_what_is_around_once_and_says_how_far() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|_| Some(Reply::json(200, &json!({"events": [repeating()]}))));
        let zoho = zoho();
        let search = |typed: &str| {
            let words = Words::new(typed).unwrap();
            let asked = super::Asked {
                words: &words,
                now: "2026-12-22T09:00:00Z".parse().unwrap(),
                wanted: &|| true,
            };
            zoho.search("c", &asked).unwrap()
        };
        let title = repeating()["title"].as_str().unwrap().to_lowercase();
        let found = search(&title);
        assert_eq!(found.events.len(), 1);
        let (from, to) = found.limits.between.unwrap();
        let now: DateTime<Utc> = "2026-12-22T09:00:00Z".parse().unwrap();
        assert!(from < now && now < to && to - now < RANGE * 12);
        let mut requests = server.requests();
        assert_eq!(requests, MOST_AT_ONCE);
        // The next ones go on from there, to the end.
        loop {
            search(&title);
            let more = server.requests() - requests;
            assert!(more <= MOST_AT_ONCE);
            requests += more;
            if more == 0 {
                break;
            }
        }
        let (from, to) = search(&title).limits.between.unwrap();
        assert!(now - from >= RANGE * 6 && to - now >= RANGE * 12);
        let requests = server.requests();
        assert_eq!(requests, 2 * 19);
        // The next letter asks for nothing, and what is typed never leaves.
        assert!(search("zzz").events.is_empty());
        assert_eq!(server.requests(), requests);
        assert!(server.log().iter().all(|asked| !asked.path.contains("zzz")));
        let event = zoho.read("c", &repeating()).unwrap();
        zoho.delete(&event, Times::This).unwrap();
        let requests = server.requests();
        search(&title);
        assert!(server.requests() > requests, "read again once changed");
    }

    /// What was read, by calendar and from when.
    fn stretches_read(server: &Server) -> Vec<(String, String)> {
        let log = server.log();
        let read = log.iter().map(|asked| {
            let url = url::Url::parse(&format!("https://x{}", asked.path)).unwrap();
            let calendar = url.path_segments().unwrap().nth(3).unwrap().to_string();
            let (_, range) = url.query_pairs().find(|(name, _)| name == "range").unwrap();
            let range: Value = serde_json::from_str(&range).unwrap();
            (calendar, text(&range["start"]))
        });
        read.collect()
    }

    /// A search for the dentist, on 22 December.
    fn look(zoho: &Zoho, calendars: &[String]) -> (Found, Option<anyhow::Error>) {
        let words = Words::new("dentist").unwrap();
        let asked = super::Asked {
            words: &words,
            now: "2026-12-22T09:00:00Z".parse().unwrap(),
            wanted: &|| true,
        };
        crate::calendar::search::search(Service::Zoho, zoho, calendars, &asked)
    }

    fn named(count: usize) -> Vec<String> {
        (0..count).map(|n| format!("c{n}")).collect()
    }

    #[test]
    fn a_search_reads_the_nearest_of_every_calendar_first_and_the_next_one_goes_further() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|asked| {
            let mut event = mine();
            (event["rrule"], event["recurrenceid"]) = (Value::Null, Value::Null);
            event["title"] = json!("Dentist");
            event["dateandtime"] = json!({"timezone": "Europe/Paris",
                "start": "20270222T100000+0100", "end": "20270222T110000+0100"});
            let url = url::Url::parse(&format!("https://x{}", asked.path)).unwrap();
            let (_, range) = url.query_pairs().find(|(name, _)| name == "range").unwrap();
            let range: Value = serde_json::from_str(&range).unwrap();
            let at = "20270222T090000Z";
            let is_there = asked.path.contains("/c9/")
                && text(&range["start"]).as_str() <= at
                && at < text(&range["end"]).as_str();
            let events = if is_there { vec![event] } else { Vec::new() };
            Some(Reply::json(200, &json!({"events": events})))
        });
        let (zoho, calendars) = (zoho(), named(10));
        let (mut found, _) = look(&zoho, &calendars);
        assert_eq!(
            found.events.len(),
            1,
            "two months away, in the last calendar"
        );
        assert_eq!(server.requests(), MOST_LATELY);
        let mut waits = 0;
        loop {
            let (from, to) = found.limits.between.unwrap();
            assert!(!found.limits.unread && !found.limits.more);
            // Each calendar was read over all that is said, and nothing twice.
            let read = stretches_read(&server);
            let mut start = from;
            while start < to {
                for calendar in &calendars {
                    let one = (calendar.clone(), stamp(When::At(start)));
                    assert_eq!(
                        read.iter().filter(|read| **read == one).count(),
                        1,
                        "{one:?}"
                    );
                }
                start += RANGE;
            }
            let requests = server.requests();
            if requests == 10 * 19 {
                break;
            }
            // Zoho was asked for enough: the same is found, and the rest a while later.
            assert_eq!(look(&zoho, &calendars).0, found);
            assert_eq!(server.requests(), requests);
            zoho.0.forget_reads();
            waits += 1;
            let (next, _) = look(&zoho, &calendars);
            let (first, last) = next.limits.between.unwrap();
            assert!(first <= from && last >= to && last - first > to - from);
            assert!(server.requests() <= requests + MOST_LATELY);
            found = next;
        }
        // The first ones are still known by then.
        assert!(crate::calendar::search::FRESH > crate::calendar::api::LATELY * waits);
    }

    #[test]
    fn a_search_says_when_a_calendar_was_not_read_and_no_period_then() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|_| Some(Reply::json(200, &json!({"events": []}))));
        let (zoho, calendars) = (zoho(), named(MOST_LATELY + 5));
        let (found, failed) = look(&zoho, &calendars);
        assert!(found.limits.unread && failed.is_none());
        assert_eq!(found.limits.between, None);
        zoho.0.forget_reads();
        let (found, _) = look(&zoho, &calendars);
        assert!(!found.limits.unread && found.limits.between.is_some());
    }

    #[test]
    fn a_calendar_that_fails_or_is_gone_does_not_keep_the_others_from_being_searched() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|asked| {
            let mut event = mine();
            event["title"] = json!("Dentist");
            Some(match &asked.path {
                path if path.contains("/c0/") => Reply::status(404),
                path if path.contains("/c1/") => Reply::status(500),
                _ => Reply::json(200, &json!({"events": [event]})),
            })
        });
        let calendars = named(3);
        let (found, failed) = look(&zoho(), &calendars);
        assert_eq!(found.events.len(), 1);
        assert!(failed.is_some() && !found.limits.unread);
        assert_eq!(found.limits.between, None);
        let (found, failed) = look(&zoho(), &[calendars[0].clone(), calendars[2].clone()]);
        assert!(failed.is_none() && found.limits.between.is_some());
        // Asked to slow down, no other is asked for.
        server.handle(|_| {
            let mut slower = Reply::status(429);
            slower.headers.push(("Retry-After".into(), "600".into()));
            Some(slower)
        });
        let requests = server.requests();
        let (found, failed) = look(&zoho(), &calendars);
        assert!(failed.is_none() && found.limits.unread);
        assert_eq!(server.requests(), requests + 1);
    }

    fn people(emails: &[&str]) -> Vec<String> {
        emails.iter().map(|email| email.to_string()).collect()
    }

    #[test]
    fn a_whole_day_taken_is_never_free() {
        let day = |day: u32| NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
        let at = |on: u32| When::Day(day(on)).moment().to_utc();
        for last in ["20261222", "20261223"] {
            let taken = json!({"startTime": "20261222", "endTime": last, "fbtype": "busy"});
            let seen = busy_in(&json!({"freebusy": [taken]}), asked_span());
            assert_eq!(seen, Seen::Busy(vec![(at(22), at(23))]), "until {last}");
        }
    }

    #[test]
    fn whole_days_are_taken_beside_hours_from_midnight_to_midnight_here() {
        let answer = json!({"freebusy": [
            {"startTime": "20270112T090000Z", "endTime": "20270112T100000Z", "fbtype": "busy"},
            {"startTime": "20270106Z", "endTime": "20270108Z", "fbtype": "busy"}]});
        let at = |text: &str| text.parse::<DateTime<Utc>>().unwrap();
        let asked = (at("2027-01-01T00:00:00Z"), at("2027-02-01T00:00:00Z"));
        let midnight = |day: &str| super::super::midnight(day.parse().unwrap()).to_utc();
        assert_eq!(
            busy_in(&answer, asked),
            Seen::Busy(vec![
                (midnight("2027-01-06"), midnight("2027-01-08")),
                (at("2027-01-12T09:00:00Z"), at("2027-01-12T10:00:00Z")),
            ])
        );
    }

    #[test]
    fn nobody_known_is_hidden_nothing_taken_is_free_and_the_rest_is_unread() {
        for (answer, seen) in [
            (json!({"NODATA": "nocal"}), Seen::Hidden),
            (json!({}), Seen::Busy(vec![])),
            (json!({"freebusy": []}), Seen::Busy(vec![])),
            (json!({"NODATA": "later"}), Seen::Unread),
            (json!({"freebusy": {}}), Seen::Unread),
            (json!({"error": "x"}), Seen::Unread),
            (json!([]), Seen::Unread),
            (Value::Null, Seen::Unread),
        ] {
            assert_eq!(busy_in(&answer, asked_span()), seen, "{answer}");
        }
    }

    #[test]
    fn guests_are_asked_about_one_by_one_and_only_what_is_known_is_said() {
        let server = Server::start(&["calendar.zoho.com"]);
        server.handle(|asked| {
            let time = |from: &str, to: &str, kind: &str| {
                let at = |hour: &str| format!("20261222T{hour}0000Z");
                json!({"startTime": at(from), "endTime": at(to), "fbtype": kind})
            };
            Some(match &asked.path {
                path if path.contains("jonah") => Reply::json(
                    200,
                    &json!({"freebusy": [time("09", "10", "busy"), time("11", "12", "free"),
                        time("14", "15", "tentative")]}),
                ),
                path if path.contains("out") => Reply::status(400),
                path if path.contains("odd") => Reply::json(200, &json!({"odd": true})),
                _ => Reply::status(500),
            })
        });
        let (from, to) = asked_span();
        let emails = [
            "jonah@a.com",
            "out@b.org",
            "odd@a.com",
            "down@a.com",
            "last@a.com",
        ];
        let seen = zoho().busy(&people(&emails), from, to).unwrap();
        let on = |from: &str, to: &str| {
            let at = |hour: &str| at(&format!("2026-12-22T{hour}:00:00Z"));
            (at(from), at(to))
        };
        assert_eq!(
            seen,
            [
                Seen::Busy(vec![on("09", "10"), on("14", "15")]),
                Seen::Hidden,
                Seen::Unread,
                Seen::Unread,
                Seen::Unread,
            ]
        );
        let asked = &server.log()[0].path;
        for part in [
            "uemail=jonah%40a.com",
            "sdate=20261220T000000",
            "edate=20270105T000000",
        ] {
            assert!(asked.contains(part), "{part} in {asked}");
        }
        assert!(zoho().busy(&people(&["down@a.com"]), from, to).is_err());
    }
}
