//! Microsoft 365 and Outlook.com calendars (Microsoft Graph), with `Calendars.ReadWrite`.

use anyhow::{Result, anyhow};
use chrono::{
    DateTime, Datelike as _, Days, Duration, Local, NaiveDate, NaiveDateTime, SecondsFormat,
    TimeZone as _, Utc, Weekday,
};
use serde_json::{Value, json};

use super::api::{Api, MAX_PAGES, is_no, segment, text};
use super::busy::{Seen, Span, by_groups};
use super::repeat::{Ends, LAST_DATE, LAST_WEEK, On, Repeat, from_its_first, week_of, weekday};
use super::search::{Asked, Found, MOST_SERIES};
use super::{
    Answer, Calendar, Changed, Changes, Draft, Event, Gone, Guest, MOST_GUESTS, MOST_NOTES,
    NotAllowed, Provider, Reminds, Service, Times, Unsure, When, series, stretch, twice, zones,
};
use super::{Repeats, anew, knows_who_hears, line, link, manage, one_line, same_address, short};
use super::{around_first, color, colors, deleted, first, join_in, known_zone, knows_who_loses};
use anew::Anew;
use series::{On as Every, Refused, Shift};

/// Times in UTC and notes as text, whatever the mailbox is set to.
const READ: [(&str, &str); 2] = [
    (
        "Prefer",
        "outlook.timezone=\"UTC\", outlook.body-content-type=\"text\"",
    ),
    ("Accept", "application/json"),
];
const FIELDS: &str = "id,type,iCalUId,seriesMasterId,originalStart,originalStartTimeZone,\
                      subject,start,end,isAllDay,isCancelled,isOrganizer,organizer,attendees,\
                      location,body,isOnlineMeeting,onlineMeeting,onlineMeetingUrl,webLink,\
                      showAs,sensitivity,responseStatus,reminderMinutesBeforeStart,isReminderOn";

/// The most people asked about at once, and the minutes each letter of their day stands for.
const MOST_ASKED: usize = 20;
const LETTER: i64 = 15;

mod moving;

pub(super) struct Microsoft(pub Api);

impl Microsoft {
    pub(super) fn read(&self, calendar: &str, item: &Value) -> Option<Event> {
        if item["isCancelled"] == true {
            return None;
        }
        let day = item["isAllDay"] == true;
        let (start, end) = stretch(when(&item["start"], day)?, when(&item["end"], day)?)?;
        let mine = item["isOrganizer"] == true;
        let private = item["sensitivity"] == "private" && !mine && item["subject"].is_null();
        // The whole of a repeating event, and none of its times.
        let whole = (item["type"] == "seriesMaster").then(|| item["id"].as_str());
        let organizer = item["organizer"]["emailAddress"]
            .is_object()
            .then(|| person(&item["organizer"]));
        let guests: Vec<Guest> = item["attendees"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|guest| guest["type"] != "resource")
            .map(person)
            .filter(|guest| {
                !guest.email.is_empty() && !guest.email.eq_ignore_ascii_case(&self.0.email)
            })
            .take(MOST_GUESTS)
            .collect();
        let place = line(&item["location"]["displayName"]);
        let notes = short(
            text(&item["body"]["content"]).replace("\r\n", "\n"),
            MOST_NOTES,
        );
        let video = item["onlineMeeting"]["joinUrl"]
            .as_str()
            .or_else(|| item["onlineMeetingUrl"].as_str())
            .and_then(link);
        Some(Event {
            id: item["id"].as_str()?.to_string(),
            account: self.0.account.clone(),
            calendar: calendar.to_string(),
            uid: uid(&text(&item["iCalUId"])),
            series: item["seriesMasterId"]
                .as_str()
                .or(whole.flatten())
                .map(String::from),
            changed_alone: false,
            original: item["originalStart"]
                .as_str()
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .map(|at| match start {
                    When::Day(_) => {
                        When::Day(day_of(at.to_utc(), &text(&item["originalStartTimeZone"])))
                    }
                    When::At(_) => When::At(at.to_utc()),
                }),
            title: line(&item["subject"]),
            start,
            end,
            join: video.or_else(|| join_in(&place, &notes)),
            place,
            notes,
            page: item["webLink"].as_str().and_then(link),
            organizer,
            made_by: None,
            guests,
            mine,
            can_change: mine && whole.is_none(),
            answer: (!mine).then(|| answer(&item["responseStatus"]["response"])),
            free: item["showAs"] == "free",
            private,
            // "personal" and "confidential" are words on it, and hide nothing.
            marked_private: !private && item["sensitivity"] == "private",
            can_set_free: true,
            can_set_private: true,
            reminder: (item["isReminderOn"] == true)
                .then(|| item["reminderMinutesBeforeStart"].as_u64())
                .flatten()
                .and_then(|minutes| u32::try_from(minutes).ok()),
            color: None,
        })
    }

    fn ask_for(&self, id: &str) -> Result<Value> {
        self.0
            .ask("GET", &path(id), &[("$select", FIELDS)], &READ, None)
    }

    fn readable(&self, calendar: &str, answer: &Value) -> Result<Event> {
        self.read(calendar, answer)
            .ok_or_else(|| anyhow!("Microsoft's answer was not readable"))
    }

    /// The event as it is by now. `Gone` when it was cancelled, and only then: one that cannot
    /// be read is still there.
    fn there(&self, calendar: &str, now: &Value) -> Result<Event> {
        match now["isCancelled"] == true {
            true => Err(Gone.into()),
            false => self.readable(calendar, now),
        }
    }

    fn with_kept(&self, made: Event, draft: &Draft, answer: &Value) -> Event {
        let address = |guest: &Value| text(&guest["emailAddress"]["address"]);
        let listed = answer["attendees"].as_array();
        let listed: Option<Vec<String>> = listed.map(|all| all.iter().map(address).collect());
        super::with_kept(made, draft, &self.0.email, listed.as_deref())
    }

    /// The first time of the repeating event `id`, just made.
    fn first_of(&self, calendar: &str, id: &str, start: When) -> Option<Event> {
        let (from, to) = around_first(start);
        let answer = self.0.ask(
            "GET",
            &format!("{}/instances", path(id)),
            &[
                ("startDateTime", &stamp(from)),
                ("endDateTime", &stamp(to)),
                ("$select", FIELDS),
            ],
            &READ,
            None,
        );
        let answer = answer.ok()?;
        let times = answer["value"].as_array()?.iter();
        first(times.filter_map(|item| self.read(calendar, item)).collect())
    }

    /// The time of the repeating event `whole` that comes after `now`, else its last one: they
    /// are only listed between two moments, looked at further and further away.
    fn next_of(
        &self,
        whole: &Event,
        now: DateTime<Utc>,
        wanted: &dyn Fn() -> bool,
    ) -> Result<Option<Event>> {
        const AWAY: [(i64, i64); 3] = [(0, 35), (35, 400), (400, 1_800)];
        let day = Duration::days;
        let ahead = AWAY.map(|(near, far)| (now + day(near), now + day(far), true));
        let behind = AWAY.map(|(near, far)| (now - day(far), now - day(near), false));
        for (from, to, is_ahead) in ahead.into_iter().chain(behind) {
            if !wanted() {
                return Ok(None);
            }
            let mut answer = self.0.ask(
                "GET",
                &format!("{}/instances", path(&whole.id)),
                &[
                    ("startDateTime", &stamp(from)),
                    ("endDateTime", &stamp(to)),
                    ("$select", FIELDS),
                    ("$top", "250"),
                ],
                &READ,
                None,
            )?;
            let mut times: Vec<Event> = Vec::new();
            for _ in 0..MAX_PAGES {
                let items = answer["value"].as_array().into_iter().flatten();
                times.extend(items.filter_map(|item| self.read(&whole.calendar, item)));
                match answer["@odata.nextLink"].as_str() {
                    Some(next) => answer = self.0.next(next, &READ)?,
                    None => break,
                }
            }
            let time = match is_ahead {
                true => first(times),
                false => times.into_iter().max_by_key(|event| event.start.moment()),
            };
            if time.is_some() {
                return Ok(time);
            }
        }
        Ok(None)
    }

    /// The event `draft` was made into, when the answer that says so got lost.
    fn made_from(&self, calendar: &str, draft: &Draft) -> Option<Event> {
        let (from, to) = around_first(draft.start);
        let events = self.events(calendar, from, to).ok()?;
        events.into_iter().find(|event| {
            event.mine
                && event.title == one_line(&draft.title)
                && (event.start, event.end) == (draft.start, draft.end)
        })
    }
}

/// The whole of a repeating event, as it is by now, and the zone its hours stay in.
struct Whole {
    id: String,
    item: Value,
    event: Event,
    zone_name: String,
    zone: chrono_tz::Tz,
}

impl Whole {
    fn range(&self) -> &Value {
        &self.item["recurrence"]["range"]
    }

    /// The day it is on there.
    fn day(&self, when: When) -> NaiveDate {
        series::clock(when, self.zone).date()
    }

    /// A start and end of it, at the hours its zone has: Graph repeats it by those.
    fn times(&self, body: &mut Value, (start, end): (When, When)) -> Result<()> {
        for (name, when) in [("start", start), ("end", end)] {
            let clock = series::clock(when, self.zone);
            // Graph takes no offset beside the zone: which of the two hours is meant in autumn
            // cannot be said.
            if let When::At(_) = when
                && self.zone.from_local_datetime(&clock).single().is_none()
            {
                return Err(Refused::Rule.into());
            }
            body[name] = json!({
                "dateTime": clock.format("%Y-%m-%dT%H:%M:%S").to_string(),
                "timeZone": self.zone_name,
            });
        }
        body["isAllDay"] = json!(start.is_day());
        Ok(())
    }

    fn is_over_before(&self, day: NaiveDate) -> bool {
        let last = self.range()["endDate"].as_str().map(str::parse);
        self.range()["type"] == "endDate"
            && last.is_some_and(|last: Result<NaiveDate, _>| last.is_ok_and(|last| last < day))
    }

    /// It stops before `day`.
    fn ended_before(&self, day: NaiveDate) -> Result<Value> {
        let mut range = self.kept_range()?;
        let last = day - Days::new(1);
        range["type"] = json!("endDate");
        range["endDate"] = json!(last.to_string());
        if let Some(range) = range.as_object_mut() {
            range.remove("numberOfOccurrences");
        }
        Ok(range)
    }

    /// Its range, with nothing that its kind does not use: Graph refuses that.
    fn kept_range(&self) -> Result<Value> {
        let range = self.range();
        let end = match range["type"].as_str() {
            Some("noEnd") => None,
            Some("endDate") => Some("endDate"),
            Some("numbered") => Some("numberOfOccurrences"),
            _ => return Err(Refused::Rule.into()),
        };
        only(range, &["type", "startDate"], end, &["recurrenceTimeZone"])
    }

    /// Its pattern in the same way, and the days it is on.
    fn pattern(&self) -> Result<(Value, Every)> {
        let pattern = &self.item["recurrence"]["pattern"];
        let number = |name: &str| {
            let number = pattern[name].as_u64();
            number.and_then(|number| u32::try_from(number).ok())
        };
        let (needed, on): (&[&str], Every) = match pattern["type"].as_str() {
            Some("daily") => (&[], Every::Days),
            Some("weekly") => {
                let days = pattern["daysOfWeek"].as_array().into_iter().flatten();
                let days: Option<Vec<Weekday>> = days.map(weekday_named).collect();
                let days = days.ok_or(Refused::Rule)?;
                (&["daysOfWeek", "firstDayOfWeek"], Every::Weeks(days))
            }
            Some("absoluteMonthly") => {
                let day = number("dayOfMonth").ok_or(Refused::Rule)?;
                (&["dayOfMonth"], Every::Months(day))
            }
            Some("absoluteYearly") => {
                let day = number("month").zip(number("dayOfMonth"));
                let (month, day) = day.ok_or(Refused::Rule)?;
                (&["dayOfMonth", "month"], Every::Years(month, day))
            }
            Some("relativeMonthly") => (&["daysOfWeek", "index"], Every::Other),
            Some("relativeYearly") => (&["daysOfWeek", "index", "month"], Every::Other),
            _ => return Err(Refused::Rule.into()),
        };
        let kept = [&["type", "interval"], needed].concat();
        Ok((only(pattern, &kept, None, &[])?, on))
    }

