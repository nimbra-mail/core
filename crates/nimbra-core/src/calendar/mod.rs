//! Calendars, read and changed at the provider that keeps them: Google Calendar, Microsoft
//! 365 and Outlook.com (Microsoft Graph), Zoho Calendar, and any server that speaks CalDAV
//! (iCloud, Fastmail, Nextcloud...). There is no server of ours in between, and nothing is asked of a provider the user did not connect.
//!
//! - `signin`: the sign-in in the browser, apart from the mail's own, and its tokens.
//! - `google`, `microsoft`, `zoho`: each provider's calls, as a `Provider`.
//! - `caldav`: a CalDAV server's, and signing in to one with a password.
//! - `kept`: the copy in the encrypted store that opens at once and works offline.
//! - `search`: finding an event by its words, in what is kept and at the providers.
//! - `series`: changing a repeating event as a whole, or from one of its times on.
//! - `moving`: an event put on another calendar.
//! - `busy`: when the people invited are busy, without what they do.
//! - `planning`: which events overlap, and when everyone asked about is free.
//! - `clocks`: the time zones a second column of hours can follow.
//! - `repeat`: how an event comes back, and on which days.
//! - `anew`: how one that exists does, read and changed.
//!
//! Invitations go out from the provider: an event saved with guests is sent to them by it,
//! as are a change, a cancellation and an answer. Everything that asks the network blocks,
//! so the app calls it from a background thread.

pub mod anew;
mod api;
pub mod busy;
pub mod caldav;
pub mod clocks;
pub mod colors;
mod google;
pub mod kept;
mod manage;
mod microsoft;
pub mod moving;
pub mod planning;
mod remind;
pub mod repeat;
pub mod search;
pub mod series;
pub mod signin;
mod zoho;
mod zones;

use std::sync::Arc;

use anyhow::{Result, anyhow};
use chrono::{DateTime, Days, Local, NaiveDate, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};

pub use anew::Repeats;
pub use repeat::Repeat;
pub use signin::{Account, Authorization, Config, Service, SignIn, SignedIn, Tokens, ZohoRegion};

/// When an event starts or ends: a moment, or a whole day wherever one is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum When {
    At(DateTime<Utc>),
    Day(NaiveDate),
}

impl When {
    pub fn is_day(&self) -> bool {
        matches!(self, When::Day(_))
    }

    /// The moment it is here: a day's is its first minute.
    pub fn moment(&self) -> DateTime<Local> {
        match self {
            When::At(at) => at.with_timezone(&Local),
            When::Day(day) => midnight(*day),
        }
    }
}

/// The first moment of `day` here, also where the clocks skip midnight that day.
pub fn midnight(day: NaiveDate) -> DateTime<Local> {
    let start = day.and_time(NaiveTime::MIN);
    (0..=4)
        .find_map(|quarters| {
            Local
                .from_local_datetime(&(start + chrono::Duration::minutes(quarters * 30)))
                .earliest()
        })
        .unwrap_or_else(|| Utc.from_utc_datetime(&start).with_timezone(&Local))
}

/// What someone said to an invitation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Answer {
    #[default]
    Waiting,
    Yes,
    Maybe,
    No,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guest {
    pub email: String,
    pub name: String,
    pub answer: Answer,
    pub optional: bool,
    /// Their provider says it could not write to them: they know nothing of it.
    #[serde(default)]
    pub unreached: bool,
}

