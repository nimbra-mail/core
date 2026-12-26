//! Putting an event on another calendar. Its provider moves it where it can. Elsewhere it is
//! copied, then deleted where it was: only without guests, who would get a cancellation and
//! another invitation, and only when the copy has all there was in it. The copy is certain
//! before anything is deleted, so an event is at worst in both calendars, never in none.

use anyhow::{Result, ensure};
use serde_json::Value;

use super::{
    Calendar, Changed, Draft, Event, Gone, NotAllowed, Provider, Service, Times, Unsure, one_line,
};

/// How an event gets from one calendar to another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    /// Its provider moves it.
    Moved,
    /// It is copied, then deleted.
    Copied,
}

/// The way from `from`, a calendar at `service`, to `to`. Google moves an event between the
/// calendars of one account, as a CalDAV server does, and so does Zoho between the user's own. Microsoft Graph has
/// nothing for it.
pub fn way(service: Service, from: &Calendar, to: &Calendar) -> Way {
    let is_moved = match service {
        Service::Google | Service::CalDav => true,
        Service::Zoho => from.own && to.own,
        Service::Microsoft => false,
    };
    match is_moved && from.account == to.account {
        true => Way::Moved,
        false => Way::Copied,
    }
}

/// Why an event stays in its calendar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stays {
    /// Moved, it has another organizer: its guests would see it, or hear of it.
    Guests,
    /// It repeats, and its provider does not move all of its times together.
    Repeats,
    /// A birthday, focus time, time away: its provider keeps those where they are.
    Kind,
    // What a copy would not have.
    Files,
    Color,
    Video,
    /// Its notes have pictures, links or styles.
    Notes,
    /// Something else that is not read here.
    Details,
}

/// What stands in the way of each `Way`. `None` when nothing does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ways {
    pub moved: Option<Stays>,
    pub copied: Option<Stays>,
}

impl Ways {
    pub(super) fn none(why: Stays) -> Self {
        Ways {
            moved: Some(why),
            copied: Some(why),
        }
    }

    pub fn stays(&self, way: Way) -> Option<Stays> {
        match way {
            Way::Moved => self.moved,
            Way::Copied => self.copied,
        }
    }
}

/// Why `event` stays in its calendar whichever the other is, as far as is known without
/// asking its provider (`Provider::ways` says the rest).
pub fn stays(service: Service, event: &Event) -> Option<Stays> {
    if !event.guests.is_empty() || !event.mine {
        Some(Stays::Guests)
    } else if event.series.is_some() && !matches!(service, Service::Google | Service::CalDav) {
        Some(Stays::Repeats)
    } else {
        None
    }
}

/// What keeps `event` out of the calendar `to` alone: marked private, it would show there, or
/// the user would not see it anymore.
pub fn left_out(event: &Event, to: &Calendar) -> Option<Stays> {
    (event.marked_private && !to.keeps_private).then_some(Stays::Details)
}

/// An event that is not where it was, nor all the way where it was to go.
#[derive(Debug)]
pub enum Halfway {
    /// It moved, and is this now. What else was changed in it may not be saved.
    NotWritten(Box<Event>),
    /// The copy, this one, is made, and the event is still where it was too.
    Both(Box<Event>),
    /// The same, but whether the event was deleted where it was is not known.
    MaybeBoth(Box<Event>),
}

impl std::fmt::Display for Halfway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Halfway::NotWritten(_) => "The event moved, without its other changes.",
            Halfway::Both(_) => "The event is on both calendars.",
            Halfway::MaybeBoth(_) => "The event may be on both calendars.",
        })
    }
}

impl std::error::Error for Halfway {}

/// Puts `event` on `calendar`, the `way` it goes there, as `draft` has it: every time of a
/// repeating one goes, and what else changed is for this time of it. `from` keeps its
/// calendar now, and `to` the other. Blocking (network).
///
/// Refused, nothing was done. `Unsure` when it may be there and nothing was deleted, and
/// `Halfway` when only a part of it was done.
pub fn relocate(
    from: &dyn Provider,
    to: &dyn Provider,
    way: Way,
    event: &Event,
    calendar: &str,
    draft: &Draft,
) -> Result<Event> {
    if from.ways(event)?.stays(way).is_some() {
        return Err(NotAllowed.into());
    }
    if way == Way::Moved {
        let moved = from.move_to(event, calendar)?;
        let mut draft = Draft {
            key: String::new(),
            ..draft.clone()
        };
        if draft == Draft::of(event) {
            return Ok(moved);
        }
        // Reminded as its calendar's others are, it is by the other calendar's now: that is
        // no change of the user's.
        if draft.reminder == event.reminder {
            draft.reminder = moved.reminder;
        }
        // Nor is what only one of the calendars says of the user being available.
        if draft.free == event.free {
            draft.free = moved.free;
        }
        // Guests invited with the same save hear of it once it is where it stays.
        return from
            .update(&moved, &draft, Times::This)
            .map_err(|_| Halfway::NotWritten(moved.into()).into());
    }
    ensure!(!draft.key.is_empty(), "a copy needs a name");
    let draft = Draft {
        repeat: None,
        video: false,
        ..draft.clone()
    };
    let copy = to.copy(event, calendar, &draft)?;
    let both = |copy: &Event| Err(Halfway::Both(copy.clone().into()).into());
    if !has_all(&copy, &draft) {
        return both(&copy);
    }
    // What was done to it while it was copied would go with it.
    match from.ways(event) {
        Ok(ways) if ways.copied.is_none() => {}
        Err(error) if error.is::<Gone>() => return Ok(copy),
        _ => return both(&copy),
    }
    match from.delete(event, Times::This) {
        Ok(()) => Ok(copy),
        Err(error) if error.is::<Unsure>() => match from.ways(event) {
            Err(error) if error.is::<Gone>() => Ok(copy),
            Err(_) => Err(Halfway::MaybeBoth(copy.into()).into()),
            Ok(_) => both(&copy),
        },
        Err(_) => both(&copy),
    }
}

