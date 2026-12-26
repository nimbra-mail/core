//! Microsoft Graph has no move for an event: it is only ever copied.

use super::super::Changed;
use super::super::moving::{Stays, Ways, is_as_seen, is_blank, is_only_text};
use super::*;

/// What a copy would have to have too, besides `FIELDS`.
const MORE: &str = "hasAttachments,categories,importance,locations,originalEndTimeZone,recurrence";

impl Microsoft {
    pub(super) fn ways_of(&self, event: &Event) -> Result<Ways> {
        let path = path(Times::This.id_of(event)?);
        let fields = format!("{FIELDS},{MORE}");
        let now = self
            .0
            .ask("GET", &path, &[("$select", &fields)], &READ, None)?;
        let known = self.there(&event.calendar, &now)?;
        is_as_seen(event, &known)?;
        names_guests(&now)?;
        let mut guests = now["attendees"].as_array().into_iter().flatten();
        let is_other =
            |guest: &Value| !same_address(&text(&guest["emailAddress"]["address"]), &self.0.email);
        if !known.mine || guests.any(is_other) {
            return Ok(Ways::none(Stays::Guests));
        }
        if now["type"] != "singleInstance" || !now["recurrence"].is_null() {
            return Ok(Ways::none(Stays::Repeats));
        }
        if let Some(lost) = lost(&now, &known) {
            return Ok(Ways::none(lost));
        }
        let is_text = self.is_text(&path, &known.notes)?;
        Ok(Ways {
            moved: Some(Stays::Details),
            copied: (!is_text).then_some(Stays::Notes),
        })
    }

    /// Whether the notes of the event at `path` are no more than `read`: asked for as text,
    /// they do not say what else is in them.
    pub(super) fn is_text(&self, path: &str, read: &str) -> Result<bool> {
        let html = [("Prefer", "outlook.body-content-type=\"html\"")];
        let whole = self
            .0
            .ask("GET", path, &[("$select", "body")], &html, None)?;
        let body = &whole["body"];
        Ok(body["contentType"] == "text"
            || body["content"]
                .as_str()
                .is_some_and(|html| is_only_text(html, !read.is_empty())))
    }

    /// `NotAllowed` when notes would be written over that are more than their text, or that
    /// hold what makes `item` an online meeting.
    pub(super) fn can_write(&self, changes: &Changes, item: &Value, known: &Event) -> Result<()> {
        let is_met = item["isOnlineMeeting"] == true;
        match changes.notes.is_none()
            || (!is_met && self.is_text(&path(&known.id), &known.notes)?)
        {
            true => Ok(()),
            false => Err(NotAllowed.into()),
        }
    }

    pub(super) fn copied(&self, calendar: &str, draft: &Draft) -> Result<Event> {
        let body = made(draft)?;
        let path = format!("/calendars/{}/events", segment(calendar));
        let ask = || self.0.ask("POST", &path, &[], &READ, Some(&body));
        let is_lost = |error: &anyhow::Error| error.is::<Unsure>() || error.is::<Changed>();
        let answer = match ask() {
            // Asked twice by the same name, it is made once. An event that only looks the
            // same is not it: the user can have one there.
            Err(error) if is_lost(&error) => match ask() {
                Err(_) => self.named(calendar, draft).ok_or(Unsure)?,
                answer => answer?,
            },
            answer => answer?,
        };
        let copy = self.readable(calendar, &answer).map_err(|_| Unsure)?;
        Ok(self.with_kept(copy, draft, &answer))
    }

    /// The event `draft` was made into, by the name it was asked for by.
    fn named(&self, calendar: &str, draft: &Draft) -> Option<Value> {
        let (from, to) = around_first(draft.start);
        let answer = self.0.ask(
            "GET",
            &format!("/calendars/{}/calendarView", segment(calendar)),
            &[
                ("startDateTime", &stamp(from)),
                ("endDateTime", &stamp(to)),
                ("$select", &format!("{FIELDS},transactionId")),
                ("$top", "250"),
            ],
            &READ,
            None,
        );
        let answer = answer.ok()?;
        let mut events = answer["value"].as_array()?.iter();
        events
            .find(|item| item["transactionId"] == draft.key.as_str())
            .cloned()
    }
}

/// What a copy of `item` would not have. What Graph does not say counts as there.
fn lost(item: &Value, known: &Event) -> Option<Stays> {
    let is_here = |zone: &Value| {
        let zone = text(zone);
        let is_utc = ["", "UTC", "tzone://Microsoft/Utc"].contains(&zone.as_str());
        is_utc || here().is_some_and(|here| here == zone || zones::windows(&zone) == Some(here))
    };
    let is_named = |place: &Value| {
        let more = [
            "address",
            "coordinates",
            "locationEmailAddress",
            "locationUri",
        ];
        more.iter().all(|more| is_blank(&place[more]))
    };
    let places = item["locations"].as_array().map_or(&[][..], Vec::as_slice);
    let is_kept = item["importance"] == "normal"
        && matches!(item["sensitivity"].as_str(), Some("normal" | "private"))
        && matches!(item["showAs"].as_str(), Some("busy" | "free"))
        && places.len() <= 1
        && places.iter().chain([&item["location"]]).all(is_named)
        && text(&item["subject"]) == known.title
        && text(&item["location"]["displayName"]) == known.place
        && is_here(&item["originalStartTimeZone"])
        && is_here(&item["originalEndTimeZone"]);
    let is_met = item["isOnlineMeeting"] != false
        || !is_blank(&item["onlineMeeting"])
        || !is_blank(&item["onlineMeetingUrl"]);
    if item["hasAttachments"] != false {
        Some(Stays::Files)
    } else if !is_blank(&item["categories"]) {
        Some(Stays::Color)
    } else if is_met {
        Some(Stays::Video)
    } else if text(&item["body"]["content"]).replace("\r\n", "\n") != known.notes {
        Some(Stays::Notes)
    } else if !is_kept {
        Some(Stays::Details)
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