    /// How it repeats, as far as that can be said here.
    fn repeats(&self) -> Repeats {
        let first = self.event.start;
        let written = self.item["recurrence"].to_string();
        let read = self
            .repeat()
            .filter(|_| anew::is_same_day_here(first, self.zone));
        let series = anew::Series::new(read, first, written, Service::Microsoft);
        Repeats::Series(series)
    }

    fn repeat(&self) -> Option<Repeat> {
        let (pattern, days) = self.pattern().ok()?;
        let range = self.kept_range().ok()?;
        let first = self.day(self.event.start);
        let every = u32::try_from(pattern["interval"].as_u64()?).ok()?;
        let place = || match pattern["index"].as_str()? {
            "first" => Some(1),
            "second" => Some(2),
            "third" => Some(3),
            "fourth" => Some(4),
            "last" => Some(LAST_WEEK),
            _ => None,
        };
        // Of several, only the first that comes counts: that is not each of them.
        let one = || {
            let days = pattern["daysOfWeek"].as_array()?;
            let [day] = days.as_slice() else {
                return None;
            };
            Some(weekday_named(day)?.num_days_from_monday() as u8)
        };
        let on = match (pattern["type"].as_str()?, days) {
            (_, Every::Days) => On::Days,
            (_, Every::Weeks(days)) => {
                let days = days.iter().map(|day| day.num_days_from_monday() as u8);
                On::Weeks(days.collect())
            }
            (_, Every::Months(day)) => On::MonthDates([date(u8::try_from(day).ok()?)].into()),
            (_, Every::Years(month, day)) => {
                let is_its = (month, day) == (first.month(), first.day());
                is_its.then_some(On::YearDate)?
            }
            ("relativeMonthly", _) => On::MonthDays {
                weeks: [place()?].into(),
                days: [one()?].into(),
            },
            ("relativeYearly", _) => {
                let its = (week_of(first), weekday(first), u64::from(first.month()));
                let is_its = (place()?, one()?, pattern["month"].as_u64()?) == its;
                is_its.then_some(On::YearDay)?
            }
            _ => return None,
        };
        let ends = match range["type"].as_str()? {
            "endDate" => Ends::On(range["endDate"].as_str()?.parse().ok()?),
            "numbered" => Ends::After(u32::try_from(range["numberOfOccurrences"].as_u64()?).ok()?),
            _ => Ends::Never,
        };
        let week_start = weekday_named(&pattern["firstDayOfWeek"]).unwrap_or(Weekday::Sun);
        anew::read(every, on, ends, week_start)
    }

    /// `repeat` for it, from its time on `day`.
    fn recurrence(&self, repeat: &Repeat, day: NaiveDate) -> Result<Value> {
        let mut recurrence = pattern(repeat, day, day)?;
        recurrence["range"]["recurrenceTimeZone"] = json!(self.zone_name);
        Ok(recurrence)
    }

    /// Its pattern `days` later, for one that has a time on `from`.
    fn pattern_later(&self, from: NaiveDate, days: i64) -> Result<Value> {
        let (mut pattern, on) = self.pattern()?;
        match on.later(from, days)? {
            Every::Weeks(on) => {
                pattern["daysOfWeek"] = on
                    .iter()
                    .map(|day| WEEK[day.num_days_from_monday() as usize])
                    .collect();
            }
            Every::Months(day) => pattern["dayOfMonth"] = json!(day),
            Every::Years(month, day) => {
                pattern["month"] = json!(month);
                pattern["dayOfMonth"] = json!(day);
            }
            Every::Days | Every::Other => {}
        }
        Ok(pattern)
    }
}

/// The fields of `from` named, which are all there but those that `can` be missing.
fn only(from: &Value, needed: &[&str], one_more: Option<&str>, can: &[&str]) -> Result<Value> {
    let mut kept = json!({});
    for name in needed.iter().copied().chain(one_more) {
        if from[name].is_null() {
            return Err(Refused::Rule.into());
        }
        kept[name] = from[name].clone();
    }
    for name in can {
        if from[*name].as_str().is_some_and(|text| !text.is_empty()) {
            kept[*name] = from[*name].clone();
        }
    }
    Ok(kept)
}

/// The 31st is a month's last day for Graph, in the shorter ones too.
fn date(day: u8) -> u8 {
    if day == 31 { LAST_DATE } else { day }
}

/// `draft` with its rule as it is read back once it is written.
fn as_read_back(draft: &Draft) -> Draft {
    let mut draft = draft.clone();
    if let Some(On::MonthDates(dates)) = draft.repeat.as_mut().map(|repeat| &mut repeat.on) {
        *dates = dates.iter().map(|day| date(*day)).collect();
    }
    draft
}

fn weekday_named(name: &Value) -> Option<Weekday> {
    let at = WEEK.iter().position(|day| name == day)?;
    Weekday::try_from(at as u8).ok()
}

/// What comes in place of a series from its time at `cut` on: another one, or one event.
struct New<'a> {
    cut: When,
    wanted: &'a Draft,
    times: (When, When),
    recurrence: Option<Value>,
}

/// Neither its files nor its video call can be given to another event.
fn can_be_copied(whole: &Whole) -> Result<()> {
    match whole.item["isOnlineMeeting"] == true || whole.item["hasAttachments"] == true {
        true => Err(Refused::Extras.into()),
        false => Ok(()),
    }
}

/// Whether `now` repeats as it was asked to, whatever else Graph says beside it.
fn has_recurrence(now: &Value, asked: Option<&Value>) -> bool {
    let now = &now["recurrence"];
    let Some(asked) = asked else {
        return now.is_null();
    };
    ["pattern", "range"].iter().all(|part| {
        let fields = asked[*part].as_object().into_iter().flatten();
        let mut fields = fields.filter(|(name, _)| *name != "recurrenceTimeZone");
        fields.all(|(name, value)| now[*part][name.as_str()] == *value)
    })
}

/// What a new series has as the one it comes from. The rest Graph makes by itself.
const COPIED: [&str; 13] = [
    "subject",
    "body",
    "location",
    "locations",
    "categories",
    "importance",
    "sensitivity",
    "showAs",
    "isReminderOn",
    "reminderMinutesBeforeStart",
    "allowNewTimeProposals",
    "hideAttendees",
    "responseRequested",
];

/// What is read of a series to change it.
fn whole_fields() -> String {
    format!("{FIELDS},recurrence,hasAttachments")
}

impl Microsoft {
    fn read_whole(&self, id: &str) -> Result<Value> {
        let fields = whole_fields();
        self.0
            .ask("GET", &path(id), &[("$select", &fields)], &READ, None)
    }

    fn whole(&self, event: &Event) -> Result<Whole> {
        let id = Times::All.id_of(event)?.to_string();
        let item = self.read_whole(&id)?;
        let known = self.there(&event.calendar, &item)?;
        names_guests(&item)?;
        let range = &item["recurrence"]["range"]["recurrenceTimeZone"];
        let zone_name = [range, &item["originalStartTimeZone"]]
            .into_iter()
            .map(text)
            .find(|name| !name.is_empty())
            .ok_or(Refused::Rule)?;
        let zone = series::zone(&zone_name)?;
        let whole = Whole {
            id,
            item,
            event: known,
            zone_name,
            zone,
        };
        // Its days are counted from there: said in another zone, they would be others.
        let first = whole.range()["startDate"].as_str().unwrap_or_default();
        match first == whole.day(whole.event.start).to_string() {
            true => Ok(whole),
            false => Err(Refused::Rule.into()),
        }
    }

    /// Changes `whole` by `body`, once, and only as it was read. `is_done` says whether a
    /// change whose answer got lost was made.
    fn change_whole(
        &self,
        whole: &Whole,
        body: &Value,
        is_done: impl Fn(&Value) -> bool,
    ) -> Result<()> {
        self.change_as_read(&whole.id, &whole.item, body, is_done)
    }

    /// Asks for a change to the event `id` only while it is the version read as `was`.
    /// `Touched` when it is not anymore.
    fn ask_as_read(
        &self,
        method: &str,
        id: &str,
        was: &Value,
        body: Option<&Value>,
    ) -> Result<Value> {
        let mut headers = READ.to_vec();
        headers.extend(version(was));
        let answer = self.0.ask(method, &path(id), &[], &headers, body);
        answer.map_err(|error| match error.is::<Changed>() {
            true => error.context(Touched),
            false => error,
        })
    }

    fn change_as_read(
        &self,
        id: &str,
        was: &Value,
        body: &Value,
        is_done: impl Fn(&Value) -> bool,
    ) -> Result<()> {
        series::surely(
            was,
            |item| item["@odata.etag"].clone(),
            || self.read_whole(id),
            is_done,
            || self.ask_as_read("PATCH", id, was, Some(body)),
        )
    }

    fn update_one(&self, event: &Event, draft: &Draft) -> Result<Event> {
        let id = Times::This.id_of(event)?;
        twice(|| {
            let now = self.ask_for(id)?;
            let known = self.there(&event.calendar, &now)?;
            let changes = Changes::between(event, draft, &known)?;
            if changes.is_none() {
                return Ok(known);
            }
            if changes.concern_guests() {
                names_guests(&now)?;
            }
            self.can_write(&changes, &now, &known)?;
            let body = changed(&changes, &now);
            let answer = self.ask_as_read("PATCH", id, &now, Some(&body))?;
            let made = self.readable(&event.calendar, &answer)?;
            Ok(match changes.change_guests() {
                true => self.with_kept(made, draft, &answer),
                false => made,
            })
        })
    }