/// The copy reads as it was written: a provider that cut the notes, or found something else
/// by the same name, does not have the event.
fn has_all(copy: &Event, draft: &Draft) -> bool {
    let words = |text: &str| -> Vec<String> { text.split_whitespace().map(String::from).collect() };
    copy.title == one_line(&draft.title)
        && (copy.start, copy.end) == (draft.start, draft.end)
        && copy.place == one_line(&draft.place)
        && words(&copy.notes) == words(&draft.notes)
        && copy.reminder == draft.reminder
        // Where that cannot be said, it is nothing the copy lost.
        && (copy.free == draft.free || !copy.can_set_free)
        && copy.marked_private == draft.marked_private
}

/// `Changed` when the event is not `now` what the user saw.
pub(super) fn is_as_seen(event: &Event, now: &Event) -> Result<()> {
    // Its colour goes with it, or can be one its provider does not have.
    let seen = Draft {
        color: now.color,
        ..Draft::of(event)
    };
    match seen == Draft::of(now) {
        true => Ok(()),
        false => Err(Changed.into()),
    }
}

/// Nothing is said there.
pub(super) fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(all) => all.is_empty(),
        Value::Object(all) => all.values().all(is_blank),
        _ => false,
    }
}

/// Whether `tag` has a look that Exchange does not give to text by itself: it only says a size.
fn is_styled(tag: &str) -> bool {
    let tag = tag.to_ascii_lowercase();
    let looks = [
        "color",
        "background",
        "weight",
        "italic",
        "decoration",
        "family",
        "face=",
    ];
    let is_sized = |size: &str| {
        let size = size.trim_start_matches([':', '=', ' ', '"', '\'']);
        ["2", "10pt", "10.0pt", "10.5pt", "11pt", "11.0pt"]
            .iter()
            .any(|usual| {
                let after = size.strip_prefix(usual);
                after.is_some_and(|after| {
                    !after.starts_with(|c: char| c.is_alphanumeric() || c == '.')
                })
            })
    };
    looks.iter().any(|look| tag.contains(look))
        || tag.split("size").skip(1).any(|size| !is_sized(size))
}

/// Whether the link `tag` is only the address that is read, and not one behind other words.
fn is_bare_link(tag: &str, shown: &str) -> bool {
    if tag.starts_with('/') {
        return true;
    }
    let quoted = |mark: char| {
        let (_, after) = tag.split_once(&format!("href={mark}"))?;
        after.split(mark).next()
    };
    let to = quoted('"').or_else(|| quoted('\'')).unwrap_or_default();
    let bare = |link: &str| {
        let link = link.trim().replace("&amp;", "&");
        link.trim_start_matches("mailto:")
            .trim_end_matches('/')
            .to_string()
    };
    !to.is_empty() && bare(to) == bare(shown)
}

/// Whether notes kept as HTML are no more than the text read of them: no picture, link, list
/// or style. Without any text (`has_text`), how it would look is nothing to lose.
pub(super) fn is_only_text(html: &str, has_text: bool) -> bool {
    // What Exchange writes over notes it was given as text, with a look of its own. Someone
    // can have styled them since.
    let was_text = html.contains("<!-- converted from text -->");
    let body = match html.split_once("</head>") {
        Some((_, body)) => body,
        None => html,
    };
    body.split('<').skip(1).all(|after| {
        let (tag, shown) = after.split_once('>').unwrap_or((after, ""));
        let name = tag
            .trim_start_matches('/')
            .split([' ', '/', '\n', '\r', '\t']);
        let name = name.into_iter().next().unwrap_or_default();
        let is_named = |names: &[&str]| names.iter().any(|known| known.eq_ignore_ascii_case(name));
        let is_plain = is_named(&["html", "body", "div", "p", "br"]);
        match has_text {
            _ if was_text && is_named(&["a"]) => is_bare_link(tag, shown),
            _ if was_text => {
                !is_styled(tag)
                    && (is_plain || is_named(&["span", "font"]) || tag.starts_with("!--"))
            }
            true => is_plain && !tag.to_ascii_lowercase().contains("style="),
            false => is_plain || is_named(&["span", "font"]),
        }
    })
}

#[cfg(test)]
mod tests;
