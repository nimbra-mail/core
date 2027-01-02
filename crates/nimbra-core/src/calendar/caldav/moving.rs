//! An event put on another calendar of the server: its file goes there whole, with every time
//! of a series and all that other apps keep in it.

use std::collections::HashSet;

use anyhow::Result;

use super::super::Changed;
use super::super::moving::{Halfway, Stays, Ways, is_as_seen};
use super::*;

impl CalDav {
    pub(super) fn ways_of(&self, event: &Event) -> Result<Ways> {
        let home = self.home()?;
        let id = Times::This.id_of(event)?;
        let (path, at) = place_of(id)?;
        let file = self.file_of(&home, event, path)?;
        let reader = self.reader(&home, &event.calendar);
        let known = reader.find(&file, id)?;
        is_as_seen(event, &known)?;
        let is_other = |line: &Line| !reader.is_own(&person(line).email);
        let events = file.calendar.children("VEVENT");
        let mut guests = events.flat_map(|event| event.all("ATTENDEE"));
        if !known.mine || guests.any(is_other) {
            return Ok(Ways::none(Stays::Guests));
        }
        Ok(match file.whole() {
            // One time of a series that is not there.
            None => Ways::none(Stays::Kind),
            Some(_) if at.is_some() => Ways {
                moved: None,
                copied: Some(Stays::Repeats),
            },
            Some(_) if file.repeats() => return Err(Changed.into()),
            Some(whole) => Ways {
                moved: None,
                copied: lost(whole, &known),
            },
        })
    }

    pub(super) fn moved(&self, event: &Event, calendar: &str) -> Result<Event> {
        let home = self.home()?;
        let (path, _) = place_of(&event.id)?;
        let file = self.file_of(&home, event, path)?;
        is_still_once(event, &file)?;
        let name = path.rsplit('/').next().unwrap_or_default();
        let there = format!("{}/{name}", calendar.trim_end_matches('/'));
        let to = home.dav.url(&there).ok_or(NotAllowed)?;
        let headers = [
            ("Destination", to.as_str()),
            ("Overwrite", "F"),
            ("If-Match", file.version()?),
        ];
        let answer = home.dav.ask("MOVE", path, &headers, None).map(drop);
        self.scanned.forget();
        let moved = Event {
            id: event.id.replacen(path, &there, 1),
            series: event.series.as_ref().map(|_| there.clone()),
            calendar: calendar.to_string(),
            ..event.clone()
        };
        // The same event, with all it has.
        let is_there = || -> Result<bool> {
            let copy = self.file(&home, calendar, &there)?;
            Ok(copy.uid() == file.uid() && copy.has_all_of(&file.calendar))
        };
        let is_refused = match answer {
            // Some refuse as a server that has a problem does, when they know themselves by
            // another name than the user does. Still here and not there, it was not moved.
            Err(error) if error.is::<Unsure>() => match is_there() {
                Ok(true) => match self.file(&home, &event.calendar, path) {
                    Err(gone) if gone.is::<Gone>() => false,
                    Ok(_) => return Err(Halfway::Both(moved.into()).into()),
                    Err(_) => return Err(Halfway::MaybeBoth(moved.into()).into()),
                },
                Ok(false) => return Err(Unsure.into()),
                Err(gone) if gone.is::<Gone>() => {
                    let here = self
                        .file(&home, &event.calendar, path)
                        .map_err(|_| Unsure)?;
                    if here.etag != file.etag {
                        return Err(Unsure.into());
                    }
                    true
                }
                Err(_) => return Err(Unsure.into()),
            },
            Err(error) if error.is::<NotAllowed>() => true,
            answer => {
                answer?;
                false
            }
        };
        if is_refused {
            // Not every server moves: the same file is put there, then taken from here.
            let version = [("If-None-Match", "*")];
            let text = file.calendar.write();
            let body = Some((CALENDAR, text.as_str()));
            home.dav.ask("PUT", &there, &version, body)?;
            // Nothing is taken from here until all of it is seen there.
            match is_there() {
                Ok(true) => {}
                Ok(false) => return Err(Halfway::Both(moved.into()).into()),
                Err(_) => return Err(Unsure.into()),
            }
            self.drop_file(&home, &event.calendar, &file)
                .map_err(|_| Halfway::Both(moved.clone().into()))?;
        }
        // It is there: read when it can be.
        let now = self.file(&home, calendar, &there).ok();
        let now = now.and_then(|file| self.reader(&home, calendar).find(&file, &moved.id).ok());
        Ok(now.unwrap_or(moved))
    }
}

impl File {
    /// Whether it has every event of `sent` with all that each says. More is no matter, nor
    /// is another way to write the same: servers add their own, and order it as they like.
    pub(super) fn has_all_of(&self, sent: &Component) -> bool {
        let (here, there) = (Zones::of(&self.calendar), Zones::of(sent));
        let which = |event: &Component, zones: &Zones| {
            let named = event.get("RECURRENCE-ID");
            named.map(|line| zones.when(line).ok_or(line.value.clone()))
        };
        let mut sent = sent.inside.iter().filter(|one| one.name != "VTIMEZONE");
        sent.all(|sent| {
            let mut all = self.calendar.children(&sent.name);
            let is_it = |one: &&Component| which(one, &here) == which(sent, &there);
            all.find(is_it)
                .is_some_and(|copy| says_all(copy, &here, sent, &there))
        })
    }
}