impl Guest {
    /// Google's address of a calendar, which is the organizer of what is made in it, and
    /// nobody: no one reads it. A room's (`@resource.`) is one to invite.
    pub fn is_calendar(&self) -> bool {
        let email = self.email.trim().to_ascii_lowercase();
        email.ends_with("calendar.google.com") && !email.ends_with("@resource.calendar.google.com")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Calendar {
    /// The provider's id for it.
    pub id: String,
    /// The connected account it belongs to (`Account::id`).
    pub account: String,
    pub name: String,
    /// `0xRRGGBB`, as the provider shows it.
    pub color: Option<u32>,
    /// Events can be added, moved and deleted.
    pub writable: bool,
    /// The account's own calendar: where new events and its invitations go.
    pub primary: bool,
    /// Shown at the provider, so shown here until the user says otherwise.
    pub shown: bool,
    /// The provider can make a video link for its events.
    pub video: bool,
    /// What is in it takes the user's own time, and an invitation there is theirs to answer:
    /// it is not a colleague's calendar that they see, whether they may write in it or not.
    pub own: bool,
    /// An answer can be given from here. Where it cannot, it is given on the event's page.
    pub answers: bool,
    /// Its provider writes to the guests of an event there. Where it does not, nobody can be
    /// invited: `create` and `update` refuse it (`NotAllowed`).
    #[serde(default = "yes")]
    pub invites: bool,
    /// What its new events are reminded by.
    #[serde(default)]
    pub reminds: Reminds,
    /// The user can set their own reminder on someone else's meeting there: nobody else has
    /// it, nor hears of it.
    #[serde(default)]
    pub own_reminders: bool,
    /// The user may delete it: it is theirs, and not the account's own. One shared with them
    /// is its owner's to delete.
    #[serde(default)]
    pub deletable: bool,
    /// The user can mark an event there as private (`Event::marked_private`), and still sees
    /// it once it is.
    #[serde(default)]
    pub keeps_private: bool,
    /// An event there can leave the user available (`Event::free`). Offered until its provider
    /// says otherwise.
    #[serde(default = "yes")]
    pub keeps_free: bool,
}

fn yes() -> bool {
    true
}

/// The reminder a calendar gives its events, as its provider says it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reminds {
    /// The provider does not say.
    #[default]
    Unsaid,
    Never,
    /// Minutes before they start.
    Before(u32),
}

/// One event as it falls on the calendar: a repeating one is one `Event` per time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// The provider's id for this time of it.
    pub id: String,
    pub account: String,
    pub calendar: String,
    /// The id an invitation email carries (iCalendar's `UID`), the same in every calendar.
    pub uid: String,
    /// The provider's id for the whole series, for a repeating event.
    pub series: Option<String>,
    /// When the series has this time of it, moved since or not: an email about one time of a
    /// repeating event names it so (iCalendar's `RECURRENCE-ID`).
    pub original: Option<When>,
    /// This time of a series was changed by itself before. Only Zoho's are said to be, where it
    /// decides who hears of the next change (`series::is_heard`).
    #[serde(default)]
    pub changed_alone: bool,
    pub title: String,
    pub start: When,
    /// The first moment, or day, after it.
    pub end: When,
    pub place: String,
    pub notes: String,
    /// Where to join by video.
    pub join: Option<String>,
    /// Its page at the provider.
    pub page: Option<String>,
    pub organizer: Option<Guest>,
    /// Who made it, when its organizer is a calendar: someone else, who can be written to.
    #[serde(default)]
    pub made_by: Option<Guest>,
    pub guests: Vec<Guest>,
    /// The user made it, or their calendar did: deleting it cancels it for everyone.
    pub mine: bool,
    /// The user may change it: theirs, or its organizer lets the guests.
    pub can_change: bool,
    /// The user's own answer. `None` when nobody asked them.
    pub answer: Option<Answer>,
    /// Shown as free: it holds no time.
    pub free: bool,
    /// Its title is hidden from the user ("Busy"): it is someone else's.
    pub private: bool,
    /// Marked private: others who see the calendar do not see what it is. The user does,
    /// unlike what is `private`.
    #[serde(default)]
    pub marked_private: bool,
    /// Its provider says whether it is `free`, and lets that be changed.
    #[serde(default)]
    pub can_set_free: bool,
    /// The same of `marked_private`.
    #[serde(default)]
    pub can_set_private: bool,
    /// Minutes before it starts, or before the first minute of its first day: the last of its
    /// reminders, for one that has several. `None` when it has none, and nothing is to tell
    /// of it.
    pub reminder: Option<u32>,
    /// Its own colour in place of its calendar's, one of `colors::COLORS`, where the provider
    /// keeps one (`colors::kept_by`).
    #[serde(default)]
    pub color: Option<u32>,
}

impl Event {
    /// Who to write to about it: its organizer, or who made it when that is a calendar.
    pub fn to_ask(&self) -> Option<&Guest> {
        let organizer = self.organizer.as_ref()?;
        match organizer.is_calendar() {
            true => self.made_by.as_ref(),
            false => Some(organizer),
        }
    }

