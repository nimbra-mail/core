//! Google's own move (`events.move`). It changes the organizer to the calendar the event goes
//! to, takes a repeating event whole, and only events of the ordinary kind. Its reminders do
//! not go with it: they are written again where it is.

use super::super::Changed;
use super::super::moving::{Halfway, Stays, Ways, is_as_seen, is_blank};
use super::*;

impl Google {
    pub(super) fn ways_of(&self, event: &Event) -> Result<Ways> {
        let id = Times::This.id_of(event)?;
        let now = self.0.get(&Self::event_path(&event.calendar, id), &[])?;
        let known = self.again(event, &now)?;
        is_as_seen(event, &known)?;
        if !known.mine || has_others(&now) {
            return Ok(Ways::none(Stays::Guests));
        }
        if !is_ordinary(&now) {
            return Ok(Ways::none(Stays::Kind));
        }
        if event.series.is_none() {
            return Ok(Ways {
                moved: None,
                copied: lost(&now, &known),
            });
        }
        Ok(Ways {
            moved: self.keeps_series(event)?,
            copied: Some(Stays::Repeats),
        })
    }

    /// What keeps a repeating event where it is: any of its times can have guests of its own.
    fn keeps_series(&self, event: &Event) -> Result<Option<Stays>> {
        let answer = self.0.get(
            &format!("/calendars/{}/events", segment(&event.calendar)),
            &[("iCalUID", event.uid.as_str()), ("maxResults", "2500")],
        )?;
        let all = answer["items"].as_array().cloned().unwrap_or_default();
        let id = Times::All.id_of(event)?;
        if !all.iter().any(|item| item["id"] == id) || !answer["nextPageToken"].is_null() {
            return Ok(Some(Stays::Repeats));
        }
        Ok(if all.iter().any(has_others) {
            Some(Stays::Guests)
        } else if !all.iter().all(is_ordinary) {
            Some(Stays::Kind)
        } else {
            None
        })
    }

    pub(super) fn moved(&self, event: &Event, calendar: &str) -> Result<Event> {
        let id = Times::All.id_of(event)?;
        let was = match event.series {
            Some(_) => self.series_of(&event.calendar, &event.uid, id)?,
            None => vec![self.0.get(&Self::event_path(&event.calendar, id), &[])?],
        };
        // It has no guests: there is nobody to tell.
        let answer = self.0.ask(
            "POST",
            &format!("{}/move", Self::event_path(&event.calendar, id)),
            &[("destination", calendar), ("sendUpdates", "none")],
            &[],
            None,
        );
        let now = match answer {
            // Not asked again: it would not be found where it was. It has the same id where
            // it is now.
            Err(error) if error.is::<Unsure>() => {
                let there = self.0.get(&Self::event_path(calendar, id), &[]);
                there
                    .ok()
                    .filter(|now| now["id"] == id && now["status"] != "cancelled")
                    .ok_or(Unsure)?
            }
            answer => answer?,
        };
        let now = now["id"].as_str().unwrap_or(id);
        let moved = Event {
            id: event.id.replacen(id, now, 1),
            series: event.series.as_ref().map(|_| now.to_string()),
            calendar: calendar.to_string(),
            ..event.clone()
        };
        self.all_put_back(&moved, id, &was).map_err(|_| {
            let there = Times::This.id_of(&moved);
            let there = there.and_then(|id| self.0.get(&Self::event_path(calendar, id), &[]));
            Halfway::NotWritten(self.as_there(&moved, &there.unwrap_or_default()).into()).into()
        })
    }