    fn update_series(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        // As the user saw it, or changed elsewhere since.
        let now = self.ask_for(Times::This.id_of(event)?)?;
        let known = self.there(&event.calendar, &now)?;
        if Changes::between(event, draft, &known)?.is_none() {
            return Ok(known);
        }
        if !series::choices(Service::Microsoft, event, Some(draft)).contains(&times) {
            return Err(NotAllowed.into());
        }
        let whole = self.whole(event)?;
        series::same_guests(&known, &whole.event)?;
        let original = event.original.ok_or(Refused::Rule)?;
        let shift = series::shift(event, draft, &known, whole.zone)?;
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
            let changes = Changes::between(&whole.event, &wanted, &whole.event)?;
            self.can_write(&changes, &whole.item, &whole.event)?;
            let mut body = changed(&changes, &whole.item);
            if let Some(shift) = &shift {
                let to = shift.times(whole.event.start)?;
                (wanted.start, wanted.end) = to;
                whole.times(&mut body, to)?;
                if shift.days != 0 {
                    let mut range = whole.kept_range()?;
                    for name in ["startDate", "endDate"] {
                        if !range[name].is_null() {
                            let day = range[name].as_str().and_then(|day| day.parse().ok());
                            let day: NaiveDate = day.ok_or(Refused::Rule)?;
                            range[name] = json!((day + Duration::days(shift.days)).to_string());
                        }
                    }
                    let pattern = whole.pattern_later(whole.day(original), shift.days)?;
                    body["recurrence"] = json!({"pattern": pattern, "range": range});
                }
            }
            self.change_whole(&whole, &body, |now| {
                let now = self.there(&event.calendar, now);
                now.is_ok_and(|now| series::has_all(&whole.event, &wanted, &now))
            })?;
        } else {
            let new = self.following(&whole, original, &wanted, shift.as_ref())?;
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
            free: draft.free,
            marked_private: draft.marked_private,
            ..known
        })
    }

    /// The series that goes on as `whole` does from its time at `cut` on.
    fn following<'a>(
        &self,
        whole: &Whole,
        cut: When,
        wanted: &'a Draft,
        shift: Option<&Shift>,
    ) -> Result<New<'a>> {
        can_be_copied(whole)?;
        let cut_day = whole.day(cut);
        let old = (whole.event.start, whole.event.end);
        let unmoved = Shift::between(old, old, whole.zone)?;
        let shift = shift.unwrap_or(&unmoved);
        let to = shift.times(cut)?;
        let mut range = whole.kept_range()?;
        range["startDate"] = json!(whole.day(to.0).to_string());
        if let Some(day) = range["endDate"].as_str() {
            let day: NaiveDate = day.parse().map_err(|_| Refused::Rule)?;
            range["endDate"] = json!((day + Duration::days(shift.days)).to_string());
        }
        if let Some(count) = range["numberOfOccurrences"].as_u64() {
            let (pattern, on) = whole.pattern()?;
            let every = pattern["interval"].as_u64().unwrap_or(1) as u32;
            // Graph's weeks start on Sunday unless it says otherwise.
            let week_start = weekday_named(&pattern["firstDayOfWeek"]).unwrap_or(Weekday::Sun);
            let before = on.before(whole.day(old.0), cut_day, every, week_start)?;
            let left = count.checked_sub(before.into()).filter(|left| *left > 0);
            range["numberOfOccurrences"] = json!(left.ok_or(Refused::Rule)?);
        }
        let pattern = whole.pattern_later(cut_day, shift.days)?;
        Ok(New {
            cut,
            wanted,
            times: to,
            recurrence: Some(json!({"pattern": pattern, "range": range})),
        })
    }

    /// Makes what comes in place of `whole` from one of its times on, and ends it before that.
    fn split(&self, event: &Event, whole: &Whole, new: New) -> Result<()> {
        can_be_copied(whole)?;
        let New {
            cut,
            wanted,
            times: to,
            recurrence,
        } = new;
        let ended = whole.ended_before(whole.day(cut))?;
        // As it is written, not as text: what is not changed stays as it is.
        let fields = COPIED.join(",");
        let as_written = self
            .0
            .get(&path(&whole.id), &[("$select", fields.as_str())])?;
        let mut body = json!({});
        for name in COPIED {
            if !as_written[name].is_null() {
                body[name] = as_written[name].clone();
            }
        }
        let changes = Changes::between(&whole.event, wanted, &whole.event)?;
        self.can_write(&changes, &whole.item, &whole.event)?;
        if changes.place.is_some()
            && let Some(body) = body.as_object_mut()
        {
            body.remove("locations");
        }
        let changed = changed(&changes, &whole.item);
        for (name, value) in changed.as_object().into_iter().flatten() {
            body[name.as_str()] = value.clone();
        }
        let everyone = changes.invite(
            &whole.item["attendees"],
            |known| text(&known["emailAddress"]["address"]),
            |known, optional| known["type"] = json!(kind(optional)),
            guest,
        );
        let everyone = everyone
            .iter()
            .map(|guest| json!({"emailAddress": guest["emailAddress"], "type": guest["type"]}));
        body["attendees"] = everyone.collect();
        whole.times(&mut body, to)?;
        let is_series = recurrence.is_some();
        if let Some(recurrence) = recurrence {
            body["recurrence"] = recurrence;
        }
        body["transactionId"] = json!(Draft::new_key());
        let made = twice(|| {
            self.0.ask(
                "POST",
                &format!("/calendars/{}/events", segment(&event.calendar)),
                &[],
                &READ,
                Some(&body),
            )
        });
        let made = match made {
            // Whether it was made is looked at: by its first time, in a series of its own.
            Err(error) if error.is::<Unsure>() || error.is::<Changed>() => self
                .new_event(event, wanted, to, is_series)
                .ok_or(Unsure.into()),
            Err(error) => Err(error),
            Ok(made) => made["id"]
                .as_str()
                .map(String::from)
                .ok_or_else(|| Unsure.into()),
        };
        series::split(
            made,
            !wanted.guests.is_empty() || !whole.event.guests.is_empty(),
            || self.end_with(whole, &ended),
            |new| deleted(twice(|| self.0.ask("DELETE", &path(new), &[], &[], None))).map(drop),
        )
        .map(drop)
    }

    /// The series other than `event`'s, or the event that is there once, first at these
    /// `times`.
    fn new_event(
        &self,
        event: &Event,
        wanted: &Draft,
        times: (When, When),
        is_series: bool,
    ) -> Option<String> {
        let (from, to) = around_first(times.0);
        let events = self.events(&event.calendar, from, to).ok()?;
        let mut new = events.into_iter().filter(|found| {
            found.mine
                && found.series != event.series
                && found.series.is_some() == is_series
                && (!is_series || found.original == Some(times.0))
                && (found.start, found.end) == times
                && found.title == one_line(&wanted.title)
        });
        // Two would be one too many to know which.
        let first = new.next()?;
        let id = first.series.unwrap_or(first.id);
        new.next().is_none().then_some(id)
    }

    /// Changes how `event` repeats, with all else that `draft` changes.
    fn update_repeat(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        if event.series.is_none() {
            return self.repeat_from_now(event, draft);
        }
        let now = self.ask_for(Times::This.id_of(event)?)?;
        let known = self.there(&event.calendar, &now)?;
        if !series::choices(Service::Microsoft, event, Some(draft)).contains(&times) {
            return Err(NotAllowed.into());
        }
        let whole = self.whole(event)?;
        series::same_guests(&known, &whole.event)?;
        let repeats = whole.repeats();
        // Another rule than the user saw: it can be the one they asked for, made already.
        let read_back = (draft.was.as_ref() != Some(&repeats)).then(|| as_read_back(draft));
        let plan = anew::plan(
            (event, read_back.as_ref().unwrap_or(draft), times),
            (&known, &whole.event),
            &repeats,
            whole.zone,
            Service::Microsoft,
        )?;
        if plan.anew == Anew::Done {
            return Ok(known);
        }
        let alone = self.changed_alone(event)?;
        let is_all = event.original == Some(whole.event.start);
        let meant = if is_all { Times::All } else { times };
        series::agrees(series::lost(alone.as_deref(), event, draft, meant), draft)?;
        let mut wanted = series::for_whole(event, draft, &whole.event);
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
            series,
            ..known.clone()
        };
        let day = whole.day(plan.times.0);
        let recurrence_of = |repeat: &Repeat| whole.recurrence(repeat, day);
        match &plan.anew {
            Anew::Done => Ok(known),
            Anew::EndsBefore(cut) => {
                let after = match cut {
                    When::At(_) => whole.day(*cut) + Days::new(1),
                    When::Day(day) => *day,
                };
                if !whole.is_over_before(after) {
                    self.end_with(&whole, &whole.ended_before(after)?)?;
                }
                Ok(known)
            }
            Anew::Whole(repeat) => {
                (wanted.start, wanted.end) = plan.times;
                let changes = Changes::between(&whole.event, &wanted, &whole.event)?;
                self.can_write(&changes, &whole.item, &whole.event)?;
                let mut body = changed(&changes, &whole.item);
                if changes.times.is_some() {
                    whole.times(&mut body, plan.times)?;
                }
                let recurrence = repeat.as_ref().map(recurrence_of).transpose()?;
                body["recurrence"] = json!(recurrence);
                self.change_whole(&whole, &body, |now| {
                    let known = self.there(&event.calendar, now);
                    has_recurrence(now, recurrence.as_ref())
                        && known.is_ok_and(|now| series::has_all(&whole.event, &wanted, &now))
                })?;
                if repeat.is_none() {
                    return Ok(Event {
                        id: whole.id.clone(),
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
                let new = New {
                    cut: event.original.ok_or(Refused::Rule)?,
                    wanted: &wanted,
                    times: plan.times,
                    recurrence: repeat.as_ref().map(recurrence_of).transpose()?,
                };
                self.split(event, &whole, new)?;
                let series = event.series.clone().filter(|_| repeat.is_some());
                Ok(written(series, plan.times))
            }
        }
    }

    /// An event that is there once repeats from now on: the same one, for its guests too.
    fn repeat_from_now(&self, event: &Event, draft: &Draft) -> Result<Event> {
        let draft = &from_its_first(draft, Service::Microsoft)?;
        let repeat = draft.repeat.as_ref().ok_or(NotAllowed)?;
        // Its days are chosen here: it stays at its hour here all year.
        let (start, end, day) = repeating_times(draft);
        let recurrence = pattern(repeat, draft.start.moment().date_naive(), day)?;
        let id = Times::This.id_of(event)?.to_string();
        let now = self.read_whole(&id)?;
        let known = self.there(&event.calendar, &now)?;
        let is_done = |now: &Value| {
            let known = self.there(&event.calendar, now);
            has_recurrence(now, Some(&recurrence))
                && known.is_ok_and(|known| series::has_all(event, draft, &known))
        };
        if !is_done(&now) {
            let is_single = now["recurrence"].is_null() && known.series.is_none();
            if !is_single || draft.was != Some(Repeats::Once) {
                return Err(Changed.into());
            }
            names_guests(&now)?;
            knows_who_hears(event, &draft.guests, &known.guests)?;
            let changes = Changes::between(event, draft, &known)?;
            self.can_write(&changes, &now, &known)?;
            let mut body = changed(&changes, &now);
            body["isAllDay"] = json!(draft.start.is_day());
            body["start"] = start;
            body["end"] = end;
            body["recurrence"] = recurrence.clone();
            self.change_as_read(&id, &now, &body, is_done)?;
        }
        let first = self.first_of(&event.calendar, &id, draft.start);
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
            series: Some(id),
            ..known
        }))
    }

    fn end_with(&self, whole: &Whole, ended: &Value) -> Result<()> {
        let (pattern, _) = whole.pattern()?;
        let body = json!({"recurrence": {"pattern": pattern, "range": ended}});
        self.change_whole(whole, &body, |now| {
            let range = &now["recurrence"]["range"];
            range["type"] == "endDate" && range["endDate"] == ended["endDate"]
        })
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
        let day = whole.day(cut);
        if !whole.is_over_before(day) {
            self.end_with(&whole, &whole.ended_before(day)?)?;
        }
        Ok(true)
    }
}