    /// The user can move or edit it themselves.
    pub fn editable(&self, calendar: &Calendar) -> bool {
        calendar.writable && self.can_change && !self.private
    }

    /// The user can choose when they are reminded of it: it is theirs to change, or their
    /// reminder is their own there.
    pub fn remindable(&self, calendar: &Calendar) -> bool {
        // Of a whole series, no single time is known.
        let is_one_time = self.series.as_ref() != Some(&self.id);
        self.editable(calendar)
            || (calendar.own_reminders
                && calendar.own
                && calendar.writable
                && !self.mine
                && !self.private
                && is_one_time)
    }

    /// The same time of the same meeting, in whichever calendar its copies are.
    pub fn is_copy_of(&self, other: &Event) -> bool {
        let same_place = self.account == other.account && self.calendar == other.calendar;
        (same_place && self.id == other.id)
            || (!self.uid.is_empty() && self.uid == other.uid && self.start == other.start)
    }

    /// It takes the user's time: not shown as free, and not refused.
    pub fn busy(&self) -> bool {
        !self.free && self.answer != Some(Answer::No)
    }

    /// It has some of the time from `from` until `to`.
    pub fn within(&self, from: DateTime<Local>, to: DateTime<Local>) -> bool {
        self.start.moment() < to && (self.end.moment() > from || self.start.moment() >= from)
    }
}

/// An event as the user wrote it, to make or to replace one with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    /// The name a new event is asked for by, one per event written (`Draft::new_key`): asked
    /// for twice because the first answer got lost, it is made once.
    pub key: String,
    pub title: String,
    pub start: When,
    pub end: When,
    pub place: String,
    pub notes: String,
    /// Everyone invited, the user left out. Those already invited keep their answer.
    pub guests: Vec<Guest>,
    /// `None` for an event that is there once. One that exists keeps how it repeats, unless
    /// `was` says what this takes the place of.
    pub repeat: Option<Repeat>,
    /// How the event repeated when the user chose another way (`Provider::repeats`).
    pub was: Option<Repeats>,
    pub reminder: Option<u32>,
    /// One of `colors::COLORS`, or `None` for its calendar's.
    pub color: Option<u32>,
    /// It leaves the user available (`Event::free`). A new one that does not is as its
    /// provider makes them.
    pub free: bool,
    /// `Event::marked_private`.
    pub marked_private: bool,
    /// A new event asks the provider for a video link.
    pub video: bool,
    /// How many times of a series, changed or cancelled one by one, the user agreed to have
    /// again as the series has them (`series::lost`). `usize::MAX` for any number of them.
    pub agreed: usize,
}

impl Draft {
    /// Hex: what Google takes in an event's id, and Graph anywhere.
    pub fn new_key() -> String {
        crate::mail::random_hex(16).unwrap_or_default()
    }

    pub fn of(event: &Event) -> Self {
        Draft {
            key: String::new(),
            title: event.title.clone(),
            start: event.start,
            end: event.end,
            place: event.place.clone(),
            notes: event.notes.clone(),
            guests: event.guests.clone(),
            repeat: None,
            was: None,
            reminder: event.reminder,
            color: event.color,
            free: event.free,
            marked_private: event.marked_private,
            video: false,
            agreed: 0,
        }
    }
}

/// What the user changed in an event: that is asked for and nothing else, so the rest stays
/// as its provider has it by then.
#[derive(Debug, Default)]
struct Changes<'a> {
    title: Option<&'a str>,
    times: Option<(When, When)>,
    place: Option<&'a str>,
    notes: Option<&'a str>,
    reminder: Option<Option<u32>>,
    color: Option<Option<u32>>,
    free: Option<bool>,
    marked_private: Option<bool>,
    /// New to it, or no longer optional, or optional from now on.
    invited: Vec<&'a Guest>,
    /// Their addresses.
    uninvited: Vec<&'a str>,
}