    /// The whole of the repeating event `id`, first, and each of its times changed alone.
    fn series_of(&self, calendar: &str, uid: &str, id: &str) -> Result<Vec<Value>> {
        let answer = self.0.get(
            &format!("/calendars/{}/events", segment(calendar)),
            &[("iCalUID", uid), ("maxResults", "2500")],
        )?;
        if !answer["nextPageToken"].is_null() {
            return Err(self.0.too_long());
        }
        let items = answer["items"].as_array().into_iter().flatten();
        let (whole, others): (Vec<&Value>, Vec<&Value>) = items.partition(|item| item["id"] == id);
        if whole.is_empty() {
            return Err(anyhow!("Google did not say what the series is"));
        }
        let alone = others
            .into_iter()
            .filter(|item| item["recurringEventId"] == id);
        Ok(whole.into_iter().chain(alone).cloned().collect())
    }

    /// `moved` as it is there, once all that the move took from it is written again. `was` is
    /// what it was before, by the id `old`: the whole first, then its times changed alone.
    fn all_put_back(&self, moved: &Event, old: &str, was: &[Value]) -> Result<Event> {
        let (calendar, id) = (&moved.calendar, Times::All.id_of(moved)?);
        let whole = self.put_back(calendar, id, &was[0])?;
        if moved.series.is_none() {
            return Ok(self.as_there(moved, &whole));
        }
        if was.len() > 1 {
            // Read once the whole is as it was, which they can have it from.
            let there = self.series_of(calendar, &moved.uid, id)?;
            for was in &was[1..] {
                let id = text(&was["id"]).replacen(old, id, 1);
                let is_kept = match there.iter().find(|item| item["id"] == id) {
                    Some(now) => self.taken(calendar, was, now)?.is_none(),
                    None => false,
                };
                if !is_kept {
                    self.put_back(calendar, &id, was)?;
                }
            }
        }
        let path = Self::event_path(calendar, Times::This.id_of(moved)?);
        Ok(self.as_there(moved, &self.0.get(&path, &[])?))
    }

    /// Writes again what the move took from `was`, if anything, and gives what is there then.
    fn put_back(&self, calendar: &str, id: &str, was: &Value) -> Result<Value> {
        let path = Self::event_path(calendar, id);
        twice(|| {
            let now = self.0.get(&path, &[])?;
            let Some(taken) = self.taken(calendar, was, &now)? else {
                return Ok(now);
            };
            let tell = [("sendUpdates", "none")];
            let now = self.0.ask("PATCH", &path, &tell, &[], Some(&taken))?;
            match self.taken(calendar, was, &now)? {
                None => Ok(now),
                Some(_) => Err(anyhow!("Google did not keep all of the event")),
            }
        })
    }

    /// What `was` had and does not have `now`, on `calendar`, as Google takes it.
    fn taken(&self, calendar: &str, was: &Value, now: &Value) -> Result<Option<Value>> {
        let mut body = json!({});
        let own = &was["reminders"]["overrides"];
        let is_kept = match (as_the_others(was), as_the_others(now)) {
            (true, is_usual) => is_usual,
            (false, false) => sorted(own) == sorted(&now["reminders"]["overrides"]),
            // Without any, it is as it was where the calendar gives none either.
            (false, true) => is_blank(own) && is_blank(&self.reminders_of(calendar, now)?),
        };
        if !is_kept {
            body["reminders"] = match as_the_others(was) {
                true => json!({"useDefault": true}),
                false => reminders(own.as_array().cloned().unwrap_or_default()),
            };
        }
        let mut names = vec![("transparency", transparency(false))];
        // Google has one for every time of a series.
        if was["recurringEventId"].is_null() {
            names.push(("visibility", visibility(false)));
        }
        for (name, unsaid) in names {
            let before = was[name].as_str().unwrap_or(unsaid);
            if before != now[name].as_str().unwrap_or(unsaid) {
                body[name] = json!(before);
            }
        }
        Ok((body != json!({})).then_some(body))
    }

