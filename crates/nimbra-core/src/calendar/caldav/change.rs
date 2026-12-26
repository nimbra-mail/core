//! What is written in the file of an event: only what the user changed, on the lines that say
//! it. All the rest stays as other apps wrote it.

use anyhow::{Result, anyhow};
use chrono::{DateTime, Datelike as _, Duration, Utc};
use chrono_tz::Tz;

use super::super::busy::{Seen, Span};
use super::super::series::{Refused, Rule};
use super::super::{Answer, Changes, Draft, Event, Gone, Guest, NotAllowed, When, google};
use super::ical::{Component, Line};
use super::times::{self, Zones, is_same, stamp};
use super::{File, person, same_address};

const MADE_BY: &str = "-//Nimbra//Nimbra//EN";

pub(super) fn is_repeating(event: &Component) -> bool {
    event.get("RRULE").is_some() || event.get("RDATE").is_some()
}

pub(super) fn whole_in(calendar: &mut Component) -> Result<&mut Component> {
    let mut events = calendar
        .inside
        .iter_mut()
        .filter(|inside| inside.name == "VEVENT");
    let whole = events.find(|event| event.get("RECURRENCE-ID").is_none());
    whole.ok_or_else(|| Gone.into())
}

/// The event itself, or its time `at`, written apart from the series if it was not yet.
pub(super) fn time_in(calendar: &mut Component, at: Option<When>) -> Result<&mut Component> {
    let Some(at) = at else {
        return whole_in(calendar);
    };
    let zones = Zones::of(calendar);
    if let Some(known) = position_of(calendar, at, &zones) {
        return Ok(&mut calendar.inside[known]);
    }
    let whole = whole_in(calendar)?;
    let span = times::span(whole, &zones).ok_or(Refused::Rule)?;
    let start = whole.get("DTSTART").cloned().ok_or(Refused::Rule)?;
    let mut one = whole.clone();
    one.unset(&["RRULE", "RDATE", "EXDATE", "EXRULE", "DURATION"]);
    one.set(timed("DTSTART", at, Some(&start), &zones));
    let end = times::after(at, times::length(span));
    one.set(timed("DTEND", end, Some(&start), &zones));
    one.set(timed("RECURRENCE-ID", at, Some(&start), &zones));
    calendar.inside.push(one);
    calendar.inside.last_mut().ok_or_else(|| Gone.into())
}

fn position_of(calendar: &Component, at: When, zones: &Zones) -> Option<usize> {
    calendar.inside.iter().position(|event| {
        let named = event.get("RECURRENCE-ID");
        named.is_some_and(|line| {
            let zone = zones.at(line).unwrap_or_else(times::here);
            zones
                .when(line)
                .is_some_and(|named| is_same(named, at, zone))
        })
    })
}

/// `name` at `when`, said as `like` says its own: on the same clock, or on none.
fn timed(name: &str, when: When, like: Option<&Line>, zones: &Zones) -> Line {
    let (When::At(at), Some(like)) = (when, like.filter(|like| !like.is("VALUE", "DATE"))) else {
        return times::line(name, when, times::here());
    };
    if like.value.trim().ends_with('Z') {
        return Line::new(name, stamp(at));
    }
    let named = like.param("TZID");
    let zone = match &named {
        Some(_) => zones.at(like),
        None => Some(times::here()),
    };
    let Some(zone) = zone else {
        return Line::new(name, stamp(at));
    };
    let mut line = times::line(name, when, zone);
    // Under the name the file has for it. One whose hour comes twice that night is in UTC.
    if line.param("TZID").is_some() {
        match &named {
            Some(named) => line.set_param("TZID", named),
            None => line.unset_param("TZID"),
        }
    }
    line
}

/// The times of a series that are not as the rule has them: changed, cancelled or left out.
pub(super) fn alone(file: &File, zones: &Zones) -> Vec<When> {
    let named = file
        .alone()
        .filter_map(|event| zones.when(event.get("RECURRENCE-ID")?));
    let mut all: Vec<When> = named.collect();
    let whole = file
        .whole()
        .and_then(|whole| times::Times::of(whole, zones));
    all.extend(whole.iter().flat_map(|times| times.left_out()));
    all.sort();
    all.dedup();
    all
}

/// The one rule of a series. Refused with a second one, or dates added to it.
pub(super) fn only_rule(event: &Component) -> Result<Rule> {
    let mut rules = event.all("RRULE");
    match (
        rules.next(),
        rules.next(),
        event.get("RDATE"),
        event.get("EXRULE"),
    ) {
        (Some(rule), None, None, None) => Rule::parse(&rule.value),
        _ => Err(Refused::Rule.into()),
    }
}