impl<'a> Changes<'a> {
    /// From `before`, the event as the user saw it, to `draft`, for the event as it is `now`.
    /// `Changed` when something the user changed was changed elsewhere meanwhile.
    fn between(before: &'a Event, draft: &'a Draft, now: &Event) -> Result<Self> {
        fn changed<'a, T: PartialEq>(before: &T, draft: &'a T, now: &T) -> Result<Option<&'a T>> {
            match (draft != before && draft != now, now == before) {
                (false, _) => Ok(None),
                (true, true) => Ok(Some(draft)),
                (true, false) => Err(Changed.into()),
            }
        }
        // What was written reads back as the provider keeps it: that is no other change.
        fn text_changed<'a>(
            before: &str,
            draft: &'a str,
            now: &str,
            read: impl Fn(&str) -> String,
        ) -> Result<Option<&'a str>> {
            match (draft != before && read(draft) != read(now), now == before) {
                (false, _) => Ok(None),
                (true, true) => Ok(Some(draft)),
                (true, false) => Err(Changed.into()),
            }
        }
        let lines = |text: &str| text.replace("\r\n", "\n").trim().to_string();
        let start_and_end = (draft.start, draft.end);
        let known = |guest: &Guest, among: &[Guest]| {
            among
                .iter()
                .any(|other| same_address(&other.email, &guest.email))
        };
        let has = |guest: &Guest, among: &[Guest]| {
            among.iter().any(|other| {
                same_address(&other.email, &guest.email) && other.optional == guest.optional
            })
        };
        let changes = Changes {
            title: text_changed(&before.title, &draft.title, &now.title, one_line)?,
            times: changed(
                &(before.start, before.end),
                &start_and_end,
                &(now.start, now.end),
            )?
            .copied(),
            place: text_changed(&before.place, &draft.place, &now.place, one_line)?,
            notes: text_changed(&before.notes, &draft.notes, &now.notes, lines)?,
            reminder: changed(&before.reminder, &draft.reminder, &now.reminder)?.copied(),
            color: changed(&before.color, &draft.color, &now.color)?.copied(),
            free: changed(&before.free, &draft.free, &now.free)?.copied(),
            marked_private: changed(
                &before.marked_private,
                &draft.marked_private,
                &now.marked_private,
            )?
            .copied(),
            // Those who are there by now were invited: by the user, whose change was made
            // and its answer lost, or by someone else. Neither is told again.
            invited: draft
                .guests
                .iter()
                .filter(|guest| !has(guest, &before.guests) && !has(guest, &now.guests))
                .collect(),
            uninvited: before
                .guests
                .iter()
                .filter(|guest| !known(guest, &draft.guests) && known(guest, &now.guests))
                .map(|guest| guest.email.as_str())
                .collect(),
        };
        // Only their start was read: written back, it would take the place of the rest.
        if changes.notes.is_some() && before.notes.chars().count() >= MOST_NOTES {
            return Err(NotAllowed.into());
        }
        if changes.concern_guests() {
            knows_who_hears(before, &draft.guests, &now.guests)?;
        }
        Ok(changes)
    }

    fn is_none(&self) -> bool {
        !self.concern_guests()
            && self.reminder.is_none()
            && self.color.is_none()
            && self.free.is_none()
            && self.marked_private.is_none()
    }

    /// A reminder is the user's own, and so are a colour, whether they stay available and
    /// what others see of it: nobody hears that it changed.
    fn concern_guests(&self) -> bool {
        self.title.is_some()
            || self.times.is_some()
            || self.place.is_some()
            || self.notes.is_some()
            || self.change_guests()
    }

    fn change_guests(&self) -> bool {
        !self.invited.is_empty() || !self.uninvited.is_empty()
    }

    /// The provider's own list of who is invited, with those the user added or took out and
    /// all the rest as it is: rooms, what everyone answered, what each is allowed.
    fn invite(
        &self,
        list: &serde_json::Value,
        address: impl Fn(&serde_json::Value) -> String,
        set_optional: impl Fn(&mut serde_json::Value, bool),
        new: impl Fn(&Guest) -> serde_json::Value,
    ) -> Vec<serde_json::Value> {
        let mut list = list.as_array().cloned().unwrap_or_default();
        list.retain(|known| {
            let email = address(known);
            !self.uninvited.iter().any(|gone| same_address(gone, &email))
        });
        for guest in &self.invited {
            match list
                .iter_mut()
                .find(|known| same_address(&address(known), &guest.email))
            {
                Some(known) => set_optional(known, guest.optional),
                None => list.push(new(guest)),
            }
        }
        list
    }
}

