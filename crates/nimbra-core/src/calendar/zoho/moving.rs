//! Zoho's own move, between the user's own calendars: it does not take shared ones. An event's
//! reminders do not go with it: they are written again where it is. What it
//! does to a time of a repeating event that was changed on its own is not documented, so
//! those stay. Zoho has no name of ours for a new event: a copy whose answer got lost is not
//! looked for, as one that only looks the same could be another.

use super::super::moving::{Halfway, Stays, Ways, is_as_seen, is_blank, is_only_text};
use super::*;

/// The longest place and notes Zoho documents that it takes.
const LONGEST_PLACE: usize = 255;
const LONGEST_NOTES: usize = 10_000;

impl Zoho {
    pub(super) fn ways_of(&self, event: &Event) -> Result<Ways> {
        let (known, _) = self.now(event, None)?;
        is_as_seen(event, &known)?;
        let now = self.alone(event, event.original)?;
        if is_deleted(&now) {
            return Err(Gone.into());
        }
        names_groups(&now)?;
        let invited = now["attendees"].as_array().into_iter().flatten();
        if !known.mine || !self.others(invited.chain(in_groups(&now))).is_empty() {
            return Ok(Ways::none(Stays::Guests));
        }
        if event.series.is_some() || !is_blank(&now["rrule"]) || !is_blank(&now["repeat"]) {
            return Ok(Ways::none(Stays::Repeats));
        }
        Ok(Ways {
            moved: None,
            copied: lost(&now, &known),
        })
    }

    pub(super) fn moved(&self, event: &Event, calendar: &str) -> Result<Event> {
        let was = self.alone(event, None)?;
        if was.is_null() {
            return Err(anyhow!("Zoho did not say what the event is"));
        }
        self.1.forget();
        let answer = self.0.ask(
            "POST",
            &Self::path(&event.calendar, &event.uid),
            &[("destinationcaluid", calendar)],
            &[],
            None,
        );
        let moved = Event {
            calendar: calendar.to_string(),
            ..event.clone()
        };
        let moved = match answer {
            // Not asked again: whether it is there now is read.
            Err(error) if error.is::<Unsure>() => match self.now(&moved, None) {
                Ok(_) => moved,
                Err(_) => return Err(Unsure.into()),
            },
            Err(error) => return Err(error),
            Ok(answer) => match answer["events"][0]["uid"].as_str() {
                Some(uid) => Event {
                    id: uid.to_string(),
                    uid: uid.to_string(),
                    ..moved
                },
                None => return Err(Unsure.into()),
            },
        };
        match self.put_back(&moved, &was) {
            Ok(now) => Ok(self.as_there(&moved, &now)),
            Err(_) => {
                let there = self.alone(&moved, None).unwrap_or_default();
                Err(Halfway::NotWritten(self.as_there(&moved, &there).into()).into())
            }
        }
    }

    /// Writes again what the move took from `was`, if anything, and gives what is there then.
    fn put_back(&self, moved: &Event, was: &Value) -> Result<Value> {
        let there = || match self.alone(moved, None)? {
            Value::Null => Err(anyhow!("Zoho did not say what the event is")),
            now => Ok(now),
        };
        twice(|| {
            let now = there()?;
            let Some(mut data) = taken(was, &now) else {
                return Ok(now);
            };
            data["uid"] = json!(moved.uid);
            self.change("PATCH", &Self::path(&moved.calendar, &moved.uid), &data)?;
            let now = there()?;
            match taken(was, &now) {
                None => Ok(now),
                Some(_) => Err(anyhow!("Zoho did not keep all of the event")),
            }
        })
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
        // What Zoho does not say is as it was.
        let or = |is_said: bool, there: bool, was: bool| if is_said { there } else { was };
        Event {
            reminder: there.reminder,
            free: or(there.can_set_free, there.free, moved.free),
            marked_private: or(
                there.can_set_private,
                there.marked_private,
                moved.marked_private,
            ),
            can_set_free: there.can_set_free,
            can_set_private: there.can_set_private,
            ..moved.clone()
        }
    }

    pub(super) fn copied(&self, calendar: &str, draft: &Draft) -> Result<Event> {
        if draft.place.chars().count() > LONGEST_PLACE
            || draft.notes.chars().count() > LONGEST_NOTES
        {
            return Err(NotAllowed.into());
        }
        let data = made(draft);
        let path = format!("/calendars/{}/events", segment(calendar));
        let answer = self.change("POST", &path, &data)?;
        let copy = self.changed(calendar, &answer).map_err(|_| Unsure)?;
        Ok(self.with_kept(copy, draft, &answer))
    }
}

/// What `was` had and does not have `now`, as Zoho takes it.
fn taken(was: &Value, now: &Value) -> Option<Value> {
    let (free, is_free) = (number(&was["transparency"]), number(&now["transparency"]));
    let is_free_kept = free.is_none() || is_free.is_none() || free == is_free;
    let (private, is_private) = (was["isprivate"].as_bool(), now["isprivate"].as_bool());
    let is_private_kept = private.is_none() || is_private.is_none() || private == is_private;
    let is_kept = sorted(&was["reminders"]) == sorted(&now["reminders"]);
    if is_kept && is_free_kept && is_private_kept {
        return None;
    }
    let mut data = json!({});
    // The reminders are said whatever changes, and none is not to name them.
    write(&mut data, &Changes::default(), was, &[]);
    if !is_free_kept {
        data["transparency"] = json!(free);
    }
    if !is_private_kept {
        data["isprivate"] = json!(private);
    }
    Some(data)
}

/// Reminders in an order of their own, by the one name for a notification.
fn sorted(reminders: &Value) -> Vec<(String, Option<i64>)> {
    let all = reminders.as_array().into_iter().flatten();
    let mut all: Vec<_> = all
        .map(|one| {
            let action = match text(&one["action"]) {
                name if name == "notification" => "popup".into(),
                name => name,
            };
            (action, number(&one["minutes"]))
        })
        .collect();
    all.sort();
    all
}

/// What a copy of `item` would not have. Files and a colour that Zoho says nothing of count
/// as there.
fn lost(item: &Value, known: &Event) -> Option<Stays> {
    let is_met = !matches!(item["conference"].as_str(), None | Some("" | "none"))
        || !is_blank(&item["conference_data"])
        || !is_blank(&item["app_data"])
        || !is_blank(&item["conf_data"]);
    let is_text = text(&item["description"]) == known.notes
        && item["richtext_description"]
            .as_str()
            .is_none_or(|html| is_only_text(html, !known.notes.is_empty()));
    let is_one = match item["reminders"].as_array().map(Vec::as_slice) {
        None | Some([]) => true,
        // After its start, it cannot be told from one before.
        Some([one]) => {
            matches!(one["action"].as_str(), Some("popup" | "notification"))
                && number(&one["minutes"]).is_some_and(|minutes| minutes <= 0)
        }
        Some(_) => false,
    };
    let is_kept = is_one
        && is_blank(&item["url"])
        && matches!(item["etype"].as_str(), None | Some("EVENT"))
        && text(&item["title"]) == known.title
        && text(&item["location"]) == known.place
        && item["dateandtime"]["timezone"]
            .as_str()
            .is_none_or(|there| there == zone());
    if item["has_attachment"] != false || !is_blank(&item["attach"]) {
        Some(Stays::Files)
    } else if item["color"].is_null() || !is_blank(&item["color"]) {
        Some(Stays::Color)
    } else if is_met {
        Some(Stays::Video)
    } else if !is_text {
        Some(Stays::Notes)
    } else if !is_kept {
        Some(Stays::Details)
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