/// All that says how a series repeats, as it is written.
pub(super) fn rules(calendar: &Component) -> Vec<String> {
    let mut events = calendar.children("VEVENT");
    let whole = events.find(|event| event.get("RECURRENCE-ID").is_none());
    let lines = whole.into_iter().flat_map(|whole| &whole.lines);
    lines
        .filter(|line| ["RRULE", "RDATE", "EXDATE", "EXRULE"].contains(&line.name.as_str()))
        .map(|line| format!("{}:{}", line.name, line.value))
        .collect()
}

/// Every time is as `rule` has it from now on: none is changed or left out by itself. Without
/// a rule, it is there once.
pub(super) fn repeat_anew(calendar: &mut Component, rule: Option<&Rule>) -> Result<()> {
    calendar
        .inside
        .retain(|inside| inside.get("RECURRENCE-ID").is_none());
    let whole = whole_in(calendar)?;
    whole.unset(&["RRULE", "RDATE", "EXDATE", "EXRULE"]);
    if let Some(rule) = rule {
        whole.lines.push(Line::new("RRULE", rule.to_string()));
    }
    touch(whole, true);
    Ok(())
}

/// At these times on the clock here, whichever it was on.
pub(super) fn put_here(event: &mut Component, start: When, end: When) {
    event.unset(&["DURATION"]);
    event.set(times::line("DTSTART", start, times::here()));
    event.set(times::line("DTEND", end, times::here()));
}

/// It was changed now. `is_told`: in a way its guests hear of, which each has to be able to
/// tell from the one before.
pub(super) fn touch(event: &mut Component, is_told: bool) {
    let now = stamp(Utc::now());
    event.set(Line::new("DTSTAMP", now.clone()));
    event.set(Line::new("LAST-MODIFIED", now));
    if is_told {
        let number: u32 = event.said("SEQUENCE").trim().parse().unwrap_or(0);
        event.set(Line::new("SEQUENCE", number.saturating_add(1).to_string()));
    }
}

/// Another event from now on, by the name `key`.
pub(super) fn name_anew(event: &mut Component, key: &str, asks_again: bool) {
    event.set(Line::new("UID", key));
    event.set(Line::new("CREATED", stamp(Utc::now())));
    event.set(Line::new("SEQUENCE", "0"));
    if asks_again {
        ask_again(event);
    }
}

/// Asked for another time, everyone but the organizer answers again.
fn ask_again(event: &mut Component) {
    let organizer = event.get("ORGANIZER").map(|line| person(line).email);
    for guest in event
        .lines
        .iter_mut()
        .filter(|line| line.name == "ATTENDEE")
    {
        let email = person(guest).email;
        if organizer
            .as_ref()
            .is_none_or(|own| !same_address(own, &email))
        {
            guest.set_param("PARTSTAT", "NEEDS-ACTION");
            guest.set_param("RSVP", "TRUE");
        }
    }
}

/// Without its time `at`. `is_told`: its guests hear that it is cancelled.
pub(super) fn leave_out(calendar: &mut Component, at: When, is_told: bool) -> Result<()> {
    let zones = Zones::of(calendar);
    while let Some(known) = position_of(calendar, at, &zones) {
        calendar.inside.remove(known);
    }
    // Invited to that time alone, there is no series to leave it out of.
    if let Ok(whole) = whole_in(calendar) {
        let start = whole.get("DTSTART").cloned();
        whole
            .lines
            .push(timed("EXDATE", at, start.as_ref(), &zones));
        touch(whole, is_told);
    }
    Ok(())
}

/// Whether there is any time of it left, or may be.
pub(super) fn has_any(file: &File) -> bool {
    if file.alone().any(|event| !event.is("STATUS", "CANCELLED")) {
        return true;
    }
    let Some(whole) = file.whole() else {
        return false;
    };
    let zones = Zones::of(&file.calendar);
    let Some(times) = times::Times::of(whole, &zones).filter(|_| is_repeating(whole)) else {
        return true;
    };
    let Some(every) = times.every() else {
        return true;
    };
    let gone = file
        .alone()
        .filter_map(|event| zones.when(event.get("RECURRENCE-ID")?));
    let gone = times::Among::new(gone, times.zone);
    !every.into_iter().all(|at| gone.has(at))
}