/// What Graph says of one person: their times, or only a letter for each quarter of an hour,
/// as another organization gives them.
fn seen(person: &Value, asked: Span) -> Seen {
    let error = &person["error"];
    if error.is_object() {
        let code = text(&error["responseCode"]).to_ascii_lowercase();
        let passes = ["timeout", "busy", "transient", "internal"];
        return match passes.iter().any(|word| code.contains(word)) {
            true => Seen::Unread,
            false => Seen::Hidden,
        };
    }
    let is_free = |item: &&Value| {
        let status = text(&item["status"]);
        ["free", "workingElsewhere"]
            .iter()
            .any(|free| status.eq_ignore_ascii_case(free))
    };
    let items = person["scheduleItems"].as_array();
    let items = items.map_or(&[][..], Vec::as_slice);
    if !items.is_empty() {
        let moment = |value: &Value| match when(value, false)? {
            When::At(at) => Some(at),
            When::Day(_) => None,
        };
        let time = |item: &Value| moment(&item["start"]).zip(moment(&item["end"]));
        let taken = items.iter().filter(|item| !is_free(item));
        return Seen::of(taken.map(time), asked);
    }
    let letters = text(&person["availabilityView"]);
    let step = Duration::minutes(LETTER);
    if step * (letters.len() as i32) < asked.1 - asked.0 {
        return Seen::Unread;
    }
    let times = letters.chars().enumerate().filter_map(|(i, letter)| {
        let from = asked.0 + step * (i as i32);
        match letter {
            // Working elsewhere is not away.
            '0' | '4' => None,
            '1'..='3' => Some(Some((from, from + step))),
            _ => Some(None),
        }
    });
    Seen::of(times, asked)
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The `UID` an invitation's email carries, from Graph's `iCalUId`. Exchange names each time
/// of a repeating event otherwise, by its day inside the id ([MS-OXOCAL] 2.2.1.27: 16 bytes
/// that say what it is, the day in 4, then 16 more and the length of the rest): the series
/// has none there. One made elsewhere has its own `UID` whole at the end.
fn uid(known: &str) -> String {
    const EXCHANGE: &str = "040000008200E00074C5B7101A82E008";
    const FOREIGN: &[u8] = b"vCal-Uid\x01\0\0\0";
    let is_hex = known.len().is_multiple_of(2) && known.bytes().all(|b| b.is_ascii_hexdigit());
    if !is_hex || known.len() < 80 || !known[..32].eq_ignore_ascii_case(EXCHANGE) {
        return known.to_string();
    }
    let data: Vec<u8> = (80..known.len())
        .step_by(2)
        .filter_map(|at| u8::from_str_radix(&known[at..at + 2], 16).ok())
        .collect();
    let foreign = data
        .strip_prefix(FOREIGN)
        .and_then(|uid| std::str::from_utf8(uid).ok())
        .map(|uid| uid.trim_end_matches('\0'))
        .filter(|uid| !uid.is_empty());
    match foreign {
        Some(uid) => uid.to_string(),
        None => format!("{}00000000{}", &known[..32], &known[40..]),
    }
}

fn path(id: &str) -> String {
    format!("/events/{}", segment(id))
}

/// The start and end of `draft` for Graph, and the day it starts on in the zone they are said
/// in: that is where its pattern counts from.
fn repeating_times(draft: &Draft) -> (Value, Value, NaiveDate) {
    let zone = here();
    // Only what repeats has to stay at its hour when the clocks change.
    let zone_of_hours = zone.filter(|_| draft.repeat.is_some());
    let start = time(draft.start, zone, zone_of_hours);
    let day = start["dateTime"].as_str().and_then(|at| at.get(..10));
    let day = day.and_then(|day| day.parse::<NaiveDate>().ok());
    let day = day.unwrap_or_else(|| draft.start.moment().date_naive());
    (start, time(draft.end, zone, zone_of_hours), day)
}

/// A new event, as Graph takes it.
fn made(draft: &Draft) -> Result<Value> {
    let (start, end, day) = repeating_times(draft);
    let mut body = json!({
        // Graph makes one event for one `transactionId`, however often it is asked.
        "transactionId": draft.key,
        "subject": draft.title,
        "location": {"displayName": draft.place},
        "body": {"contentType": "text", "content": draft.notes},
        "isAllDay": draft.start.is_day(),
        "start": start,
        "end": end,
        "attendees": draft.guests.iter().map(guest).collect::<Vec<_>>(),
    });
    remind(&mut body, draft.reminder);
    if draft.free {
        body["showAs"] = json!(show_as(true));
    }
    if draft.marked_private {
        body["sensitivity"] = json!(sensitivity(true));
    }
    if let Some(repeat) = &draft.repeat {
        let here = draft.start.moment().date_naive();
        body["recurrence"] = pattern(repeat, here, day)?;
    }
    if draft.video {
        body["isOnlineMeeting"] = json!(true);
    }
    Ok(body)
}

/// Only what changes, in the event as it is `now`: a `location` sent takes the place of every
/// one there, and `attendees` of the rooms too.
fn changed(changes: &Changes, now: &Value) -> Value {
    let mut body = json!({});
    if let Some(title) = changes.title {
        body["subject"] = json!(title);
    }
    if let Some((start, end)) = changes.times {
        let zone = here();
        body["isAllDay"] = json!(start.is_day());
        body["start"] = time(start, zone, None);
        body["end"] = time(end, zone, None);
    }
    if let Some(place) = changes.place {
        body["location"] = json!({"displayName": place});
    }
    if let Some(notes) = changes.notes {
        body["body"] = json!({"contentType": "text", "content": notes});
    }
    if let Some(reminder) = changes.reminder {
        remind(&mut body, reminder);
    }
    if let Some(free) = changes.free {
        body["showAs"] = json!(show_as(free));
    }
    if let Some(marked) = changes.marked_private {
        body["sensitivity"] = json!(sensitivity(marked));
    }
    if changes.change_guests() {
        body["attendees"] = json!(changes.invite(
            &now["attendees"],
            |known| text(&known["emailAddress"]["address"]),
            |known, optional| known["type"] = json!(kind(optional)),
            guest,
        ));
    }
    body
}

fn show_as(free: bool) -> &'static str {
    if free { "free" } else { "busy" }
}

fn sensitivity(marked_private: bool) -> &'static str {
    if marked_private { "private" } else { "normal" }
}

fn remind(body: &mut Value, reminder: Option<u32>) {
    body["isReminderOn"] = json!(reminder.is_some());
    if let Some(minutes) = reminder {
        body["reminderMinutesBeforeStart"] = json!(minutes);
    }
}

fn kind(optional: bool) -> &'static str {
    if optional { "optional" } else { "required" }
}

fn guest(guest: &Guest) -> Value {
    json!({
        "emailAddress": {"address": guest.email, "name": guest.name},
        "type": kind(guest.optional),
    })
}

