//! The colours an event can have of its own, in place of its calendar's. Only Google keeps
//! one that everyone's copy of an event can have, without another permission: Microsoft has
//! categories, whose colours are in the mailbox's settings, and Zoho does not document that
//! it gives back the one it was given.

use anyhow::Result;

use super::{Draft, Event, Service};

/// Google's id for each, as `0xRRGGBB`, in the order Google shows them.
pub const COLORS: [(&str, u32); 11] = [
    ("11", 0xd50000),
    ("4", 0xe67c73),
    ("6", 0xf4511e),
    ("5", 0xf6bf26),
    ("2", 0x33b679),
    ("10", 0x0b8043),
    ("7", 0x039be5),
    ("9", 0x3f51b5),
    ("1", 0x7986cb),
    ("3", 0x8e24aa),
    ("8", 0x616161),
];

/// Whether `service` keeps the colour of an event (`Event::color`). The others change nothing
/// for one, and give the event back in the colour asked for: it is the caller's to keep.
pub fn kept_by(service: Service) -> bool {
    service == Service::Google
}

pub(super) fn of_id(id: &str) -> Option<u32> {
    let known = COLORS.iter().find(|(known, _)| *known == id);
    known.map(|(_, color)| *color)
}

pub(super) fn id_of(color: u32) -> Option<&'static str> {
    let known = COLORS.iter().find(|(_, known)| *known == color);
    known.map(|(id, _)| *id)
}

/// Makes an event at a provider that keeps no colour.
pub(super) fn made(draft: &Draft, make: impl FnOnce(&Draft) -> Result<Event>) -> Result<Event> {
    let bare = Draft {
        color: None,
        ..draft.clone()
    };
    make(&bare).map(|made| Event {
        color: draft.color,
        ..made
    })
}

/// Changes one there: another colour is nothing to ask for.
pub(super) fn updated(
    event: &Event,
    draft: &Draft,
    update: impl FnOnce(&Event, &Draft) -> Result<Event>,
) -> Result<Event> {
    let bare = Event {
        color: None,
        ..event.clone()
    };
    made(draft, |draft| update(&bare, draft))
}