/// The user's own answer, on the line that names them.
pub(super) fn answer(
    event: &mut Component,
    answer: Answer,
    is_own: impl Fn(&Line) -> bool,
) -> Result<()> {
    // The server is not the one that tells the organizer.
    let organizer = event.get("ORGANIZER").ok_or(NotAllowed)?;
    if organizer
        .param("SCHEDULE-AGENT")
        .is_some_and(|who| !who.eq_ignore_ascii_case("SERVER"))
    {
        return Err(NotAllowed.into());
    }
    let mut lines = event.lines.iter_mut();
    let own = lines.find(|line| line.name == "ATTENDEE" && is_own(line));
    let own = own.ok_or(NotAllowed)?;
    own.set_param("PARTSTAT", status(answer));
    own.unset_param("RSVP");
    touch(event, false);
    Ok(())
}

fn status(answer: Answer) -> &'static str {
    match answer {
        Answer::Waiting => "NEEDS-ACTION",
        Answer::Yes => "ACCEPTED",
        Answer::Maybe => "TENTATIVE",
        Answer::No => "DECLINED",
    }
}

/// Whether its notes are no more than the text that is read of them.
pub(super) fn notes_are_text(event: &Component) -> bool {
    let has_other_look = event.get("X-ALT-DESC").is_some()
        || event.get("STYLED-DESCRIPTION").is_some()
        || event
            .get("DESCRIPTION")
            .is_some_and(|line| line.param("ALTREP").is_some());
    !has_other_look && google::is_plain(&event.said("DESCRIPTION"))
}

/// How long before `start` an alarm goes off, in minutes. `None` for one that is not before.
fn before(alarm: &Component, start: When) -> Option<u32> {
    if alarm.is("ACTION", "NONE") {
        return None;
    }
    let trigger = alarm.get("TRIGGER")?;
    let ahead = if trigger.is("VALUE", "DATE-TIME") {
        let When::At(at) = Zones::default().when(trigger)? else {
            return None;
        };
        start.moment().to_utc() - at
    } else if trigger.is("RELATED", "END") {
        return None;
    } else {
        -times::duration(&trigger.value)?
    };
    u32::try_from(ahead.num_minutes())
        .ok()
        .filter(|_| ahead >= Duration::zero())
}

/// The last of its reminders before it starts.
pub(super) fn reminder(event: &Component, start: When) -> Option<u32> {
    event
        .children("VALARM")
        .filter_map(|alarm| before(alarm, start))
        .min()
}

/// Puts the reminder shown at `chosen`, told the way it was: an email stays an email. With
/// none chosen, none is left: another would still go off.
fn remind(event: &mut Component, start: When, chosen: Option<u32>) {
    let Some(minutes) = chosen else {
        return event.inside.retain(|inside| inside.name != "VALARM");
    };
    let is_shown = |alarm: &Component| alarm.is("ACTION", "DISPLAY") || alarm.is("ACTION", "AUDIO");
    let all = event.inside.iter().enumerate();
    let last = all
        .filter(|(_, inside)| inside.name == "VALARM")
        .filter_map(|(i, alarm)| Some((before(alarm, start)?, !is_shown(alarm), i)))
        .min();
    let trigger = Line::new("TRIGGER", format!("-PT{minutes}M"));
    if let Some((_, _, at)) = last {
        let mut was = event.inside.remove(at);
        if !was.is("ACTION", "DISPLAY") {
            was.set(trigger);
            // It has not gone off yet at its new time, and is no longer its calendar's own.
            was.unset(&[
                "ACKNOWLEDGED",
                "X-APPLE-DEFAULT-ALARM",
                "X-APPLE-LOCAL-DEFAULT-ALARM",
            ]);
            return event.inside.push(was);
        }
    }
    let title = event.said("SUMMARY");
    let mut alarm = Component::new("VALARM");
    alarm.lines.push(Line::new("ACTION", "DISPLAY"));
    alarm.lines.push(trigger);
    let title = if title.trim().is_empty() {
        "Reminder"
    } else {
        title.trim()
    };
    alarm.lines.push(Line::text("DESCRIPTION", title));
    event.inside.push(alarm);
}

/// Who writes, and whether the server tells the guests.
pub(super) struct Writer<'a> {
    pub own: Option<&'a str>,
    pub sends: bool,
}