/// Whether the user knows everyone who would hear of a change: those invited `now` were in
/// `event` as they saw it, or are among those they invite themselves. `Changed` otherwise,
/// and `NotAllowed` where there are more guests than are read.
fn knows_who_hears(event: &Event, inviting: &[Guest], now: &[Guest]) -> Result<()> {
    if now.len() >= MOST_GUESTS {
        return Err(NotAllowed.into());
    }
    let is_known = |guest: &Guest| {
        let mut seen = event.guests.iter().chain(&event.organizer).chain(inviting);
        seen.any(|known| same_address(&known.email, &guest.email))
    };
    match now.iter().all(is_known) {
        true => Ok(()),
        false => Err(Changed.into()),
    }
}

/// The same before deleting. A whole series tells everyone it has, who can be more than one
/// of its times shows: only one that seemed to have nobody is refused.
fn knows_who_loses(event: &Event, now: &[Guest], times: Times) -> Result<()> {
    let is_series = times != Times::This && event.series.is_some();
    match is_series && !event.guests.is_empty() {
        true => Ok(()),
        false => knows_who_hears(event, &[], now),
    }
}

/// The guests of `draft` once it is saved, without those its provider left out. `listed` has
/// every address in its answer, or is `None` when that does not say who is invited: all are
/// taken to be there then. So are they when someone they do not name is listed: it can be one
/// of them, by another address.
fn guests_kept(draft: &Draft, own: &str, listed: Option<&[String]>) -> Vec<Guest> {
    let Some(listed) = listed else {
        return draft.guests.clone();
    };
    let is_named = |email: &String| {
        let mut guests = draft.guests.iter();
        same_address(email, own) || guests.any(|guest| same_address(&guest.email, email))
    };
    if !listed.iter().all(is_named) {
        return draft.guests.clone();
    }
    let is_there = |guest: &&Guest| {
        let mut listed = listed.iter();
        same_address(&guest.email, own) || listed.any(|email| same_address(email, &guest.email))
    };
    draft.guests.iter().filter(is_there).cloned().collect()
}

/// `made`, an event just saved as `draft`, with the guests who are in its provider's answer in
/// a way that is not read as one, such as a room.
fn with_kept(made: Event, draft: &Draft, own: &str, listed: Option<&[String]>) -> Event {
    let mut guests = made.guests;
    for guest in guests_kept(draft, own, listed) {
        if !guests.iter().any(|g| same_address(&g.email, &guest.email)) {
            guests.push(guest);
        }
    }
    Event { guests, ..made }
}

fn same_address(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// Which times of a repeating event are meant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Times {
    This,
    /// This one and those after it.
    Following,
    All,
}

impl Times {
    /// The provider's id for what is meant: this time of `event`, or its whole series. An
    /// error when only the series is known, which is never taken for one time of it.
    fn id_of(self, event: &Event) -> Result<&str> {
        match (self, &event.series) {
            (Times::All | Times::Following, Some(series)) => Ok(series),
            (Times::This, Some(series)) if *series == event.id => Err(anyhow!(
                "The calendar has to be read again before one time of this event can be changed."
            )),
            _ => Ok(&event.id),
        }
    }
}

/// One account's calendars at its provider. Every call blocks on the network. `SignedOut`
/// (naming the account) when the sign-in has ended.
pub trait Provider: Send + Sync {
    fn calendars(&self) -> Result<Vec<Calendar>>;