/// Whether `copy` says all that `sent` does.
fn says_all(copy: &Component, here: &Zones, sent: &Component, there: &Zones) -> bool {
    let said = |event: &Component, zones: &Zones| -> HashSet<Said> {
        event.lines.iter().flat_map(|l| said(l, zones)).collect()
    };
    let (is, was) = (said(copy, here), said(sent, there));
    was.is_subset(&is)
        && sent.inside.iter().all(|sent| {
            let mut all = copy.children(&sent.name);
            all.any(|copy| says_all(copy, here, sent, there))
        })
}

/// Something a line says: its name, its value, and one of its parameters or `""`.
type Said = (String, String, String);

fn said(line: &Line, zones: &Zones) -> Vec<Said> {
    /// Written anew by whoever keeps the file.
    const ITS_OWN: [&str; 4] = ["DTSTAMP", "CREATED", "LAST-MODIFIED", "SEQUENCE"];
    /// As it is when nothing is said: some servers say nothing then.
    const USUAL: [(&str, &str); 3] = [
        ("TRANSP", "OPAQUE"),
        ("CLASS", "PUBLIC"),
        ("STATUS", "CONFIRMED"),
    ];
    let value = line.value.trim();
    let is_usual =
        |(name, usual): &(&str, &str)| line.name == *name && value.eq_ignore_ascii_case(usual);
    if value.is_empty() || USUAL.iter().any(is_usual) {
        return Vec::new();
    }
    let plain = |value: String| (line.name.clone(), value, String::new());
    match line.name.as_str() {
        name if ITS_OWN.contains(&name) => Vec::new(),
        "DTSTART" | "DTEND" | "RECURRENCE-ID" | "EXDATE" | "RDATE" => {
            let whens: Vec<When> = zones.whens(line).collect();
            match whens.len() == line.value.split(',').count() && !line.value.contains('/') {
                true => whens.iter().map(|at| plain(format!("{at:?}"))).collect(),
                false => vec![plain(line.value.clone())],
            }
        }
        "RRULE" | "EXRULE" => {
            let mut parts: Vec<&str> = line.value.trim().split(';').collect();
            parts.sort_unstable();
            vec![plain(parts.join(";").to_ascii_uppercase())]
        }
        "TRIGGER" | "DURATION" => {
            let lasts = times::duration(&line.value).map(|lasts| format!("{lasts}"));
            vec![plain(lasts.unwrap_or_else(|| line.value.clone()))]
        }
        "ORGANIZER" | "ATTENDEE" => vec![plain(person(line).email.to_ascii_lowercase())],
        _ => {
            let params = line.params().map(|name| {
                let param = format!("{name}={}", line.param(name).unwrap_or_default());
                (line.name.clone(), line.said(), param)
            });
            params.chain([plain(line.said())]).collect()
        }
    }
}

/// What a copy of `event` would not have. Anything it says that is not known here counts,
/// but for what apps write for themselves.
fn lost(event: &Component, known: &Event) -> Option<Stays> {
    let is_alarm = |inside: &Component| inside.name == "VALARM";
    let alarms: Vec<&Component> = event.inside.iter().filter(|one| is_alarm(one)).collect();
    if alarms.len() > 1 || event.inside.len() > alarms.len() {
        return Some(Stays::Details);
    }
    if !alarms.is_empty() && known.reminder.is_none() {
        return Some(Stays::Details);
    }
    event.lines.iter().find_map(|line| {
        let (is_kept, or) = match line.name.as_str() {
            "ATTACH" => (false, Stays::Files),
            "CONFERENCE" | "X-GOOGLE-CONFERENCE" => (false, Stays::Video),
            "DESCRIPTION" => {
                let is_whole = change::notes_are_text(event) && line.said().trim() == known.notes;
                (is_whole, Stays::Notes)
            }
            "X-ALT-DESC" | "STYLED-DESCRIPTION" => (false, Stays::Notes),
            "COLOR" => (false, Stays::Color),
            "STATUS" => (line.value.eq_ignore_ascii_case("CONFIRMED"), Stays::Details),
            "SUMMARY" => (line.said().trim() == known.title, Stays::Details),
            "LOCATION" => (line.said().trim() == known.place, Stays::Details),
            "UID" | "DTSTAMP" | "CREATED" | "LAST-MODIFIED" | "SEQUENCE" | "DTSTART" | "DTEND"
            | "DURATION" | "TRANSP" | "CLASS" | "ORGANIZER" | "ATTENDEE" => (true, Stays::Details),
            name => (
                name.starts_with("X-") || line.value.trim().is_empty(),
                Stays::Details,
            ),
        };
        (!is_kept).then_some(or)
    })
}