impl Writer<'_> {
    /// The file of a new event.
    pub fn made(&self, draft: &Draft) -> Result<Component> {
        let now = stamp(Utc::now());
        let mut event = Component::new("VEVENT");
        event.lines.extend([
            Line::new("UID", &draft.key[..]),
            Line::new("DTSTAMP", now.clone()),
            Line::new("CREATED", now),
        ]);
        let changes = Changes {
            title: Some(&draft.title),
            times: Some((draft.start, draft.end)),
            place: Some(&draft.place),
            notes: Some(&draft.notes),
            reminder: draft.reminder.map(Some),
            free: draft.free.then_some(true),
            marked_private: draft.marked_private.then_some(true),
            invited: draft.guests.iter().collect(),
            ..Changes::default()
        };
        self.apply(&mut event, &changes, &Zones::default())?;
        event.set(Line::new("SEQUENCE", "0"));
        if let Some(repeat) = &draft.repeat {
            let rule = repeat.rule(draft.start, super::Service::CalDav);
            event.lines.push(Line::new("RRULE", rule));
        }
        let mut calendar = Component::new("VCALENDAR");
        calendar.lines.push(Line::new("VERSION", "2.0"));
        calendar.lines.push(Line::new("PRODID", MADE_BY));
        calendar.inside.push(event);
        Ok(calendar)
    }

    /// Writes `changes` in `event`.
    pub fn apply(&self, event: &mut Component, changes: &Changes, zones: &Zones) -> Result<()> {
        if !changes.invited.is_empty() && !self.sends {
            return Err(NotAllowed.into());
        }
        if let Some(title) = changes.title {
            event.set_text("SUMMARY", title);
        }
        if let Some((start, end)) = changes.times {
            let was = event.get("DTSTART").cloned();
            let was_end = event.get("DTEND").cloned().or(was.clone());
            event.unset(&["DURATION"]);
            event.set(timed("DTSTART", start, was.as_ref(), zones));
            event.set(timed("DTEND", end, was_end.as_ref(), zones));
            ask_again(event);
        }
        if let Some(place) = changes.place {
            event.set_text("LOCATION", place);
            // Where that was on a map.
            event.unset(&["GEO", "X-APPLE-STRUCTURED-LOCATION"]);
        }
        if let Some(notes) = changes.notes {
            if !notes_are_text(event) {
                return Err(NotAllowed.into());
            }
            event.set_text("DESCRIPTION", notes);
        }
        if let Some(free) = changes.free {
            event.set(Line::new(
                "TRANSP",
                if free { "TRANSPARENT" } else { "OPAQUE" },
            ));
        }
        if let Some(is_private) = changes.marked_private {
            event.set(Line::new(
                "CLASS",
                if is_private { "PRIVATE" } else { "PUBLIC" },
            ));
        }
        if let Some(chosen) = changes.reminder {
            let start =
                times::span(event, zones).ok_or_else(|| anyhow!("an event without a start"))?;
            remind(event, start.0, chosen);
        }
        event.lines.retain(|line| {
            let is_gone = |gone: &&str| same_address(gone, &person(line).email);
            line.name != "ATTENDEE" || !changes.uninvited.iter().any(is_gone)
        });
        for guest in &changes.invited {
            self.invite(event, guest)?;
        }
        touch(event, changes.concern_guests());
        Ok(())
    }

    fn invite(&self, event: &mut Component, guest: &Guest) -> Result<()> {
        if !crate::mail::is_address(&guest.email) {
            return Err(NotAllowed.into());
        }
        let own = self.own.ok_or(NotAllowed)?;
        let mail = |email: &str| format!("mailto:{}", email.trim());
        // It becomes a meeting, and the user its organizer.
        if event.get("ORGANIZER").is_none() {
            event.lines.push(Line::new("ORGANIZER", mail(own)));
            let is_there = event
                .all("ATTENDEE")
                .any(|line| same_address(&person(line).email, own));
            if !is_there {
                event.lines.push(
                    Line::new("ATTENDEE", mail(own))
                        .with("CUTYPE", "INDIVIDUAL")
                        .with("PARTSTAT", "ACCEPTED"),
                );
            }
        }
        let role = if guest.optional {
            "OPT-PARTICIPANT"
        } else {
            "REQ-PARTICIPANT"
        };
        let mut lines = event.lines.iter_mut();
        let known = lines.find(|line| {
            line.name == "ATTENDEE" && same_address(&person(line).email, &guest.email)
        });
        if let Some(known) = known {
            known.set_param("ROLE", role);
            return Ok(());
        }
        let mut line = Line::new("ATTENDEE", mail(&guest.email))
            .with("CUTYPE", "INDIVIDUAL")
            .with("ROLE", role)
            .with("PARTSTAT", "NEEDS-ACTION")
            .with("RSVP", "TRUE");
        if !guest.name.trim().is_empty() {
            line.set_param("CN", guest.name.trim());
        }
        event.lines.push(line);
        Ok(())
    }
}