    /// What is on `calendar` between `from` and `to`, each time of a repeating event on its
    /// own. Cancelled ones are left out.
    fn events(&self, calendar: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Event>>;

    /// The events of `calendar` that have the words asked for, at any time as far as the
    /// provider can say, and what it did not look in. Of a repeating event, its next time.
    fn search(&self, calendar: &str, asked: &search::Asked) -> Result<search::Found>;

    /// The same of all of `calendars` at once, with the first error, from a provider that can
    /// only be asked so much for all of them. `None` where each is searched by itself.
    fn search_together(
        &self,
        _calendars: &[String],
        _asked: &search::Asked,
    ) -> Option<(search::Found, Option<anyhow::Error>)> {
        None
    }

    /// Makes an event. Its guests get their invitation from the provider. Of a repeating one,
    /// its first time is returned: on the first day it repeats on from its start. A guest that
    /// the provider left out is not in it: all others are, also when it does not say who is.
    /// `NotAllowed` for a repeat the provider cannot keep (`Repeat::fits`).
    fn create(&self, calendar: &str, draft: &Draft) -> Result<Event>;

    /// Changes in these `times` of `event` what `draft` has otherwise, in the event as it is
    /// by then. Its guests are told. `Changed` when the same was changed elsewhere meanwhile,
    /// or when someone else is invited since. Of several times, `series::choices` says which
    /// can be asked for: `series::Refused` and `series::Loses` when nothing was changed for a
    /// reason of the series' own, and `series::HalfDone` when only half of it could be. With
    /// `draft.was`, how it repeats changes too: an event that is there once becomes a series,
    /// and one of a series that repeats no more is its last time, those before it staying.
    /// Someone just invited that the provider left out is not in what is returned, where it
    /// says so: Google and Microsoft are not asked for a series, nor Zoho for a part of one.
    fn update(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event>;

    /// How `event` repeats, to show it and to change it (`Draft::was`).
    fn repeats(&self, event: &Event) -> Result<Repeats>;

    /// The times of `event`'s series that were changed or cancelled one by one, as the series
    /// has them. `None` where the provider does not say.
    fn changed_alone(&self, _event: &Event) -> Result<Option<Vec<When>>> {
        Ok(None)
    }

    /// Deletes these `times` of `event`. Its guests are told it is cancelled: for more than
    /// this one, all those of the series, who can be more than `event` names. One already
    /// gone is deleted. `Changed` when someone else is invited since.
    fn delete(&self, event: &Event, times: Times) -> Result<()>;

    /// Answers an invitation, to this time of a repeating event or to the whole of it. The
    /// organizer gets the answer from the provider. `NotAllowed` where that cannot be done
    /// from here (`Calendar::answers`).
    fn answer(&self, event: &Event, answer: Answer, times: Times) -> Result<()>;

    /// Whether `event` can go to another calendar, as it is by now: moved there by its
    /// provider, or copied without losing anything of it. `Changed` when it is not as the user
    /// saw it, and `Gone` when it is not there anymore.
    fn ways(&self, _event: &Event) -> Result<moving::Ways> {
        Err(NotAllowed.into())
    }

    /// Whether the notes of `event` are, as they are by now, no more than the text read of
    /// them: other ones can take their place without a link, a style or a list being lost.
    /// `update` refuses to write over any others (`NotAllowed`).
    fn notes_are_text(&self, _event: &Event) -> Result<bool> {
        Ok(false)
    }

    /// Moves `event`, every time of a repeating one, to another `calendar` of the account.
    /// Nobody is told (`moving::relocate`, which asks `ways` first).
    fn move_to(&self, _event: &Event, _calendar: &str) -> Result<Event> {
        Err(NotAllowed.into())
    }

    /// Makes `draft` in `calendar` in place of `event`, which is deleted after: `Unsure`
    /// unless it is certain that it is there, whatever else looks the same.
    fn copy(&self, _event: &Event, _calendar: &str, _draft: &Draft) -> Result<Event> {
        Err(NotAllowed.into())
    }

    /// When each of `people` (their addresses) is busy between `from` and `to`, four weeks at
    /// most, in their order. Only their times are asked for, and only these addresses are
    /// sent. `SignInAgain` with a sign-in from before this was asked for.
    fn busy(
        &self,
        people: &[String],
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<busy::Seen>>;

    /// Makes a calendar in the account. `Unsure` when it may have been made: never asked for
    /// again by itself, as that could make a second one. `SignInAgain` with a sign-in from
    /// before this was asked for, here and in `delete_calendar`.
    fn create_calendar(&self, name: &str) -> Result<Calendar>;

    /// Deletes a calendar and every event in it, for good and for everyone it is shared with.
    /// `NotAllowed` for the account's own, and for one that is not the user's
    /// (`Calendar::deletable`).
    fn delete_calendar(&self, calendar: &str) -> Result<()>;
}

/// Asks again when no answer came: only for what is done once however often it is asked. Not
/// getting through the second time says nothing of the first, which may have been done.
fn twice<T>(ask: impl Fn() -> Result<T>) -> Result<T> {
    match ask() {
        Err(error) if error.is::<Unsure>() => ask().map_err(|again| {
            match again.is::<crate::mail::Offline>() || again.is::<crate::mail::RateLimited>() {
                true => Unsure.into(),
                false => again,
            }
        }),
        answered => answered,
    }
}

/// The event is not there anymore once deleted, by this or by someone else before it.
fn deleted(answer: Result<serde_json::Value>) -> Result<()> {
    match answer {
        Err(error) if !error.is::<Gone>() => Err(error),
        _ => Ok(()),
    }
}

/// The provider that keeps `account`'s calendars, signed in with `tokens` in the browser. One
/// signed in to with a password is `caldav::open`.
pub fn provider(account: &Account, tokens: Arc<Tokens>) -> Box<dyn Provider> {
    let api = api::Api::new(account, tokens);
    match account.service {
        Service::Google => Box::new(google::Google(api)),
        Service::Microsoft => Box::new(microsoft::Microsoft(api)),
        Service::Zoho => Box::new(zoho::Zoho(api, search::Scanned::default())),
        Service::CalDav => unreachable!("signed in to with a password (`caldav::open`)"),
    }
}

/// The event is not there anymore: deleted, or moved to another calendar.
#[derive(Debug)]
pub struct Gone;

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This event is not in the calendar anymore.")
    }
}

impl std::error::Error for Gone {}

/// The event was changed elsewhere since it was read.
#[derive(Debug)]
pub struct Changed;

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This event was changed somewhere else meanwhile.")
    }
}