impl Provider for Microsoft {
    /// Only for a work or school account: a personal one is refused, and sees nobody.
    fn busy(&self, people: &[String], from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Seen>> {
        let time = |at: DateTime<Utc>| {
            json!({
                "dateTime": at.format("%Y-%m-%dT%H:%M:%S").to_string(),
                "timeZone": "UTC",
            })
        };
        by_groups(people, MOST_ASKED, |people| {
            let body = json!({
                "schedules": people,
                "startTime": time(from),
                "endTime": time(to),
                "availabilityViewInterval": LETTER,
            });
            let answer = match self.0.read("/calendar/getSchedule", &READ, &body) {
                Err(error) if is_no(&error) => return Ok(vec![Seen::Hidden; people.len()]),
                answer => answer?,
            };
            let said = answer["value"].as_array();
            let one = |email: &String| {
                let mut said = said.into_iter().flatten();
                let person = said.find(|p| same_address(&text(&p["scheduleId"]), email));
                person.map_or(Seen::Unread, |person| seen(person, (from, to)))
            };
            Ok(people.iter().map(one).collect())
        })
    }

    fn create_calendar(&self, name: &str) -> Result<Calendar> {
        let body = json!({"name": name});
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
        let mut items: Vec<Value> = Vec::new();
        let mut answer = self.0.get("/calendars", &[("$top", "100")])?;
        let mut pages = 1;
        loop {
            items.extend(answer["value"].as_array().into_iter().flatten().cloned());
            match answer["@odata.nextLink"].as_str() {
                Some(_) if pages >= MAX_PAGES => return Err(self.0.too_long()),
                Some(next) => answer = self.0.next(next, &[])?,
                None => break,
            }
            pages += 1;
        }
        // The user can own them under another address than they sign in by: the one their
        // default calendar has.
        let default = items.iter().find(|item| item["isDefaultCalendar"] == true);
        let user = default.map(|item| text(&item["owner"]["address"]));
        let calendars = items.iter().filter_map(|item| {
            let id = item["id"].as_str()?;
            let video = item["defaultOnlineMeetingProvider"]
                .as_str()
                .is_some_and(|provider| provider != "unknown");
            // A colleague's, shared with the user, is among their calendars.
            let owner = text(&item["owner"]["address"]);
            let primary = item["isDefaultCalendar"] == true;
            let own = primary
                || owner.is_empty()
                || same_address(&owner, &self.0.email)
                || user.as_ref().is_some_and(|user| same_address(&owner, user));
            Some(Calendar {
                id: id.to_string(),
                account: self.0.account.clone(),
                name: line(&item["name"]),
                color: item["hexColor"]
                    .as_str()
                    .and_then(color)
                    .or_else(|| item["color"].as_str().and_then(named)),
                writable: item["canEdit"] == true,
                keeps_private: own || item["canViewPrivateItems"] == true,
                keeps_free: true,
                primary,
                shown: true,
                video,
                own,
                answers: own,
                invites: true,
                // Graph does not say what Outlook gives new events.
                reminds: Reminds::Unsaid,
                // An invitation is the user's own copy, and so is its reminder.
                own_reminders: own,
                // Holidays and birthdays are Outlook's to fill, removable or not.
                deletable: !primary
                    && own
                    && item["canEdit"] == true
                    && item["isRemovable"] == true
                    && item["isSharedWithMe"] != true,
            })
        });
        Ok(calendars.collect())
    }

    fn events(&self, calendar: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Event>> {
        let mut answer = self.0.ask(
            "GET",
            &format!("/calendars/{}/calendarView", segment(calendar)),
            &[
                ("startDateTime", &stamp(from)),
                ("endDateTime", &stamp(to)),
                ("$select", FIELDS),
                ("$top", "250"),
            ],
            &READ,
            None,
        )?;
        let mut events = Vec::new();
        for _ in 0..MAX_PAGES {
            events.extend(
                answer["value"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| self.read(calendar, item)),
            );
            match answer["@odata.nextLink"].as_str() {
                Some(next) => answer = self.0.next(next, &READ)?,
                None => return Ok(events),
            }
        }
        Err(self.0.too_long())
    }

    /// Graph has no `$search` for events, and its search API only knows the main calendar of
    /// a work account: events are filtered by their title, at any time.
    fn search(&self, calendar: &str, asked: &Asked) -> Result<Found> {
        let words = asked.words.typed().split_whitespace();
        let has = words.map(|word| format!("contains(subject,'{}')", word.replace('\'', "''")));
        let filter = has.collect::<Vec<_>>().join(" and ");
        let mut found = Found::default();
        found.limits.titles_only = true;
        let mut series: Vec<Event> = Vec::new();
        let mut answer = self.0.ask(
            "GET",
            &format!("/calendars/{}/events", segment(calendar)),
            &[("$filter", &filter), ("$select", FIELDS), ("$top", "100")],
            &READ,
            None,
        )?;
        for turn in 0.. {
            for item in answer["value"].as_array().into_iter().flatten() {
                let Some(event) = self.read(calendar, item) else {
                    continue;
                };
                if !asked.words.find(&event) {
                    continue;
                }
                match item["type"] == "seriesMaster" {
                    true => series.push(event),
                    false => found.events.push(event),
                }
            }
            match answer["@odata.nextLink"].as_str() {
                Some(_) if turn + 1 >= MAX_PAGES || !(asked.wanted)() => {
                    found.limits.more = true;
                    break;
                }
                Some(next) => answer = self.0.next(next, &READ)?,
                None => break,
            }
        }
        found.limits.more |= series.len() > MOST_SERIES;
        for whole in series.iter().take(MOST_SERIES) {
            let next = self.next_of(whole, asked.now, asked.wanted)?;
            found.events.extend(next);
        }
        Ok(found)
    }

    fn create(&self, calendar: &str, draft: &Draft) -> Result<Event> {
        if draft.color.is_some() {
            return colors::made(draft, |draft| self.create(calendar, draft));
        }
        let draft = &from_its_first(draft, Service::Microsoft)?;
        let body = made(draft)?;
        let made = twice(|| {
            self.0.ask(
                "POST",
                &format!("/calendars/{}/events", segment(calendar)),
                &[],
                &READ,
                Some(&body),
            )
        });
        let answer = match made {
            // Asked for again, or not answered twice: whether it was made is looked at. Told
            // that it was not, the user would make it once more, and invite everyone again.
            Err(error) if error.is::<Unsure>() || error.is::<Changed>() => {
                let found = self.made_from(calendar, draft).ok_or(Unsure)?;
                return Ok(Event {
                    guests: draft.guests.clone(),
                    ..found
                });
            }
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
        if event.series.is_none() {
            return Ok(Repeats::Once);
        }
        match self.whole(event) {
            Ok(whole) => Ok(whole.repeats()),
            // Its zone or its first day is not understood: it is kept as it is.
            Err(error) if error.is::<Refused>() => {
                let first = event.original.unwrap_or(event.start);
                let kept = anew::Series::new(None, first, String::new(), Service::Microsoft);
                Ok(Repeats::Series(kept))
            }
            Err(error) => Err(error),
        }
    }

    fn update(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        if event.color.is_some() || draft.color.is_some() {
            return colors::updated(event, draft, |event, draft| {
                self.update(event, draft, times)
            });
        }
        as_it_is_by_now(|| {
            if draft.was.is_some() {
                return self.update_repeat(event, draft, times);
            }
            match times != Times::This && event.series.is_some() {
                true => self.update_series(event, draft, times),
                false => self.update_one(event, draft),
            }
        })
    }

    fn changed_alone(&self, event: &Event) -> Result<Option<Vec<When>>> {
        let answer = self.0.ask(
            "GET",
            &path(Times::All.id_of(event)?),
            // With a `$select` beside it, a personal account leaves out when each was.
            &[("$expand", "exceptionOccurrences")],
            &READ,
            None,
        )?;
        let unreadable = || anyhow!("Microsoft's answer was not readable");
        let day = answer["isAllDay"] == true;
        let moved = answer["exceptionOccurrences"].as_array().into_iter();
        let moved = moved.flatten().map(|item| {
            let at = item["originalStart"].as_str()?;
            let at = DateTime::parse_from_rfc3339(at).ok()?.to_utc();
            Some(match day {
                true => When::Day(day_of(at, &text(&item["originalStartTimeZone"]))),
                false => When::At(at),
            })
        });
        // "OID.<the series>.2026-12-24"
        let gone = answer["cancelledOccurrences"].as_array().into_iter();
        let gone = gone.flatten().map(|id| {
            let day = id.as_str()?.rsplit('.').next()?.parse().ok()?;
            Some(When::Day(day))
        });
        let alone: Option<Vec<When>> = moved.chain(gone).collect();
        alone.map(Some).ok_or_else(unreadable)
    }

    fn delete(&self, event: &Event, times: Times) -> Result<()> {
        as_it_is_by_now(|| {
            if times == Times::Following && event.series.is_some() && self.ends_series(event)? {
                return Ok(());
            }
            let id = times.id_of(event)?;
            deleted(twice(|| {
                let mut now = Value::Null;
                if event.mine {
                    now = self.ask_for(id)?;
                    let known = self.there(&event.calendar, &now)?;
                    names_guests(&now)?;
                    knows_who_loses(event, &known.guests, times)?;
                }
                self.ask_as_read("DELETE", id, &now, None)
            }))
        })
    }

    fn answer(&self, event: &Event, answer: Answer, times: Times) -> Result<()> {
        let action = match answer {
            Answer::Yes => "accept",
            Answer::Maybe => "tentativelyAccept",
            Answer::No => "decline",
            Answer::Waiting => return Err(NotAllowed.into()),
        };
        let id = times.id_of(event)?;
        let told = self.0.ask(
            "POST",
            &format!("{}/{action}", path(id)),
            &[],
            &[],
            Some(&json!({"sendResponse": true})),
        );
        match told {
            // Asked twice, the organizer would hear it twice: whether they did is read.
            Err(error) if error.is::<Unsure>() => {
                let now = self.ask_for(id).ok();
                let known = now.and_then(|now| self.read(&event.calendar, &now));
                match known.is_some_and(|known| known.answer == Some(answer)) {
                    true => Ok(()),
                    false => Err(error),
                }
            }
            told => told.map(drop),
        }
    }

    fn notes_are_text(&self, event: &Event) -> Result<bool> {
        let id = Times::This.id_of(event)?;
        let now = self.ask_for(id)?;
        let known = self.there(&event.calendar, &now)?;
        Ok(known.notes.trim() == event.notes.trim()
            && now["isOnlineMeeting"] != true
            && known.notes.chars().count() < MOST_NOTES
            && self.is_text(&path(id), &known.notes)?)
    }

    fn ways(&self, event: &Event) -> Result<super::moving::Ways> {
        self.ways_of(event)
    }

    fn copy(&self, _: &Event, calendar: &str, draft: &Draft) -> Result<Event> {
        colors::made(draft, |draft| self.copied(calendar, draft))
    }
}

/// Beside `Changed`: the event was not the version just read anymore. Nothing says that what
/// the user changed was changed elsewhere.
#[derive(Debug)]
struct Touched;

impl std::fmt::Display for Touched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Changed.fmt(f)
    }
}

/// Outlook touches an event by itself about a second after it was written. All of `change`
/// is done again then, twice at most: it reads all that it is decided on, and refuses by
/// itself what is no longer as the user saw it.
fn as_it_is_by_now<T>(change: impl Fn() -> Result<T>) -> Result<T> {
    for _ in 0..2 {
        match change() {
            Err(error) if error.is::<Touched>() => {}
            answer => return answer,
        }
    }
    change()
}

/// Changed only while it is the version just read.
fn version(now: &Value) -> Vec<(&str, &str)> {
    let etag = now["@odata.etag"].as_str();
    etag.map(|etag| ("If-Match", etag)).into_iter().collect()
}

/// Without them in the answer, nobody knows who would hear of a change.
fn names_guests(now: &Value) -> Result<()> {
    match now["attendees"].is_array() {
        true => Ok(()),
        false => Err(anyhow!("Microsoft did not say who is invited")),
    }
}

/// Graph's time, asked for in UTC. An all-day event's is midnight of its day.
fn when(value: &Value, day: bool) -> Option<When> {
    let text = value["dateTime"].as_str()?;
    if day {
        return NaiveDate::parse_from_str(text.get(..10)?, "%Y-%m-%d")
            .ok()
            .map(When::Day);
    }
    NaiveDateTime::parse_from_str(text.trim_end_matches('Z'), "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(|at| When::At(at.and_utc()))
}

/// The day that starts at `midnight` in `zone`, as Graph says a day of a series: in UTC, where
/// it is still the day before anywhere east of it. Half a day later, it is that day in every
/// zone but those more than twelve hours ahead.
fn day_of(midnight: DateTime<Utc>, zone: &str) -> NaiveDate {
    const FAR_EAST: [&str; 14] = [
        "New Zealand Standard Time",
        "Chatham Islands Standard Time",
        "Tonga Standard Time",
        "Samoa Standard Time",
        "Line Islands Standard Time",
        "UTC+13",
        "Pacific/Auckland",
        "Antarctica/McMurdo",
        "Pacific/Chatham",
        "Pacific/Tongatapu",
        "Pacific/Apia",
        "Pacific/Fakaofo",
        "Pacific/Kanton",
        "Pacific/Kiritimati",
    ];
    let hours = if FAR_EAST.contains(&zone) { 14 } else { 12 };
    (midnight + Duration::hours(hours)).date_naive()
}

/// The time zone here, by the name Graph takes it by.
fn here() -> Option<&'static str> {
    known_zone().and_then(|zone| zones::windows(&zone))
}

/// `when` for Graph: a day in the zone here, `days`, and a moment in UTC, or as the hour it is
/// here when it has to stay at it (`hours`, this computer's zone). Without a zone known, all
/// is in UTC. The hour that comes twice in autumn has to be said in UTC too, as Graph takes
/// no offset beside the zone.
fn time(when: When, days: Option<&str>, hours: Option<&str>) -> Value {
    const HOUR: &str = "%Y-%m-%dT%H:%M:%S";
    let (text, zone) = match when {
        When::Day(day) => (format!("{day}T00:00:00"), days),
        When::At(at) => {
            let here = at.with_timezone(&Local).naive_local();
            let is_one = Local.from_local_datetime(&here).single().is_some();
            match hours.filter(|_| is_one) {
                Some(zone) => (here.format(HOUR).to_string(), Some(zone)),
                None => (at.format(HOUR).to_string(), None),
            }
        }
    };
    json!({"dateTime": text, "timeZone": zone.unwrap_or("UTC")})
}

fn answer(response: &Value) -> Answer {
    match response.as_str() {
        Some("accepted" | "organizer") => Answer::Yes,
        Some("tentativelyAccepted") => Answer::Maybe,
        Some("declined") => Answer::No,
        _ => Answer::Waiting,
    }
}

fn person(value: &Value) -> Guest {
    let (email, name) = (
        line(&value["emailAddress"]["address"]),
        line(&value["emailAddress"]["name"]),
    );
    Guest {
        unreached: false,
        name: if name.eq_ignore_ascii_case(&email) {
            String::new()
        } else {
            name
        },
        email,
        answer: answer(&value["status"]["response"]),
        optional: value["type"] == "optional",
    }
}

const WEEK: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

/// `repeat` as Graph's pattern, for an event first on `here`. That day is `day` in the zone
/// Graph is told: another one only where the zone here has no name and all is said in UTC.
fn pattern(repeat: &Repeat, here: NaiveDate, day: NaiveDate) -> Result<Value> {
    const WEEKS: [&str; 5] = ["first", "second", "third", "fourth", "last"];
    let off = (day - here).num_days();
    // Weeks can be said a day off; the third Tuesday of a month cannot.
    if off != 0 && !matches!(repeat.on, On::Days | On::Weeks(_)) {
        return Err(NotAllowed.into());
    }
    let named = |day: u8| WEEK[(i64::from(day) + off).rem_euclid(7) as usize];
    let week = |week: u8| WEEKS[usize::from(week - 1).min(4)];
    let mut pattern = match &repeat.on {
        On::Days => json!({"type": "daily"}),
        On::Weeks(days) => json!({
            "type": "weekly",
            "daysOfWeek": days.iter().map(|day| named(*day)).collect::<Vec<_>>(),
            "firstDayOfWeek": named(repeat.week_start.num_days_from_monday() as u8),
        }),
        // It takes a month's last day for the 31st where there is none.
        On::MonthDates(dates) => json!({
            "type": "absoluteMonthly",
            "dayOfMonth": dates.first().map(|date| (*date).min(31)),
        }),
        On::MonthDays { weeks, days } => json!({
            "type": "relativeMonthly",
            "daysOfWeek": days.iter().map(|day| named(*day)).collect::<Vec<_>>(),
            "index": weeks.first().map(|nth| week(*nth)),
        }),
        On::YearDate => json!({
            "type": "absoluteYearly",
            "dayOfMonth": day.day(),
            "month": day.month(),
        }),
        On::YearDay => json!({
            "type": "relativeYearly",
            "daysOfWeek": [named(weekday(day))],
            "index": week(week_of(day)),
            "month": day.month(),
        }),
    };
    pattern["interval"] = json!(repeat.every);
    let mut range = json!({"type": "noEnd", "startDate": day.to_string()});
    match repeat.ends {
        Ends::Never => {}
        Ends::On(last) => {
            range["type"] = json!("endDate");
            range["endDate"] = json!((last + chrono::Duration::days(off)).to_string());
        }
        Ends::After(times) => {
            range["type"] = json!("numbered");
            range["numberOfOccurrences"] = json!(times);
        }
    }
    Ok(json!({"pattern": pattern, "range": range}))
}

/// Outlook's named colours, for a calendar without one of its own.
fn named(color: &str) -> Option<u32> {
    Some(match color {
        "lightBlue" => 0x3b82f6,
        "lightGreen" => 0x3fa65a,
        "lightOrange" => 0xe08a2e,
        "lightGray" => 0x8a8f98,
        "lightYellow" => 0xcaa21b,
        "lightTeal" => 0x2a9d8f,
        "lightPink" => 0xd6619b,
        "lightBrown" => 0xa0714f,
        "lightRed" => 0xd9534f,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::api::for_tests;
    use crate::calendar::busy::tests::{asked as asked_span, at};
    use crate::calendar::search::Words;
    use crate::fetching::serve::{Reply, Server};
    use std::sync::{Arc, Mutex};

    fn microsoft() -> Microsoft {
        Microsoft(for_tests(Service::Microsoft))
    }

    fn invited() -> Value {
        json!({
            "@odata.etag": "W/\"7\"",
            "id": "AAMk/1=",
            "originalStart": "2026-12-22T09:00:00Z",
            "iCalUId": "0400",
            "subject": "Budget",
            "start": {"dateTime": "2026-12-22T09:00:00.0000000", "timeZone": "UTC"},
            "end": {"dateTime": "2026-12-22T09:30:00.0000000", "timeZone": "UTC"},
            "isAllDay": false,
            "isOrganizer": false,
            "organizer": {"emailAddress": {"name": "Leo", "address": "leo@example.com"}},
            "attendees": [
                {"type": "required", "status": {"response": "none"},
                 "emailAddress": {"name": "Ana", "address": "Ana@example.com"}},
                {"type": "optional", "status": {"response": "declined"},
                 "emailAddress": {"name": "zoe@example.com", "address": "zoe@example.com"}},
                {"type": "resource", "emailAddress": {"name": "Room", "address": "room@example.com"}},
            ],
            "location": {"displayName": "Room 4"},
            "body": {"contentType": "text", "content": "Numbers\r\nfirst"},
            "onlineMeeting": {"joinUrl": "https://teams.microsoft.com/l/1"},
            "responseStatus": {"response": "tentativelyAccepted"},
            "showAs": "tentative",
        })
    }

    #[test]
    fn an_invitation_is_read_with_its_guests_and_the_users_answer() {
        let event = microsoft().read("cal", &invited()).unwrap();
        assert_eq!(event.answer, Some(Answer::Maybe));
        assert!(!event.mine && !event.free);
        assert_eq!(event.original, Some(event.start));
        assert_eq!(event.notes, "Numbers\nfirst");
        assert_eq!(
            event.join.as_deref(),
            Some("https://teams.microsoft.com/l/1")
        );
        assert_eq!(event.guests.len(), 1);
        assert_eq!(event.guests[0].name, "");
        assert!(event.guests[0].optional);
        assert_eq!(event.guests[0].answer, Answer::No);
    }

    #[test]
    fn a_whole_day_is_the_day_graph_names() {
        let mut item = invited();
        item["isAllDay"] = json!(true);
        item["start"]["dateTime"] = json!("2026-12-24T00:00:00.0000000");
        item["end"]["dateTime"] = json!("2026-12-25T00:00:00.0000000");
        let event = microsoft().read("cal", &item).unwrap();
        assert_eq!(event.start, When::Day("2026-12-24".parse().unwrap()));
        assert_eq!(event.end, When::Day("2026-12-25".parse().unwrap()));
    }

    #[test]
    fn a_day_of_a_series_is_the_one_it_is_where_it_was_made() {
        let mut item = invited();
        item["isAllDay"] = json!(true);
        for (at, zone) in [
            ("2026-12-23T23:00:00Z", "Romance Standard Time"),
            ("2026-12-24T00:00:00Z", "UTC"),
            ("2026-12-24T08:00:00Z", "Pacific Standard Time"),
            ("2026-12-24T10:00:00Z", "Hawaiian Standard Time"),
            ("2026-12-23T15:00:00Z", "Tokyo Standard Time"),
            ("2026-12-23T11:00:00Z", "New Zealand Standard Time"),
            ("2026-06-23T12:00:00Z", "New Zealand Standard Time"),
            ("2026-12-23T10:00:00Z", "Pacific/Kiritimati"),
        ] {
            item["originalStart"] = json!(at);
            item["originalStartTimeZone"] = json!(zone);
            // Moved since: what the series had is not where it is now.
            item["start"]["dateTime"] = json!("2026-12-28T00:00:00.0000000");
            item["end"]["dateTime"] = json!("2026-12-29T00:00:00.0000000");
            let event = microsoft().read("cal", &item).unwrap();
            let day = if at.starts_with("2026-06") {
                "2026-06-24"
            } else {
                "2026-12-24"
            };
            assert_eq!(
                event.original,
                Some(When::Day(day.parse().unwrap())),
                "{zone}"
            );
        }
    }

    #[test]
    fn the_next_pages_are_read_in_utc_too() {
        let server = Server::start(&["graph.microsoft.com"]);
        server.handle(|asked| {
            Some(Reply::json(
                200,
                &if asked.path.contains("skip") {
                    json!({"value": [invited()]})
                } else {
                    json!({"value": [invited()], "@odata.nextLink":
                        "https://graph.microsoft.com/v1.0/me/calendars/c/calendarView?$skip=250"})
                },
            ))
        });
        let (from, to) = (
            "2026-12-01T00:00:00Z".parse().unwrap(),
            "2027-01-01T00:00:00Z".parse().unwrap(),
        );
        assert_eq!(microsoft().events("c", from, to).unwrap().len(), 2);
        for asked in server.log() {
            assert!(
                asked
                    .header("prefer")
                    .unwrap()
                    .contains("outlook.timezone=\"UTC\"")
            );
        }
    }

    fn sent(server: &Server) -> Vec<crate::fetching::serve::Asked> {
        let mut log = server.log();
        log.retain(|asked| asked.method != "GET");
        log
    }

    #[test]
    fn whole_days_are_sent_with_the_day_after_the_last() {
        let server = Server::start(&["graph.microsoft.com"]);
        server.handle(|_| Some(Reply::json(200, &invited())));
        // The clocks change over the first ones in Europe, and over the others in America.
        for (first, after) in [("2027-03-27", "2027-03-29"), ("2027-11-06", "2027-11-08")] {
            let mut days = Draft::of(&microsoft().read("cal", &invited()).unwrap());
            days.start = When::Day(first.parse().unwrap());
            days.end = When::Day(after.parse().unwrap());
            microsoft().create("cal", &days).unwrap();
            let sent = sent(&server).pop().unwrap().json();
            assert_eq!(sent["isAllDay"], true);
            assert_eq!(sent["start"]["dateTime"], format!("{first}T00:00:00"));
            assert_eq!(sent["end"]["dateTime"], format!("{after}T00:00:00"));
            assert_eq!(sent["start"]["timeZone"], sent["end"]["timeZone"]);
        }
    }

    #[test]
    fn a_change_asks_for_that_alone_in_the_version_just_read() {
        let server = Server::start(&["graph.microsoft.com"]);
        server.handle(|_| Some(Reply::json(200, &invited())));
        let event = microsoft().read("cal", &invited()).unwrap();
        let mut draft = Draft::of(&event);
        microsoft().update(&event, &draft, Times::This).unwrap();
        assert!(sent(&server).is_empty());
        draft.start = When::At("2026-12-22T09:15:00Z".parse().unwrap());
        microsoft().update(&event, &draft, Times::This).unwrap();
        let asked = &sent(&server)[0];
        assert_eq!(asked.method, "PATCH");
        assert_eq!(asked.path, "/v1.0/me/events/AAMk%2F1%3D");
        assert_eq!(asked.header("if-match"), Some("W/\"7\""));
        let body = asked.json();
        let fields: Vec<&String> = body.as_object().unwrap().keys().collect();
        assert_eq!(fields, ["end", "isAllDay", "start"]);
    }

    /// The user's own meeting, that Outlook touches `touches` times, each right before it is
    /// asked to change it: `by` is what else is new in it then.
    fn touched(touches: usize, by: fn(&mut Value)) -> (Server, Event) {
        let server = Server::start(&["graph.microsoft.com"]);
        let mut mine = invited();
        mine["isOrganizer"] = json!(true);
        let event = microsoft().read("cal", &mine).unwrap();
        let state = Arc::new(Mutex::new((mine, 0)));
        server.handle(move |asked| {
            let (now, touched) = &mut *state.lock().unwrap();
            if asked.method == "GET" {
                return Some(Reply::json(200, now));
            }
            if *touched < touches {
                *touched += 1;
                now["@odata.etag"] = json!(format!("W/\"touched {touched}\""));
                by(now);
            }
            if asked.header("if-match") != now["@odata.etag"].as_str() {
                return Some(Reply::status(412));
            }
            if let Some(title) = (asked.method == "PATCH").then(|| asked.json()["subject"].clone())
            {
                now["subject"] = title;
            }
            Some(Reply::json(200, now))
        });
        (server, event)
    }

    #[test]
    fn an_event_outlook_touched_by_itself_is_read_and_asked_for_again() {
        let titled = |event: &Event| Draft {
            title: "Plans".into(),
            ..Draft::of(event)
        };
        for touches in 0..=3 {
            let (server, event) = touched(touches, |_| {});
            let changed = microsoft().update(&event, &titled(&event), Times::This);
            assert_eq!(sent(&server).len(), (touches + 1).min(3));
            match touches {
                3 => assert!(changed.unwrap_err().is::<Changed>()),
                _ => assert_eq!(changed.unwrap().title, "Plans"),
            }
            let (server, event) = touched(touches, |_| {});
            let deleted = microsoft().delete(&event, Times::This);
            assert_eq!(sent(&server).len(), (touches + 1).min(3));
            match touches {
                3 => assert!(deleted.unwrap_err().is::<Changed>()),
                _ => deleted.unwrap(),
            }
        }
        // Another field changed elsewhere stays, and the same one is a conflict.
        let (server, event) = touched(1, |now| now["location"]["displayName"] = json!("Room 5"));
        let changed = microsoft().update(&event, &titled(&event), Times::This);
        assert_eq!(changed.unwrap().place, "Room 5");
        assert_eq!(sent(&server)[1].json(), json!({"subject": "Plans"}));
        let (server, event) = touched(1, |now| now["subject"] = json!("Theirs"));
        let changed = microsoft().update(&event, &titled(&event), Times::This);
        assert!(changed.unwrap_err().is::<Changed>());
        assert_eq!(sent(&server).len(), 1);
        // Someone invited meanwhile is not told that it is deleted.
        let (server, event) = touched(1, |now| {
            let eve = json!({"emailAddress": {"address": "eve@example.com"}, "type": "required"});
            now["attendees"].as_array_mut().unwrap().push(eve);
        });
        let deleted = microsoft().delete(&event, Times::This);
        assert!(deleted.unwrap_err().is::<Changed>());
        assert_eq!(sent(&server).len(), 1);
    }

    #[test]
    fn a_color_is_given_back_and_asks_graph_for_nothing() {
        let server = Server::start(&["graph.microsoft.com"]);
        server.handle(|_| Some(Reply::json(200, &invited())));
        let mut event = microsoft().read("cal", &invited()).unwrap();
        let mut draft = Draft::of(&event);
        draft.color = Some(0xd50000);
        let red = microsoft().update(&event, &draft, Times::This).unwrap();
        assert_eq!(red.color, Some(0xd50000));
        // Known in another colour here, it is the same event there.
        event.color = Some(0x33b679);
        let green = microsoft().update(&event, &Draft::of(&event), Times::This);
        assert_eq!(green.unwrap().color, event.color);
        assert!(sent(&server).is_empty());
        let new = microsoft().create("cal", &draft).unwrap();
        assert_eq!(new.color, Some(0xd50000));
    }

    #[test]
    fn available_and_private_are_written_alone_and_other_words_are_kept() {
        let server = Server::start(&["graph.microsoft.com"]);
        for (show_as, sensitivity, free, marked) in [
            ("busy", "normal", false, false),
            ("free", "private", true, true),
            ("tentative", "personal", false, false),
            ("oof", "confidential", false, false),
            ("workingElsewhere", "normal", false, false),
        ] {
            let mut item = invited();
            item["isOrganizer"] = json!(true);
            item["showAs"] = json!(show_as);
            item["sensitivity"] = json!(sensitivity);
            let now = item.clone();
            server.handle(move |_| Some(Reply::json(200, &now)));
            let event = microsoft().read("cal", &item).unwrap();
            assert_eq!((event.free, event.marked_private), (free, marked));
            assert!(event.can_set_free && event.can_set_private && !event.private);
            let last = |draft: &Draft| {
                microsoft().update(&event, draft, Times::This).unwrap();
                sent(&server).pop().unwrap().json()
            };
            let renamed = Draft {
                title: "Later".into(),
                ..Draft::of(&event)
            };
            assert_eq!(last(&renamed), json!({"subject": "Later"}));
            let other = Draft {
                free: !free,
                ..Draft::of(&event)
            };
            let word = if free { "busy" } else { "free" };
            assert_eq!(last(&other), json!({"showAs": word}));
            let other = Draft {
                marked_private: !marked,
                ..Draft::of(&event)
            };
            let word = if marked { "normal" } else { "private" };
            assert_eq!(last(&other), json!({"sensitivity": word}));
            let new = made(&Draft::of(&event)).unwrap();
            assert_eq!(new.get("showAs"), free.then(|| json!("free")).as_ref());
            let word = marked.then(|| json!("private"));
            assert_eq!(new.get("sensitivity"), word.as_ref());
        }
    }

    #[test]
    fn a_colleagues_calendar_keeps_private_only_what_the_user_may_see() {
        let server = Server::start(&["graph.microsoft.com"]);
        let listed = |email: &str, sees: bool| {
            json!({"id": "c", "name": "C", "canEdit": true, "canViewPrivateItems": sees,
                "owner": {"address": email}})
        };
        let all = [
            listed("ana@example.com", false),
            listed("leo@example.com", false),
            listed("leo@example.com", true),
        ];
        server.handle(move |_| Some(Reply::json(200, &json!({"value": all}))));
        let calendars = microsoft().calendars().unwrap();
        let keeps: Vec<bool> = calendars.iter().map(|one| one.keeps_private).collect();
        assert_eq!(keeps, [true, false, true]);
    }

    #[test]
    fn a_reminder_is_asked_for_alone_and_turned_off_for_none() {
        let server = Server::start(&["graph.microsoft.com"]);
        let mut item = invited();
        item["isReminderOn"] = json!(true);
        item["reminderMinutesBeforeStart"] = json!(15);
        let now = item.clone();
        server.handle(move |_| Some(Reply::json(200, &now)));
        // Someone else's meeting: the reminder is on the user's own copy.
        let event = microsoft().read("cal", &item).unwrap();
        assert!(!event.mine);
        assert_eq!(event.reminder, Some(15));
        for (reminder, body) in [
            (
                Some(900),
                json!({"isReminderOn": true, "reminderMinutesBeforeStart": 900}),
            ),
            (None, json!({"isReminderOn": false})),
        ] {
            let draft = Draft {
                reminder,
                ..Draft::of(&event)
            };
            microsoft().update(&event, &draft, Times::This).unwrap();
            assert_eq!(sent(&server).last().unwrap().json(), body);
            let new = made(&draft).unwrap();
            assert_eq!(new["isReminderOn"], reminder.is_some());
            assert_eq!(new["reminderMinutesBeforeStart"], json!(reminder));
        }
        // Off, the minutes Graph still names are no reminder.
        item["isReminderOn"] = json!(false);
        assert_eq!(microsoft().read("cal", &item).unwrap().reminder, None);
    }

    #[test]
    fn a_guest_taken_out_leaves_the_room_and_the_answers() {
        let server = Server::start(&["graph.microsoft.com"]);
        server.handle(|_| Some(Reply::json(200, &invited())));
        let event = microsoft().read("cal", &invited()).unwrap();
        let mut draft = Draft::of(&event);
        draft.guests.clear();
        microsoft().update(&event, &draft, Times::This).unwrap();
        let mut left = invited()["attendees"].as_array().unwrap().clone();
        left.remove(1);
        assert_eq!(sent(&server)[0].json(), json!({"attendees": left}));
    }

    #[test]
    fn someone_invited_elsewhere_meanwhile_hears_of_nothing() {
        let server = Server::start(&["graph.microsoft.com"]);
        let mut mine = invited();
        mine["isOrganizer"] = json!(true);
        let event = microsoft().read("cal", &mine).unwrap();
        assert!(event.mine);
        let eve = json!({"emailAddress": {"address": "eve@example.com"}, "type": "required"});
        mine["attendees"].as_array_mut().unwrap().push(eve);
        server.handle(move |_| Some(Reply::json(200, &mine)));
        let mut draft = Draft::of(&event);
        draft.title = "Raises".into();
        draft.guests.push(Guest {
            email: "pat@example.com".into(),
            ..Guest::default()
        });
        let changed = microsoft().update(&event, &draft, Times::This).unwrap_err();
        let deleted = microsoft().delete(&event, Times::This).unwrap_err();
        for refused in [changed, deleted] {
            assert!(refused.is::<crate::calendar::Changed>());
        }
        assert!(sent(&server).is_empty());
    }

    #[test]
    fn a_meeting_is_deleted_as_it_was_just_read_and_never_when_it_cannot_be() {
        let mut mine = invited();
        mine["isOrganizer"] = json!(true);
        let event = microsoft().read("cal", &mine).unwrap();
        let mut unreadable = mine.clone();
        unreadable["start"] = json!(null);
        let mut called_off = mine.clone();
        called_off["isCancelled"] = json!(true);
        for (now, is_done, asked) in [
            (mine, true, 1),
            (unreadable, false, 0),
            (called_off, true, 0),
        ] {
            let server = Server::start(&["graph.microsoft.com"]);
            server.handle(move |_| Some(Reply::json(200, &now)));
            let deleted = microsoft().delete(&event, Times::This);
            assert_eq!(deleted.is_ok(), is_done);
            let sent = sent(&server);
            assert_eq!(sent.len(), asked);
            let version = Some("W/\"7\"");
            assert!(sent.iter().all(|asked| asked.header("if-match") == version));
        }
    }

    #[test]
    fn notes_of_plain_lines_are_written_over_and_formatted_ones_are_not() {
        for (html, is_text) in [
            (
                "<html><body><div>Numbers<br>first</div></body></html>",
                true,
            ),
            (
                "<html><head><!-- converted from text --></head><body><font size=\"2\"><span \
                 style=\"font-size:11pt\"><div>Numbers<br>first</div></span></font></body></html>",
                true,
            ),
            (
                "<html><head><!-- converted from text --></head><body><b>Numbers</b><br>first\
                 </body></html>",
                false,
            ),
            (
                "<html><body><ul><li>Numbers</li></ul>first</body></html>",
                false,
            ),
        ] {
            let server = Server::start(&["graph.microsoft.com"]);
            server.handle(move |asked| {
                let mut prefer = asked.header("prefer").into_iter();
                let mut item = invited();
                if prefer.any(|prefer| prefer.contains("\"html\"")) {
                    item["body"] = json!({"contentType": "html", "content": html});
                }
                Some(Reply::json(200, &item))
            });
            let event = microsoft().read("cal", &invited()).unwrap();
            let is = microsoft().notes_are_text(&event).unwrap();
            assert_eq!(is, is_text, "{html}");
            let mut draft = Draft::of(&event);
            draft.notes = "Mine\nin lines".into();
            let written = microsoft().update(&event, &draft, Times::This);
            assert_eq!(written.is_ok(), is_text, "{html}");
            let sent = sent(&server);
            assert_eq!(sent.len(), usize::from(is_text), "{html}");
            if is_text {
                let body = json!({"contentType": "text", "content": "Mine\nin lines"});
                assert_eq!(sent[0].json()["body"], body);
            }
        }
    }

    #[test]
    fn the_notes_of_an_online_meeting_are_left_alone() {
        let server = Server::start(&["graph.microsoft.com"]);
        let mut item = invited();
        item["isOnlineMeeting"] = json!(true);
        server.handle(move |_| Some(Reply::json(200, &item)));
        let event = microsoft().read("cal", &invited()).unwrap();
        let mut draft = Draft::of(&event);
        draft.notes = "Mine".into();
        let refused = microsoft().update(&event, &draft, Times::This).unwrap_err();
        assert!(refused.is::<NotAllowed>());
        assert!(sent(&server).is_empty());
    }

    #[test]
    fn an_event_asked_for_twice_carries_one_name() {
        let server = Server::start(&["graph.microsoft.com"]);
        server.handle(|_| Some(Reply::status(504)));
        let mut draft = Draft::of(&microsoft().read("cal", &invited()).unwrap());
        draft.key = "0a1b2c3d".into();
        let lost = microsoft().create("cal", &draft).unwrap_err();
        assert!(lost.is::<Unsure>());
        let names: Vec<Value> = sent(&server)
            .iter()
            .map(|asked| asked.json()["transactionId"].clone())
            .collect();
        assert_eq!(names, ["0a1b2c3d", "0a1b2c3d"]);
    }

    #[test]
    fn an_event_whose_answer_got_lost_is_found_and_not_said_to_have_failed() {
        let server = Server::start(&["graph.microsoft.com"]);
        let mut mine = invited();
        mine["isOrganizer"] = json!(true);
        let draft = Draft::of(&microsoft().read("cal", &mine).unwrap());
        let asked_for = std::sync::atomic::AtomicBool::new(false);
        server.handle(move |asked| {
            let again =
                asked.method == "POST" && asked_for.swap(true, std::sync::atomic::Ordering::SeqCst);
            Some(match (asked.method.as_str(), again) {
                ("POST", false) => Reply::status(504),
                ("POST", true) => Reply::status(409),
                _ => Reply::json(200, &json!({"value": [mine]})),
            })
        });
        let made = microsoft().create("cal", &draft).unwrap();
        assert_eq!(made.id, "AAMk/1=");
        assert_eq!(sent(&server).len(), 2);
        let mut other = draft.clone();
        other.title = "Another".into();
        let unknown = microsoft().create("cal", &other).unwrap_err();
        assert!(unknown.is::<Unsure>());
    }

    #[test]
    fn a_new_repeating_event_is_its_first_time_and_never_the_whole() {
        for is_read in [true, false] {
            let server = Server::start(&["graph.microsoft.com"]);
            server.handle(move |asked| {
                let mut whole = invited();
                whole["id"] = json!("master");
                whole["type"] = json!("seriesMaster");
                whole["isOrganizer"] = json!(true);
                let mut one = invited();
                one["seriesMasterId"] = json!("master");
                Some(match (asked.path.contains("/instances"), is_read) {
                    (true, true) => Reply::json(200, &json!({"value": [one]})),
                    (true, false) => Reply::status(500),
                    _ => Reply::json(200, &whole),
                })
            });
            let mut draft = Draft::of(&microsoft().read("cal", &invited()).unwrap());
            draft.repeat = Some(Repeat::new(1, On::Weeks([1].into())));
            let event = microsoft().create("cal", &draft).unwrap();
            assert_eq!(event.series.as_deref(), Some("master"));
            if is_read {
                assert_eq!(event.id, "AAMk/1=");
                continue;
            }
            assert!(!event.can_change);
            draft.title = "Moved".into();
            assert!(microsoft().update(&event, &draft, Times::This).is_err());
            assert!(microsoft().delete(&event, Times::This).is_err());
            assert_eq!(sent(&server).len(), 1);
        }
    }

    #[test]
    fn a_guest_invited_by_a_change_whose_reply_got_lost_is_invited_once() {
        let server = Server::start(&["graph.microsoft.com"]);
        let event = microsoft().read("cal", &invited()).unwrap();
        let mut draft = Draft::of(&event);
        draft.guests.push(Guest {
            email: "pat@example.com".into(),
            ..Guest::default()
        });
        let now = std::sync::Mutex::new(invited());
        server.handle(move |asked| {
            let mut now = now.lock().unwrap();
            if asked.method != "PATCH" {
                return Some(Reply::json(200, &now));
            }
            now["attendees"] = asked.json()["attendees"].clone();
            Some(Reply::status(504))
        });
        assert_eq!(
            microsoft()
                .update(&event, &draft, Times::This)
                .unwrap()
                .guests
                .len(),
            2
        );
        assert_eq!(sent(&server).len(), 1);
    }

    #[test]
    fn every_time_of_a_series_has_the_uid_its_invitation_has() {
        let id = |day: &str, data: &str| {
            format!(
                "040000008200E00074C5B7101A82E008{day}80E5A2D1F0C9DC01000000000000000010000000{data}"
            )
        };
        let series = id("00000000", "A1B2C3D4E5F60718293A4B5C6D7E8F90");
        assert_eq!(
            uid(&id("07EA0C16", "A1B2C3D4E5F60718293A4B5C6D7E8F90")),
            series
        );
        assert_eq!(uid(&series), series);
        // `e1@google.com`, as Exchange keeps what was made elsewhere.
        let foreign = "7643616C2D55696401000000653140676F6F676C652E636F6D00";
        assert_eq!(uid(&id("07EA0C16", foreign)), "e1@google.com");
        for other in ["", "0400", "e1@google.com", "é".repeat(60).as_str()] {
            assert_eq!(uid(other), other);
        }
    }

    #[test]
    fn a_moment_is_in_utc_unless_it_has_to_stay_at_its_hour() {
        let at: DateTime<Utc> = "2026-12-22T09:00:00Z".parse().unwrap();
        let utc = json!({"dateTime": "2026-12-22T09:00:00", "timeZone": "UTC"});
        assert_eq!(time(When::At(at), Some("Romance Standard Time"), None), utc);
        assert_eq!(time(When::At(at), None, None), utc);
        let here = at.with_timezone(&Local).format("%Y-%m-%dT%H:%M:%S");
        assert_eq!(
            time(When::At(at), None, Some("Romance Standard Time")),
            json!({"dateTime": here.to_string(), "timeZone": "Romance Standard Time"})
        );
        let day = When::Day("2026-12-24".parse().unwrap());
        assert_eq!(
            time(day, Some("Romance Standard Time"), None),
            json!({"dateTime": "2026-12-24T00:00:00", "timeZone": "Romance Standard Time"})
        );
    }

    #[test]
    fn the_users_calendar_is_theirs_under_another_address_too() {
        let server = Server::start(&["graph.microsoft.com"]);
        let owner = |address: &str| json!({"address": address});
        let calendars = json!({"value": [
            {"id": "a", "isDefaultCalendar": true, "owner": owner("outlook_1@outlook.com")},
            {"id": "b", "owner": owner("leo@example.com")},
        ]});
        server.handle(move |_| Some(Reply::json(200, &calendars)));
        let calendars = microsoft().calendars().unwrap();
        let what: Vec<_> = calendars.iter().map(|c| (c.own, c.answers)).collect();
        assert_eq!(what, [(true, true), (false, false)]);
    }

    #[test]
    fn calendars_of_the_default_ones_owner_are_the_users_whatever_the_page() {
        let server = Server::start(&["graph.microsoft.com"]);
        let one = |id: &str, owner: &str, edits: bool| {
            json!({"id": id, "name": id, "canEdit": edits, "isRemovable": true,
                "isSharedWithMe": false, "owner": {"address": owner}})
        };
        let mut default = one("default", "outlook_1@outlook.com", true);
        default["isDefaultCalendar"] = json!(true);
        default["isRemovable"] = json!(false);
        let first = json!({
            "value": [
                one("made", "Outlook_1@outlook.com", true),
                one("holidays", "outlook_1@outlook.com", false),
                one("colleague", "leo@example.com", true),
            ],
            "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/calendars?$skip=100",
        });
        let second = json!({"value": [default]});
        server.handle(move |asked| {
            let is_next = asked.path.contains("skip");
            Some(Reply::json(200, if is_next { &second } else { &first }))
        });
        let calendars = microsoft().calendars().unwrap();
        let what: Vec<_> = calendars
            .iter()
            .map(|c| (c.id.as_str(), c.own, c.answers, c.deletable))
            .collect();
        assert_eq!(
            what,
            [
                ("made", true, true, true),
                ("holidays", true, true, false),
                ("colleague", false, false, false),
                ("default", true, true, false),
            ]
        );
    }

    #[test]
    fn an_answer_whose_reply_got_lost_is_looked_at_and_not_sent_again() {
        let server = Server::start(&["graph.microsoft.com"]);
        server.handle(|asked| {
            Some(match asked.method.as_str() {
                "POST" => Reply::status(504),
                _ => Reply::json(200, &invited()),
            })
        });
        let event = microsoft().read("cal", &invited()).unwrap();
        microsoft()
            .answer(&event, Answer::Maybe, Times::This)
            .unwrap();
        let refused = microsoft().answer(&event, Answer::No, Times::This);
        assert!(refused.is_err());
        assert_eq!(sent(&server).len(), 2);
    }

    #[test]
    fn whether_a_series_was_answered_is_asked_of_the_series() {
        let server = Server::start(&["graph.microsoft.com"]);
        server.handle(|asked| {
            let mut item = invited();
            if asked.path.contains("master") {
                item["responseStatus"] = json!({"response": "none"});
            }
            Some(match asked.method.as_str() {
                "POST" => Reply::status(504),
                _ => Reply::json(200, &item),
            })
        });
        let mut event = microsoft().read("cal", &invited()).unwrap();
        event.series = Some("master".into());
        let told = microsoft().answer(&event, Answer::Maybe, Times::All);
        assert!(told.unwrap_err().is::<Unsure>());
    }

    #[test]
    fn an_answer_reaches_the_organizer() {
        let server = Server::start(&["graph.microsoft.com"]);
        server.handle(|_| Some(Reply::status(202)));
        let event = microsoft().read("cal", &invited()).unwrap();
        for (answer, action) in [
            (Answer::Yes, "accept"),
            (Answer::Maybe, "tentativelyAccept"),
            (Answer::No, "decline"),
        ] {
            microsoft().answer(&event, answer, Times::This).unwrap();
            let asked = server.log().pop().unwrap();
            assert!(asked.path.ends_with(action), "{}", asked.path);
            assert_eq!(asked.json()["sendResponse"], true);
        }
    }

    #[test]
    fn a_repeat_is_graphs_pattern_from_the_first_day() {
        let start: NaiveDate = "2026-12-22".parse().unwrap();
        let said = |every, on| pattern(&Repeat::new(every, on), start, start).unwrap();
        let weekly = said(2, On::Weeks([1, 3].into()));
        assert_eq!(
            weekly["pattern"]["daysOfWeek"],
            json!(["tuesday", "thursday"])
        );
        assert_eq!(weekly["pattern"]["interval"], 2);
        assert_eq!(weekly["pattern"]["firstDayOfWeek"], "monday");
        assert_eq!(
            weekly["range"],
            json!({"type": "noEnd", "startDate": "2026-12-22"})
        );
        let monthly = said(1, On::MonthDates([LAST_DATE].into()));
        assert_eq!(monthly["pattern"]["dayOfMonth"], 31);
        let monthly = said(
            1,
            On::MonthDays {
                weeks: [LAST_WEEK].into(),
                days: [4].into(),
            },
        );
        assert_eq!(monthly["pattern"]["type"], "relativeMonthly");
        assert_eq!(monthly["pattern"]["index"], "last");
        assert_eq!(monthly["pattern"]["daysOfWeek"], json!(["friday"]));
        let yearly = said(1, On::YearDate);
        assert_eq!(yearly["pattern"]["month"], 12);
        assert_eq!(yearly["pattern"]["dayOfMonth"], 22);
        let yearly = said(1, On::YearDay);
        assert_eq!(yearly["pattern"]["index"], "fourth");
        assert_eq!(yearly["pattern"]["daysOfWeek"], json!(["tuesday"]));
    }

    #[test]
    fn a_repeat_ends_as_graph_says_it() {
        let start: NaiveDate = "2026-12-22".parse().unwrap();
        let mut repeat = Repeat::new(1, On::Days);
        repeat.ends = Ends::On("2027-01-05".parse().unwrap());
        let range = pattern(&repeat, start, start).unwrap()["range"].clone();
        assert_eq!(
            (&range["type"], &range["endDate"]),
            (&json!("endDate"), &json!("2027-01-05"))
        );
        repeat.ends = Ends::After(10);
        let range = pattern(&repeat, start, start).unwrap()["range"].clone();
        assert_eq!(range["type"], "numbered");
        assert_eq!(range["numberOfOccurrences"], 10);
    }

    #[test]
    fn a_day_that_is_another_in_utc_keeps_the_same_times() {
        let here: NaiveDate = "2026-12-22".parse().unwrap();
        let day = here.succ_opt().unwrap();
        let weekly = pattern(&Repeat::new(1, On::Weeks([6].into())), here, day).unwrap();
        assert_eq!(weekly["pattern"]["daysOfWeek"], json!(["monday"]));
        let monthly = Repeat::new(1, On::MonthDates([22].into()));
        assert!(pattern(&monthly, here, day).unwrap_err().is::<NotAllowed>());
    }

    #[test]
    fn what_graph_cannot_repeat_is_never_sent() {
        let server = Server::start(&["graph.microsoft.com"]);
        let mut draft = Draft::of(&microsoft().read("cal", &invited()).unwrap());
        draft.repeat = Some(Repeat::new(1, On::MonthDates([1, 15].into())));
        let refused = microsoft().create("cal", &draft).unwrap_err();
        assert!(refused.is::<NotAllowed>());
        assert_eq!(server.requests(), 0);
    }

    #[test]
    fn a_search_filters_titles_and_gives_a_series_its_next_time() {
        let server = Server::start(&["graph.microsoft.com"]);
        server.handle(|asked| {
            let mut one = invited();
            one["subject"] = json!("Ana's review");
            let answer = if asked.path.contains("/instances") {
                // Nothing in the first weeks: it is looked for further away.
                match asked.path.contains("startDateTime=2026-12-22") {
                    true => json!({"value": []}),
                    false => {
                        one["id"] = json!("next");
                        json!({"value": [one]})
                    }
                }
            } else {
                let mut whole = one.clone();
                whole["type"] = json!("seriesMaster");
                json!({"value": [one, whole]})
            };
            Some(Reply::json(200, &answer))
        });
        let words = Words::new("ana's REVIEW").unwrap();
        let asked = Asked {
            words: &words,
            now: "2026-12-22T09:00:00Z".parse().unwrap(),
            wanted: &|| true,
        };
        let found = microsoft().search("c", &asked).unwrap();
        assert!(found.limits.titles_only && !found.limits.more);
        assert_eq!(found.events.len(), 2);
        assert_eq!(found.events[1].id, "next");
        let log = server.log();
        assert_eq!(log.len(), 3);
        let path = log[0].path.replace('+', " ");
        // A quote is doubled: what is typed never ends the text it is in.
        assert!(
            path.contains("contains%28subject%2C%27ana%27%27s%27%29 and contains"),
            "{path}"
        );
    }

    fn people(emails: &[&str]) -> Vec<String> {
        emails.iter().map(|email| email.to_string()).collect()
    }

    #[test]
    fn guests_are_busy_by_their_events_or_by_the_letters_of_their_day() {
        let server = Server::start(&["graph.microsoft.com"]);
        let time = |hour: u32| json!({"dateTime": format!("2026-12-21T{hour:02}:00:00.0000000"), "timeZone": "UTC"});
        let item = |status: &str, from: u32| json!({"status": status, "start": time(from), "end": time(from + 1), "subject": "Secret"});
        let day = 14 * 24 * 4;
        let mut letters = "0".repeat(day);
        letters.replace_range(4..8, "2341");
        let answer = json!({"value": [
            {"scheduleId": "Items@example.com", "availabilityView": "0", "scheduleItems": [
                item("busy", 9), item("free", 11), item("workingElsewhere", 12),
                item("tentative", 14), item("oof", 16), item("unknown", 18),
            ]},
            {"scheduleId": "letters@other.org", "availabilityView": letters, "scheduleItems": []},
            {"scheduleId": "none@example.com", "availabilityView": "", "scheduleItems": []},
            {"scheduleId": "odd@example.com", "availabilityView": "?".repeat(day)},
            {"scheduleId": "out@other.org",
                "error": {"message": "x", "responseCode": "ErrorMailRecipientNotFound"}},
            {"scheduleId": "slow@example.com",
                "error": {"message": "x", "responseCode": "ErrorTimeoutExpired"}},
        ]});
        server.reply("/v1.0/me/calendar/getSchedule", Reply::json(200, &answer));
        let asked = people(&[
            "items@example.com",
            "letters@other.org",
            "none@example.com",
            "odd@example.com",
            "out@other.org",
            "slow@example.com",
        ]);
        let (from, to) = asked_span();
        let seen = Microsoft(for_tests(Service::Microsoft))
            .busy(&asked, from, to)
            .unwrap();
        let on = |from: &str, to: &str| {
            let at = |hour: &str| at(&format!("2026-12-21T{hour}:00Z"));
            (at(from), at(to))
        };
        assert_eq!(
            seen,
            [
                Seen::Busy(vec![
                    on("09:00", "10:00"),
                    on("14:00", "15:00"),
                    on("16:00", "17:00"),
                    on("18:00", "19:00"),
                ]),
                Seen::Busy(vec![on("01:00", "01:30"), on("01:45", "02:00")]),
                Seen::Unread,
                Seen::Unread,
                Seen::Hidden,
                Seen::Unread,
            ]
        );
    }

    #[test]
    fn a_personal_account_sees_nobody_and_a_lost_answer_is_no_answer() {
        let server = Server::start(&["graph.microsoft.com"]);
        let path = "/v1.0/me/calendar/getSchedule";
        let (from, to) = asked_span();
        let busy = || {
            let microsoft = Microsoft(for_tests(Service::Microsoft));
            microsoft.busy(&people(&["a@example.com"]), from, to)
        };
        for status in [400, 403, 404] {
            server.reply(path, Reply::status(status));
            assert_eq!(busy().unwrap(), [Seen::Hidden], "{status}");
        }
        server.reply(path, Reply::status(500));
        assert!(busy().unwrap_err().is::<crate::mail::Offline>());
    }
}