/// What of `changes` to a series goes for one time of it changed alone too: where `was`, that
/// time, had what the `whole` had.
pub(super) fn as_whole<'a>(changes: &Changes<'a>, was: &Event, whole: &Event) -> Changes<'a> {
    let is_there = |email: &str| was.guests.iter().any(|one| same_address(&one.email, email));
    Changes {
        title: changes.title.filter(|_| was.title == whole.title),
        times: None,
        place: changes.place.filter(|_| was.place == whole.place),
        notes: changes.notes.filter(|_| was.notes == whole.notes),
        reminder: changes.reminder.filter(|_| was.reminder == whole.reminder),
        color: None,
        free: changes.free.filter(|_| was.free == whole.free),
        marked_private: changes
            .marked_private
            .filter(|_| was.marked_private == whole.marked_private),
        invited: changes.invited.clone(),
        uninvited: changes
            .uninvited
            .iter()
            .copied()
            .filter(|email| is_there(email))
            .collect(),
    }
}

/// Describes each time zone that is named and not described yet, as the standard asks.
pub(super) fn describe_zones(calendar: &mut Component) {
    let (mut named, mut first): (Vec<String>, i32) = (Vec::new(), i32::MAX);
    for line in calendar.children("VEVENT").flat_map(|event| &event.lines) {
        let Some(name) = line.param("TZID") else {
            continue;
        };
        if let Some(year) = line.value.get(..4).and_then(|year| year.parse().ok()) {
            first = first.min(year);
        }
        let is_described = calendar
            .children("VTIMEZONE")
            .any(|zone| zone.said("TZID") == name);
        if !is_described && !named.contains(&name) {
            named.push(name);
        }
    }
    let usual = Utc::now().year();
    // From the year before, for an event before that year's first change of clock.
    let year = if first == i32::MAX {
        usual
    } else {
        first.clamp(1970, usual + 50)
    } - 1;
    for name in named {
        // One nobody knows was not described by whoever wrote it either.
        if let Ok(zone) = name.parse::<Tz>() {
            calendar.inside.insert(0, times::described(zone, year));
        }
    }
}

/// Asks when `people` are busy.
pub(super) fn asks_busy(
    own: &str,
    people: &[String],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> String {
    let mut asks = Component::new("VFREEBUSY");
    asks.lines.extend([
        Line::new("UID", Draft::new_key()),
        Line::new("DTSTAMP", stamp(Utc::now())),
        Line::new("DTSTART", stamp(from)),
        Line::new("DTEND", stamp(to)),
        Line::new("ORGANIZER", format!("mailto:{own}")),
    ]);
    let people = people.iter().filter(|email| crate::mail::is_address(email));
    asks.lines
        .extend(people.map(|email| Line::new("ATTENDEE", format!("mailto:{}", email.trim()))));
    let mut calendar = Component::new("VCALENDAR");
    calendar.lines.extend([
        Line::new("VERSION", "2.0"),
        Line::new("PRODID", MADE_BY),
        Line::new("METHOD", "REQUEST"),
    ]);
    calendar.inside.push(asks);
    calendar.write()
}

/// When someone is busy, as their server answers it.
pub(super) fn busy_in(text: &str, asked: Span) -> Seen {
    let Ok(calendar) = Component::parse(text) else {
        return Seen::Unread;
    };
    let Some(said) = calendar.children("VFREEBUSY").next() else {
        return Seen::Unread;
    };
    let zones = Zones::of(&calendar);
    let one = |line: &Line, period: &str| -> Option<Span> {
        let (from, to) = period.split_once('/')?;
        let at = |text: &str| {
            let mut line = line.clone();
            line.value = text.trim().into();
            match zones.when(&line)? {
                When::At(at) => Some(at),
                When::Day(_) => None,
            }
        };
        let from = at(from)?;
        Some((from, at(to).or_else(|| Some(from + times::duration(to)?))?))
    };
    let lines = said
        .all("FREEBUSY")
        .filter(|line| !line.is("FBTYPE", "FREE"));
    let spans = lines.flat_map(|line| {
        let periods = line
            .value
            .split(',')
            .filter(|period| !period.trim().is_empty());
        periods.map(|period| one(line, period)).collect::<Vec<_>>()
    });
    Seen::of(spans, asked)
}