impl std::error::Error for Changed {}

/// The provider's answer to a change got lost: it may have been made, and its guests told.
#[derive(Debug)]
pub struct Unsure;

impl std::fmt::Display for Unsure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("No answer came back, so this may have been done or not.")
    }
}

impl std::error::Error for Unsure {}

/// The provider refused: the calendar is read-only, or an organization does not allow it.
#[derive(Debug)]
pub struct NotAllowed;

impl std::fmt::Display for NotAllowed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This calendar does not allow it.")
    }
}

impl std::error::Error for NotAllowed {}

/// The sign-in was given before Nimbra asked for what this needs, or without it: signing in
/// again allows it. Everything else goes on as before.
#[derive(Debug)]
pub struct SignInAgain;

impl std::fmt::Display for SignInAgain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sign in to this calendar again to allow this.")
    }
}

impl std::error::Error for SignInAgain {}

/// The sign-in went through, without what the calendar needs: a box was left unticked on the
/// provider's page.
#[derive(Debug)]
pub struct Unticked;

impl std::fmt::Display for Unticked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The calendar was not allowed. Sign in again and tick every box.")
    }
}

impl std::error::Error for Unticked {}

/// The longest title or place, and notes, read of an event. They come from anyone who sends
/// an invitation.
const MOST_IN_A_LINE: usize = 1_000;
const MOST_NOTES: usize = 20_000;
/// The most guests read of an event.
const MOST_GUESTS: usize = 500;

/// Text of one line from an answer: a name, an address, a title.
fn line(value: &serde_json::Value) -> String {
    short(one_line(&api::text(value)), MOST_IN_A_LINE)
}

/// Without what would break the line, or show it in another order than it is written: anyone
/// who sends an invitation writes these.
fn one_line(text: &str) -> String {
    let shown = text.chars().filter(|c| !crate::mail::is_format(*c));
    let line: String = shown
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    line.trim().to_string()
}

/// The first of the times a new repeating event has, read around its start.
fn first(times: Vec<Event>) -> Option<Event> {
    times.into_iter().min_by_key(|event| event.start.moment())
}

/// Where that first time is looked for.
fn around_first(start: When) -> (DateTime<Utc>, DateTime<Utc>) {
    let start = start.moment().to_utc();
    let day = chrono::Duration::days(1);
    (start - day, start + day * 2)
}

/// The start of `text`, up to `most` characters.
fn short(text: String, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((end, _)) => text[..end].to_string(),
        None => text,
    }
}

/// An event's start and end that can be: both days or both moments, in that order.
fn stretch(start: When, end: When) -> Option<(When, When)> {
    match (start, end) {
        (When::Day(first), When::Day(after)) => first < after,
        (When::At(from), When::At(to)) => from <= to,
        _ => false,
    }
    .then_some((start, end))
}