    /// `moved` with the reminder, and available and private, as `now` has them. When it cannot
    /// be read, no reminder is promised.
    fn as_there(&self, moved: &Event, now: &Value) -> Event {
        let Some(there) = self.read(&moved.calendar, now) else {
            return Event {
                reminder: None,
                ..moved.clone()
            };
        };
        let all = self.reminders_of(&moved.calendar, now);
        Event {
            reminder: REMINDERS.shown(&all.unwrap_or_default()),
            free: there.free,
            marked_private: there.marked_private,
            ..moved.clone()
        }
    }

    pub(super) fn copied(&self, calendar: &str, draft: &Draft) -> Result<Event> {
        let body = self.made(calendar, draft);
        let ask = || {
            self.0.ask(
                "POST",
                &format!("/calendars/{}/events", segment(calendar)),
                &[("sendUpdates", "all")],
                &[],
                Some(&body),
            )
        };
        let is_lost = |error: &anyhow::Error| error.is::<Unsure>() || error.is::<Changed>();
        let answer = match ask() {
            // Asked twice by the same id, it is made once. It is looked for by that id alone.
            Err(error) if is_lost(&error) => match ask() {
                Err(_) => self
                    .0
                    .get(&Self::event_path(calendar, &draft.key), &[])
                    .map_err(|_| Unsure)?,
                answer => answer?,
            },
            answer => answer?,
        };
        let copy = self.readable(calendar, &answer).map_err(|_| Unsure)?;
        Ok(self.with_kept(copy, draft, &answer))
    }
}

/// Someone besides the user is in it, or a room, or Google does not say who is.
fn has_others(item: &Value) -> bool {
    let mut guests = item["attendees"].as_array().into_iter().flatten();
    item["attendeesOmitted"] == true || guests.any(|guest| guest["self"] != true)
}

/// Reminders in an order of their own: Google does not keep the one they were written in.
fn sorted(reminders: &Value) -> Vec<(String, Option<u64>)> {
    let all = reminders.as_array().into_iter().flatten();
    let mut all: Vec<_> = all
        .map(|one| (text(&one["method"]), one["minutes"].as_u64()))
        .collect();
    all.sort();
    all
}

fn is_ordinary(item: &Value) -> bool {
    matches!(item["eventType"].as_str(), None | Some("default"))
}

/// What a copy of `item` would not have. Anything Google says that is not known here counts.
fn lost(item: &Value, known: &Event) -> Option<Stays> {
    let is_here = |time: &Value| is_blank(&time["timeZone"]) || time["timeZone"] == zone();
    let fields = item.as_object()?.iter();
    fields
        .filter(|(_, value)| !is_blank(value))
        .find_map(|(name, value)| {
            let (is_kept, or) = match name.as_str() {
                "kind" | "etag" | "id" | "htmlLink" | "created" | "updated" | "creator"
                | "organizer" | "iCalUID" | "sequence" | "eventType" | "attendees" => return None,
                "attachments" => (false, Stays::Files),
                // The copy is given it too, or it is kept beside one that cannot have it.
                "colorId" => (known.color.is_some(), Stays::Color),
                "eventLabelId" => (false, Stays::Color),
                "conferenceData" | "hangoutLink" => (false, Stays::Video),
                "description" => (text(value) == known.notes, Stays::Notes),
                "summary" => (text(value) == known.title, Stays::Details),
                "location" => (text(value) == known.place, Stays::Details),
                "status" => (value == "confirmed", Stays::Details),
                "visibility" => (value == "default" || value == "private", Stays::Details),
                "transparency" => (value == "opaque" || known.free, Stays::Details),
                "start" | "end" => (is_here(value), Stays::Details),
                "reminders" => (is_one_popup(&value["overrides"]), Stays::Details),
                _ => (false, Stays::Details),
            };
            (!is_kept).then_some(or)
        })
}

fn is_one_popup(reminders: &Value) -> bool {
    match reminders.as_array().map(Vec::as_slice) {
        None | Some([]) => true,
        Some([one]) => one["method"] == "popup",
        Some(_) => false,
    }
}

#[cfg(test)]
mod tests;