/// The name of the time zone here ("Europe/Paris"), which a repeating event needs to stay at
/// its hour when the clocks change.
pub(crate) fn zone() -> String {
    known_zone().unwrap_or_else(|| "UTC".into())
}

/// The same, `None` when the system does not say it. `TZ` goes first, as it does for the
/// hours themselves (`chrono::Local`).
fn known_zone() -> Option<String> {
    #[cfg(unix)]
    if let Ok(set) = std::env::var("TZ") {
        let set = set.trim_start_matches(':');
        // A file (`:/etc/localtime`) is the system's own. A rule (`CET-1CEST`) has no name.
        if !set.starts_with('/') {
            return zones::windows(set).map(|_| set.to_string());
        }
    }
    iana_time_zone::get_timezone().ok()
}

/// `#rrggbb` as `0xRRGGBB`.
pub(crate) fn color(text: &str) -> Option<u32> {
    let hex = text.trim().strip_prefix('#')?;
    (hex.len() == 6)
        .then(|| u32::from_str_radix(hex, 16).ok())
        .flatten()
}

/// The last day an all-day event covers, from the first one after it.
pub fn last_day(end: NaiveDate) -> NaiveDate {
    end.checked_sub_days(Days::new(1)).unwrap_or(end)
}

/// An https link, for a page or a video call: nothing else is opened from an event.
pub(crate) fn link(url: &str) -> Option<String> {
    let url = url.trim();
    let parsed = url::Url::parse(url).ok()?;
    (parsed.scheme() == "https" && parsed.host_str().is_some()).then(|| url.to_string())
}

/// The video call written in an event's place or notes, when the provider names none.
pub(crate) fn join_in(place: &str, notes: &str) -> Option<String> {
    const CALLS: [&str; 9] = [
        "zoom.us",
        "meet.google.com",
        "teams.microsoft.com",
        "teams.live.com",
        "webex.com",
        "whereby.com",
        "meet.jit.si",
        "meeting.zoho.com",
        "meeting.zoho.eu",
    ];
    [place, notes].into_iter().find_map(|text| {
        text.split(|c: char| c.is_whitespace() || "<>\"'()[]".contains(c))
            .filter(|word| word.starts_with("https://"))
            .filter_map(|word| link(word.trim_end_matches(['.', ',', ';'])))
            .find(|link| {
                url::Url::parse(link)
                    .ok()
                    .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
                    .is_some_and(|host| {
                        CALLS
                            .iter()
                            .any(|call| host == *call || host.ends_with(&format!(".{call}")))
                    })
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_video_call_is_found_in_the_place_then_the_notes() {
        assert_eq!(
            join_in("", "Join: https://us02web.zoom.us/j/123?pwd=x. Bye").as_deref(),
            Some("https://us02web.zoom.us/j/123?pwd=x")
        );
        assert_eq!(
            join_in("https://meet.google.com/abc", "https://zoom.us/j/1").as_deref(),
            Some("https://meet.google.com/abc")
        );
        for other in [
            "http://zoom.us/j/1",
            "https://zoom.us.evil.com/j/1",
            "https://example.com/zoom.us",
            "Room 4",
        ] {
            assert_eq!(join_in(other, ""), None, "{other}");
        }
    }

    #[test]
    fn a_line_from_a_stranger_stays_one_line_in_its_order() {
        let said = serde_json::json!(" Pay\nroll \u{202e}gpj.exe\u{202c} \u{200b}now ");
        assert_eq!(line(&said), "Pay roll gpj.exe now");
        // The joiners some scripts and emoji are spelled with stay.
        let family = "\u{1f468}\u{200d}\u{1f469}";
        assert_eq!(line(&serde_json::json!(family)), family);
    }

    #[test]
    fn only_an_https_page_is_a_link() {
        assert!(link("https://calendar.google.com/x").is_some());
        for bad in ["javascript:alert(1)", "http://a.com", "file:///etc", ""] {
            assert_eq!(link(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_color_is_six_hex_digits() {
        assert_eq!(color("#0088aa"), Some(0x0088aa));
        for bad in ["", "0088aa", "#08a", "#0088aag", "auto"] {
            assert_eq!(color(bad), None, "{bad}");
        }
    }
}
