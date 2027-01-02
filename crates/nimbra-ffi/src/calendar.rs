//! `Engine`: the user's calendars (`nimbra_core::calendar`), each at its own provider: Google,
//! Microsoft, or a CalDAV server. A calendar is signed in to apart from the mail, and none of
//! it touches the mail accounts.
//!
//! What was read is kept encrypted on the device (`kept`), so the app shows `kept_events` at
//! once and `refresh_events` after. A change goes to the provider when it is asked for, and
//! the guests hear of it then: waiting out the time to undo it is the app's to do.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone as _};
use nimbra_core::calendar::{self as core, Service, Times, When, caldav, kept, planning, series};
use nimbra_core::mail;
use nimbra_core::store::Store;
use serde::{Deserialize, Serialize};

use crate::engine::{Engine, locked};
use crate::messages::CalendarDay;
use crate::types::{EngineConfig, SignInRequest};

/// The record of the connected accounts and the calendars hidden, in the calendars' store.
const BOOK: &str = "book";
/// The most months read at once: the app asks for those around what it shows.
const MOST_MONTHS: usize = 14;

/// Why something of the calendars could not be done, for the app to say in its own words.
#[derive(Debug, uniffi::Error)]
pub enum CalendarError {
    /// The account's sign-in is over: sign in to it again.
    SignedOut {
        account_id: Option<String>,
    },
    Offline,
    /// The provider asked to slow down. Nothing was changed.
    Busy,
    /// The event is not in the calendar anymore.
    Gone,
    /// The event was changed somewhere else since it was read, or someone else was invited.
    /// Nothing was changed: read it again.
    Changed,
    /// No answer came back: the change may have been made or not, and its guests told. Read
    /// the calendar again before it is asked for once more.
    Unsure,
    /// Only half of a change to an event "and the following" was made: from that day on it may
    /// be in the calendar twice, the old and the new.
    Twice,
    /// That change was made, then taken back: the calendar is as it was, but the guests were
    /// written to.
    TakenBack,
    /// The calendar does not allow it.
    NotAllowed,
    /// The sign-in was given without what this needs: signing in again allows it.
    SignInAgain,
    /// Signed in, with a box left unticked on the provider's page. Nothing was kept.
    Unticked,
    /// This app was built without a client for that provider.
    NotSetUp,
    /// CalDAV: the name typed is no address, and no server was typed.
    NoAddress,
    /// CalDAV: no calendar server was found there, or the one typed cannot be used.
    NoServer,
    /// CalDAV: the calendars are at `server`, of another organisation. The password was not
    /// sent there: it is, once the user says that the server is theirs
    /// (`add_caldav_calendar` with it).
    Elsewhere {
        server: String,
    },
    /// CalDAV: the server did not take the password. Several want an app password.
    WrongPassword,
    /// Anything else, in words that can be shown.
    Failed {
        message: String,
    },
}

impl std::fmt::Display for CalendarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CalendarError::SignedOut { .. } => "Signed out. Please sign in again.",
            CalendarError::Offline => "You’re offline.",
            CalendarError::Busy => "The calendar asked to slow down.",
            CalendarError::Gone => "This event is not in the calendar anymore.",
            CalendarError::Changed => "This event was changed somewhere else meanwhile.",
            CalendarError::Unsure => "No answer came back, so this may have been done or not.",
            CalendarError::Twice => "This event may be in the calendar twice from that day on.",
            CalendarError::TakenBack => {
                "The calendar is as it was, but the guests were written to."
            }
            CalendarError::NotAllowed => "This calendar does not allow it.",
            CalendarError::SignInAgain => "Sign in to this calendar again to allow this.",
            CalendarError::Unticked => {
                "The calendar was not allowed. Sign in again and tick every box."
            }
            CalendarError::NotSetUp => "This calendar’s sign-in is not set up in this app.",
            CalendarError::NoAddress => "This is not an address.",
            CalendarError::NoServer => "No calendars were found there.",
            CalendarError::Elsewhere { .. } => "These calendars are at another server.",
            CalendarError::WrongPassword => "The server did not accept this password.",
            CalendarError::Failed { message } => message,
        })
    }
}

impl std::error::Error for CalendarError {}

impl From<anyhow::Error> for CalendarError {
    fn from(error: anyhow::Error) -> Self {
        if let Some(out) = error.downcast_ref::<mail::SignedOut>() {
            let account_id = Some(out.account.clone()).filter(|id| !id.is_empty());
            return CalendarError::SignedOut { account_id };
        }
        if let Some(refused) = error.downcast_ref::<caldav::SignInRefused>() {
            return match refused {
                caldav::SignInRefused::NoAddress => CalendarError::NoAddress,
                caldav::SignInRefused::NoServer | caldav::SignInRefused::NotFound => {
                    CalendarError::NoServer
                }
                caldav::SignInRefused::Elsewhere(server) => CalendarError::Elsewhere {
                    server: server.clone(),
                },
                caldav::SignInRefused::Password => CalendarError::WrongPassword,
            };
        }
        if let Some(half) = error.downcast_ref::<series::HalfDone>() {
            return match half {
                series::HalfDone::Both => CalendarError::Twice,
                series::HalfDone::TakenBack => CalendarError::TakenBack,
            };
        }
        // Before `Offline`, which can be why there was no answer.
        if error.is::<core::Unsure>() {
            CalendarError::Unsure
        } else if error.is::<mail::Offline>() {
            CalendarError::Offline
        } else if error.is::<mail::RateLimited>() {
            CalendarError::Busy
        } else if error.is::<core::Gone>() {
            CalendarError::Gone
        } else if error.is::<core::Changed>() {
            CalendarError::Changed
        } else if error.is::<core::NotAllowed>() {
            CalendarError::NotAllowed
        } else if error.is::<core::SignInAgain>() {
            CalendarError::SignInAgain
        } else if error.is::<core::Unticked>() {
            CalendarError::Unticked
        } else {
            CalendarError::Failed {
                message: format!("{error:#}"),
            }
        }
    }
}

type Result<T> = std::result::Result<T, CalendarError>;

fn failed(message: &str) -> CalendarError {
    CalendarError::Failed {
        message: message.into(),
    }
}

/// Who keeps the calendars.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum CalendarService {
    Google,
    Microsoft,
    /// Kept by accounts connected on the Mac; it has no sign-in for a phone.
    Zoho,
    /// iCloud, Fastmail, Nextcloud, or any server that speaks CalDAV: with a password.
    CalDav,
}

impl From<Service> for CalendarService {
    fn from(service: Service) -> Self {
        match service {
            Service::Google => CalendarService::Google,
            Service::Microsoft => CalendarService::Microsoft,
            Service::Zoho => CalendarService::Zoho,
            Service::CalDav => CalendarService::CalDav,
        }
    }
}

impl From<CalendarService> for Service {
    fn from(service: CalendarService) -> Self {
        match service {
            CalendarService::Google => Service::Google,
            CalendarService::Microsoft => Service::Microsoft,
            CalendarService::Zoho => Service::Zoho,
            CalendarService::CalDav => Service::CalDav,
        }
    }
}

/// An account whose calendars are connected. Its id is its own, and not a mail account's.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct CalendarAccount {
    pub id: String,
    pub service: CalendarService,
    pub email: String,
    /// Only CalDAV has one: where its password was given. Signing in again goes there
    /// (`add_caldav_calendar`), and nowhere the address may lead to by now.
    pub server: Option<String>,
}

impl From<&core::Account> for CalendarAccount {
    fn from(account: &core::Account) -> Self {
        CalendarAccount {
            id: account.id.clone(),
            service: account.service.into(),
            email: account.email.clone(),
            server: account.server.clone(),
        }
    }
}

/// One calendar of an account.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct CalendarInfo {
    pub id: String,
    pub account_id: String,
    pub name: String,
    /// `0xRRGGBB`, as the provider shows it.
    pub color: Option<u32>,
    /// Events can be added, moved and deleted.
    pub writable: bool,
    /// The account's own: where new events and its invitations go.
    pub primary: bool,
    /// Shown here: as the user set it (`set_calendar_shown`), else as at its provider.
    pub shown: bool,
    /// Its provider can make a video link for its events.
    pub video: bool,
    /// What is in it takes the user's own time, unlike a colleague's calendar they see.
    pub own: bool,
    /// An invitation there can be answered from here.
    pub answers: bool,
    /// Its provider writes to the guests: where it does not, nobody can be invited.
    pub invites: bool,
}

/// When an event starts or ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum EventTime {
    /// Milliseconds since 1970.
    At { ms: i64 },
    /// A whole day, wherever one is.
    Day { day: CalendarDay },
}

impl From<When> for EventTime {
    fn from(when: When) -> Self {
        match when {
            When::At(at) => EventTime::At {
                ms: at.timestamp_millis(),
            },
            When::Day(day) => EventTime::Day { day: day.into() },
        }
    }
}

fn date(day: CalendarDay) -> Result<NaiveDate> {
    NaiveDate::from_ymd_opt(day.year, day.month, day.day).ok_or_else(|| failed("Not a day."))
}

fn moment(ms: i64) -> Result<DateTime<Local>> {
    let at = Local.timestamp_millis_opt(ms).single();
    at.ok_or_else(|| failed("Not a time."))
}

impl TryFrom<EventTime> for When {
    type Error = CalendarError;

    fn try_from(time: EventTime) -> Result<Self> {
        Ok(match time {
            EventTime::At { ms } => When::At(moment(ms)?.to_utc()),
            EventTime::Day { day } => When::Day(date(day)?),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum EventAnswer {
    Waiting,
    Yes,
    Maybe,
    No,
}

impl From<core::Answer> for EventAnswer {
    fn from(answer: core::Answer) -> Self {
        match answer {
            core::Answer::Waiting => EventAnswer::Waiting,
            core::Answer::Yes => EventAnswer::Yes,
            core::Answer::Maybe => EventAnswer::Maybe,
            core::Answer::No => EventAnswer::No,
        }
    }
}

impl From<EventAnswer> for core::Answer {
    fn from(answer: EventAnswer) -> Self {
        match answer {
            EventAnswer::Waiting => core::Answer::Waiting,
            EventAnswer::Yes => core::Answer::Yes,
            EventAnswer::Maybe => core::Answer::Maybe,
            EventAnswer::No => core::Answer::No,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct EventGuest {
    pub email: String,
    pub name: String,
    pub answer: EventAnswer,
    pub optional: bool,
    /// Their provider could not write to them: they know nothing of it.
    pub unreached: bool,
}

impl From<core::Guest> for EventGuest {
    fn from(guest: core::Guest) -> Self {
        EventGuest {
            email: guest.email,
            name: guest.name,
            answer: guest.answer.into(),
            optional: guest.optional,
            unreached: guest.unreached,
        }
    }
}

impl From<EventGuest> for core::Guest {
    fn from(guest: EventGuest) -> Self {
        core::Guest {
            email: guest.email,
            name: guest.name,
            answer: guest.answer.into(),
            optional: guest.optional,
            unreached: guest.unreached,
        }
    }
}

/// One event as it falls on the calendar: a repeating one is one `CalendarEvent` per time.
/// Give back the one the user saw to change it: a change made elsewhere since is told by it.
/// Everything in it was written by whoever made it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct CalendarEvent {
    pub id: String,
    pub account_id: String,
    pub calendar_id: String,
    /// The id its invitation email carries (iCalendar's `UID`), the same in every calendar.
    pub uid: String,
    /// The provider's id for the whole series, for a repeating event.
    pub series: Option<String>,
    /// When the series has this time of it (iCalendar's `RECURRENCE-ID`).
    pub original: Option<EventTime>,
    pub changed_alone: bool,
    pub title: String,
    pub start: EventTime,
    /// The first moment, or day, after it.
    pub end: EventTime,
    pub place: String,
    pub notes: String,
    /// Where to join by video.
    pub join: Option<String>,
    /// Its page at the provider.
    pub page: Option<String>,
    pub organizer: Option<EventGuest>,
    /// Who made it, when its organizer is a calendar and nobody.
    pub made_by: Option<EventGuest>,
    pub guests: Vec<EventGuest>,
    /// The user made it: deleting it cancels it for everyone.
    pub mine: bool,
    pub can_change: bool,
    /// The user's own answer, `None` when nobody asked them.
    pub answer: Option<EventAnswer>,
    /// Shown as free: it holds no time.
    pub free: bool,
    /// Its title is hidden from the user: it is someone else's.
    pub private: bool,
    /// The user marked it private: others do not see what it is.
    pub marked_private: bool,
    pub can_set_free: bool,
    pub can_set_private: bool,
    /// Minutes before it starts.
    pub reminder: Option<u32>,
    /// Its own colour, in place of its calendar's.
    pub color: Option<u32>,
}

impl From<core::Event> for CalendarEvent {
    fn from(event: core::Event) -> Self {
        CalendarEvent {
            id: event.id,
            account_id: event.account,
            calendar_id: event.calendar,
            uid: event.uid,
            series: event.series,
            original: event.original.map(EventTime::from),
            changed_alone: event.changed_alone,
            title: event.title,
            start: event.start.into(),
            end: event.end.into(),
            place: event.place,
            notes: event.notes,
            join: event.join,
            page: event.page,
            organizer: event.organizer.map(EventGuest::from),
            made_by: event.made_by.map(EventGuest::from),
            guests: event.guests.into_iter().map(EventGuest::from).collect(),
            mine: event.mine,
            can_change: event.can_change,
            answer: event.answer.map(EventAnswer::from),
            free: event.free,
            private: event.private,
            marked_private: event.marked_private,
            can_set_free: event.can_set_free,
            can_set_private: event.can_set_private,
            reminder: event.reminder,
            color: event.color,
        }
    }
}

impl TryFrom<CalendarEvent> for core::Event {
    type Error = CalendarError;

    fn try_from(event: CalendarEvent) -> Result<Self> {
        Ok(core::Event {
            id: event.id,
            account: event.account_id,
            calendar: event.calendar_id,
            uid: event.uid,
            series: event.series,
            original: event.original.map(When::try_from).transpose()?,
            changed_alone: event.changed_alone,
            title: event.title,
            start: event.start.try_into()?,
            end: event.end.try_into()?,
            place: event.place,
            notes: event.notes,
            join: event.join,
            page: event.page,
            organizer: event.organizer.map(core::Guest::from),
            made_by: event.made_by.map(core::Guest::from),
            guests: event.guests.into_iter().map(core::Guest::from).collect(),
            mine: event.mine,
            can_change: event.can_change,
            answer: event.answer.map(core::Answer::from),
            free: event.free,
            private: event.private,
            marked_private: event.marked_private,
            can_set_free: event.can_set_free,
            can_set_private: event.can_set_private,
            reminder: event.reminder,
            color: event.color,
        })
    }
}

/// An event as the user wrote it, to make one or to change one. How a repeating event repeats
/// stays as it is.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct EventDraft {
    /// `new_event_key()`, one per new event written: asked for again after `Unsure`, it is
    /// made once.
    pub key: String,
    pub title: String,
    pub start: EventTime,
    pub end: EventTime,
    pub place: String,
    pub notes: String,
    /// Everyone invited, the user left out.
    pub guests: Vec<EventGuest>,
    pub reminder: Option<u32>,
    pub free: bool,
    pub marked_private: bool,
    /// A new event asks its provider for a video link.
    pub video: bool,
}

impl EventDraft {
    /// `event` is the one changed: its colour stays.
    fn to_core(&self, event: Option<&core::Event>) -> Result<core::Draft> {
        Ok(core::Draft {
            key: self.key.clone(),
            title: self.title.trim().to_string(),
            start: self.start.try_into()?,
            end: self.end.try_into()?,
            place: self.place.trim().to_string(),
            notes: self.notes.clone(),
            guests: (self.guests.iter().cloned())
                .map(core::Guest::from)
                .collect(),
            repeat: None,
            was: None,
            reminder: self.reminder,
            color: event.and_then(|event| event.color),
            free: self.free,
            marked_private: self.marked_private,
            video: self.video,
            agreed: 0,
        })
    }
}

/// Which times of a repeating event are meant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum EventTimes {
    This,
    /// This one and those after it.
    Following,
    All,
}

impl From<EventTimes> for Times {
    fn from(times: EventTimes) -> Self {
        match times {
            EventTimes::This => Times::This,
            EventTimes::Following => Times::Following,
            EventTimes::All => Times::All,
        }
    }
}

impl From<Times> for EventTimes {
    fn from(times: Times) -> Self {
        match times {
            Times::This => EventTimes::This,
            Times::Following => EventTimes::Following,
            Times::All => EventTimes::All,
        }
    }
}

/// What is known of an account's calendars for the months asked for.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct CalendarAgenda {
    pub account_id: String,
    pub calendars: Vec<CalendarInfo>,
    /// Every event once.
    pub events: Vec<CalendarEvent>,
    /// The first day of each month all that takes the user's time is known for: a day
    /// without events is free only in one of these.
    pub known_months: Vec<CalendarDay>,
    /// Every calendar was read now. When not, some show what was kept of them before.
    pub is_whole: bool,
}

/// A stretch of time, in milliseconds since 1970.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct TimeStretch {
    pub start_ms: i64,
    pub end_ms: i64,
}

/// The connected accounts and what the user chose to see, as they are kept.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Book {
    accounts: Vec<core::Account>,
    /// The calendars turned on or off here, by account and then by calendar.
    shown: BTreeMap<String, BTreeMap<String, bool>>,
}

impl Book {
    fn account(&self, id: &str) -> Result<&core::Account> {
        let found = self.accounts.iter().find(|account| account.id == id);
        found.ok_or_else(|| failed("There is no such calendar account."))
    }

    fn info(&self, calendar: &core::Calendar) -> CalendarInfo {
        let chosen = self.shown.get(&calendar.account);
        let chosen = chosen.and_then(|shown| shown.get(&calendar.id));
        CalendarInfo {
            id: calendar.id.clone(),
            account_id: calendar.account.clone(),
            name: calendar.name.clone(),
            color: calendar.color,
            writable: calendar.writable,
            primary: calendar.primary,
            shown: chosen.copied().unwrap_or(calendar.shown),
            video: calendar.video,
            own: calendar.own,
            answers: calendar.answers,
            invites: calendar.invites,
        }
    }

    fn agenda(&self, account: &str, agenda: &kept::Agenda, is_whole: bool) -> CalendarAgenda {
        let known = agenda.months.keys().filter(|month| agenda.knows(**month));
        CalendarAgenda {
            account_id: account.to_string(),
            calendars: agenda.calendars.iter().map(|c| self.info(c)).collect(),
            events: (agenda.events().into_iter())
                .map(CalendarEvent::from)
                .collect(),
            known_months: known.map(|month| month.first_day().into()).collect(),
            is_whole,
        }
    }
}

/// The engine's side of the calendars.
#[derive(Default)]
pub(crate) struct Calendars {
    google: Option<core::Config>,
    microsoft: Option<core::Config>,
    store: Mutex<Option<Arc<Store>>>,
    /// Held while the book, or what is kept of an account, is changed: what was read of one
    /// that was removed meanwhile is not kept again.
    keeping: Mutex<()>,
    providers: Mutex<HashMap<String, Arc<dyn core::Provider>>>,
    /// Counts, by account, the readings started and the changes asked for: a reading that one
    /// of them overtook is not kept over what came after.
    turns: Mutex<HashMap<String, u64>>,
    pending: Mutex<HashMap<String, core::Authorization>>,
}

impl Calendars {
    pub(crate) fn new(config: &EngineConfig) -> Self {
        let microsoft = config.microsoft_calendar_client_id.as_deref();
        let microsoft = microsoft.or(config.microsoft_client_id.as_deref());
        let google = config.google_calendar_client_id.as_deref();
        Calendars {
            google: google.and_then(|id| core::Config::new(Service::Google, id, None)),
            microsoft: microsoft.and_then(|id| core::Config::new(Service::Microsoft, id, None)),
            ..Default::default()
        }
    }

    fn store(&self) -> Result<Arc<Store>> {
        Engine::shared(&self.store, kept::STORE).map_err(|error| failed(&error.to_string()))
    }

    fn config(&self, service: Service) -> Result<core::Config> {
        let config = match service {
            Service::Google => &self.google,
            Service::Microsoft => &self.microsoft,
            Service::Zoho | Service::CalDav => &None,
        };
        config.clone().ok_or(CalendarError::NotSetUp)
    }

    /// The account's calendars at its provider, with its sign-in from the Keychain.
    fn provider(&self, account: &core::Account) -> Result<Arc<dyn core::Provider>> {
        if let Some(provider) = locked(&self.providers).get(&account.id) {
            return Ok(provider.clone());
        }
        let provider: Arc<dyn core::Provider> = match account.service {
            Service::CalDav => caldav::open(account)?.into(),
            service => {
                let tokens = core::Tokens::saved(self.config(service)?, account)?;
                core::provider(account, tokens).into()
            }
        };
        locked(&self.providers).insert(account.id.clone(), provider.clone());
        Ok(provider)
    }

    /// What was read of the account until now is out of date.
    fn next_turn(&self, account_id: &str) -> u64 {
        let mut turns = locked(&self.turns);
        let turn = turns.entry(account_id.to_string()).or_default();
        *turn += 1;
        *turn
    }

    fn is_turn(&self, account_id: &str, turn: u64) -> bool {
        locked(&self.turns).get(account_id) == Some(&turn)
    }

    /// The account is signed in to, now or again.
    fn keep(&self, account: core::Account) -> Result<CalendarAccount> {
        let signed_in = CalendarAccount::from(&account);
        locked(&self.providers).remove(&account.id);
        self.store()?.update(BOOK, |book: &mut Book| {
            match book.accounts.iter_mut().find(|one| one.id == account.id) {
                Some(known) => *known = account,
                None => book.accounts.push(account),
            }
        })?;
        Ok(signed_in)
    }
}

/// The months from the one of `from` to the one of `to`.
fn months(from: CalendarDay, to: CalendarDay) -> Result<Vec<kept::Month>> {
    let mut months = kept::Month::between(date(from)?, date(to)?);
    months.truncate(MOST_MONTHS);
    Ok(months)
}

#[uniffi::export]
impl Engine {
    /// The accounts whose calendars are connected. Disk.
    pub fn calendar_accounts(&self) -> Result<Vec<CalendarAccount>> {
        let book = self.calendar_book()?;
        Ok(book.accounts.iter().map(CalendarAccount::from).collect())
    }

    /// Starts signing in to a Google or Microsoft account's calendars: open the page in
    /// `ASWebAuthenticationSession`, which comes back to `redirect_uri`, then
    /// `finish_calendar_sign_in`. `hint` is the address to fill in on the page. `NotSetUp`
    /// without a client for it (`EngineConfig`), and for the other services. Memory only.
    pub fn begin_calendar_sign_in(
        &self,
        service: CalendarService,
        redirect_uri: String,
        hint: Option<String>,
    ) -> Result<SignInRequest> {
        let config = self.calendars.config(service.into())?;
        let (authorization, url) =
            core::Authorization::start(config, &redirect_uri, hint.as_deref())?;
        let id = mail::random_hex(16)?;
        let mut pending = locked(&self.calendars.pending);
        // A browser that never came back is forgotten.
        if pending.len() >= 8 {
            pending.clear();
        }
        pending.insert(id.clone(), authorization);
        Ok(SignInRequest { id, url })
    }

    /// Finishes it with the address the browser came back to, and keeps the account, its
    /// sign-in in the Keychain. Signing in to one that is connected renews it. Network.
    pub fn finish_calendar_sign_in(
        &self,
        request_id: String,
        callback_url: String,
    ) -> Result<CalendarAccount> {
        let authorization = locked(&self.calendars.pending)
            .remove(&request_id)
            .ok_or_else(|| failed("That sign-in is over. Please start again."))?;
        let signed_in = authorization.finish(&callback_url)?;
        let _keeping = locked(&self.calendars.keeping);
        let known = self.calendar_book()?.accounts;
        signed_in.save_and(&known, |account| self.calendars.keep(account.clone()))
    }

    /// The user closed the page: the sign-in is over. Memory only.
    pub fn cancel_calendar_sign_in(&self, request_id: String) {
        locked(&self.calendars.pending).remove(&request_id);
    }

    /// Connects the calendars of a CalDAV server (iCloud, Fastmail, Nextcloud) with a
    /// password, kept in the Keychain. `server` is empty to find it from the address: one of
    /// another organisation is not sent the password, and is named (`Elsewhere`). Network.
    pub fn add_caldav_calendar(
        &self,
        user: String,
        password: String,
        server: String,
    ) -> Result<CalendarAccount> {
        let connected = caldav::connect(&caldav::SignInAsked {
            user,
            password,
            server,
        })?;
        let _keeping = locked(&self.calendars.keeping);
        let saved = connected.save(&self.calendar_book()?.accounts)?;
        let kept = self.calendars.keep(saved.account.clone());
        if kept.is_err() {
            saved.undo().ok();
        }
        kept
    }

    /// Forgets a connected account: its sign-in, and everything kept of its calendars.
    /// Nothing changes at its provider. Disk and Keychain.
    pub fn remove_calendar_account(&self, account_id: String) -> Result<()> {
        let _keeping = locked(&self.calendars.keeping);
        self.calendar_book()?.account(&account_id)?;
        let store = self.calendars.store()?;
        locked(&self.calendars.providers).remove(&account_id);
        // The sign-in first: an account that is still listed can be removed again.
        core::signin::forget(&account_id)?;
        kept::remove(&store, &account_id)?;
        store.update(BOOK, |book: &mut Book| {
            book.accounts.retain(|account| account.id != account_id);
            book.shown.remove(&account_id);
        })?;
        Ok(())
    }

    /// Shows or hides a calendar here, whatever its provider does. Disk.
    pub fn set_calendar_shown(
        &self,
        account_id: String,
        calendar_id: String,
        shown: bool,
    ) -> Result<()> {
        let _keeping = locked(&self.calendars.keeping);
        self.calendar_book()?.account(&account_id)?;
        self.calendars.store()?.update(BOOK, |book: &mut Book| {
            let of_account = book.shown.entry(account_id).or_default();
            of_account.insert(calendar_id, shown);
        })?;
        Ok(())
    }

    /// What was kept of every account the last time, for the months from the one of `from` to
    /// the one of `to`: what to show at once, and offline. Disk.
    pub fn kept_events(&self, from: CalendarDay, to: CalendarDay) -> Result<Vec<CalendarAgenda>> {
        let months = months(from, to)?;
        let (book, store) = (self.calendar_book()?, self.calendars.store()?);
        let agendas = book.accounts.iter().map(|account| {
            let agenda = kept::load(&store, account, &months);
            book.agenda(&account.id, &agenda, false)
        });
        Ok(agendas.collect())
    }

    /// Reads an account's calendars at its provider for those months (fourteen at most), and
    /// keeps them. A calendar that could not be read shows what was kept of it
    /// (`CalendarAgenda::is_whole`). One that another reading of the account or a change to it
    /// overtook is not kept: leave it out, and read again. Network.
    pub fn refresh_events(
        &self,
        account_id: String,
        from: CalendarDay,
        to: CalendarDay,
    ) -> Result<CalendarAgenda> {
        let months = months(from, to)?;
        let store = self.calendars.store()?;
        let account = self.calendar_book()?.account(&account_id)?.clone();
        let provider = self.calendars.provider(&account)?;
        let turn = self.calendars.next_turn(&account_id);
        let read = kept::refresh(&store, &account, &*provider, &months);
        let (agenda, trouble) = read.map_err(|error| self.calendar_error(&account_id, error))?;
        if trouble.as_ref().is_some_and(|e| e.is::<mail::SignedOut>()) {
            return Err(CalendarError::SignedOut {
                account_id: Some(account_id),
            });
        }
        let _keeping = locked(&self.calendars.keeping);
        let book = self.calendar_book()?;
        book.account(&account_id)?;
        if self.calendars.is_turn(&account_id, turn) {
            kept::keep(&store, &account_id, &agenda);
        }
        Ok(book.agenda(&account_id, &agenda, trouble.is_none()))
    }

    /// Makes an event. Its guests get their invitation from the provider. Network.
    pub fn create_event(
        &self,
        account_id: String,
        calendar_id: String,
        draft: EventDraft,
    ) -> Result<CalendarEvent> {
        let draft = draft.to_core(None)?;
        self.at_provider(&account_id, |provider| {
            provider.create(&calendar_id, &draft).map(Into::into)
        })
    }

    /// Changes in `event`, as the user saw it, what `draft` has otherwise. Its guests are
    /// told. For a repeating one, `event_update_times` says what can be asked for. Network.
    pub fn update_event(
        &self,
        event: CalendarEvent,
        draft: EventDraft,
        times: EventTimes,
    ) -> Result<CalendarEvent> {
        let event = core::Event::try_from(event)?;
        let draft = draft.to_core(Some(&event))?;
        self.at_provider(&event.account, |provider| {
            provider
                .update(&event, &draft, times.into())
                .map(Into::into)
        })
    }

    /// Deletes an event. Its guests are told that it is cancelled. Network.
    pub fn delete_event(&self, event: CalendarEvent, times: EventTimes) -> Result<()> {
        let event = core::Event::try_from(event)?;
        self.at_provider(&event.account, |provider| {
            provider.delete(&event, times.into())
        })
    }

    /// Answers an invitation. Its organizer gets the answer from the provider. Network.
    pub fn answer_event(
        &self,
        event: CalendarEvent,
        answer: EventAnswer,
        times: EventTimes,
    ) -> Result<()> {
        let event = core::Event::try_from(event)?;
        self.at_provider(&event.account, |provider| {
            provider.answer(&event, answer.into(), times.into())
        })
    }

    /// Which times of a repeating event can be deleted, one for an event that is there once.
    /// Disk.
    pub fn event_delete_times(&self, event: CalendarEvent) -> Result<Vec<EventTimes>> {
        let event = core::Event::try_from(event)?;
        self.event_times(&event, None)
    }

    /// Which times of a repeating event can be changed to `draft`. Disk.
    pub fn event_update_times(
        &self,
        event: CalendarEvent,
        draft: EventDraft,
    ) -> Result<Vec<EventTimes>> {
        let event = core::Event::try_from(event)?;
        let draft = draft.to_core(Some(&event))?;
        self.event_times(&event, Some(&draft))
    }
}

impl Engine {
    fn calendar_book(&self) -> Result<Book> {
        Ok(self.calendars.store()?.load_or_new(BOOK)?)
    }

    fn event_times(
        &self,
        event: &core::Event,
        draft: Option<&core::Draft>,
    ) -> Result<Vec<EventTimes>> {
        let service = self.calendar_book()?.account(&event.account)?.service;
        let times = series::choices(service, event, draft);
        Ok(times.iter().copied().map(EventTimes::from).collect())
    }

    /// Asks for a change.
    fn at_provider<T>(
        &self,
        account_id: &str,
        ask: impl FnOnce(&dyn core::Provider) -> anyhow::Result<T>,
    ) -> Result<T> {
        let account = self.calendar_book()?.account(account_id)?.clone();
        let provider = self.calendars.provider(&account)?;
        // What is read meanwhile may have it or not.
        self.calendars.next_turn(account_id);
        let done = ask(&*provider);
        self.calendars.next_turn(account_id);
        done.map_err(|error| self.calendar_error(account_id, error))
    }

    /// Signed out, the account opens again with its next sign-in.
    fn calendar_error(&self, account_id: &str, error: anyhow::Error) -> CalendarError {
        match CalendarError::from(error) {
            CalendarError::SignedOut { .. } => {
                locked(&self.calendars.providers).remove(account_id);
                CalendarError::SignedOut {
                    account_id: Some(account_id.to_string()),
                }
            }
            other => other,
        }
    }
}

/// A key for a new event (`EventDraft::key`). Memory only.
#[uniffi::export]
pub fn new_event_key() -> String {
    core::Draft::new_key()
}

/// The events that take the time from `start_ms` to `end_ms`, those of whole days last.
/// `moved`, the event that would be there, is not in its own way, nor are its copies in other
/// calendars. Memory only.
#[uniffi::export]
pub fn event_clashes(
    events: Vec<CalendarEvent>,
    moved: Option<CalendarEvent>,
    stretch: TimeStretch,
) -> Result<Vec<CalendarEvent>> {
    let events = to_core(events)?;
    let moved = moved.map(core::Event::try_from).transpose()?;
    let start = When::At(moment(stretch.start_ms)?.to_utc());
    let end = When::At(moment(stretch.end_ms)?.to_utc());
    let found = planning::clashes(&events, moved.as_ref(), start, end);
    Ok(found.into_iter().cloned().map(Into::into).collect())
}

/// Up to `count` free times as long as `near`, in working hours and closest to it, none
/// before `earliest_ms`: other times to offer for a meeting. `moved` as in `event_clashes`.
/// Memory only.
#[uniffi::export]
pub fn free_times(
    events: Vec<CalendarEvent>,
    moved: Option<CalendarEvent>,
    near: TimeStretch,
    earliest_ms: i64,
    count: u32,
) -> Result<Vec<TimeStretch>> {
    let mut events = to_core(events)?;
    if let Some(moved) = moved.map(core::Event::try_from).transpose()? {
        events.retain(|event| !event.is_copy_of(&moved));
    }
    let length = Duration::milliseconds(near.end_ms.saturating_sub(near.start_ms));
    let found = planning::free_times(
        &events,
        moment(near.start_ms)?,
        length,
        moment(earliest_ms)?,
        |_| false,
        count as usize,
    );
    let times = found.into_iter().map(|(start, end)| TimeStretch {
        start_ms: start.timestamp_millis(),
        end_ms: end.timestamp_millis(),
    });
    Ok(times.collect())
}

fn to_core(events: Vec<CalendarEvent>) -> Result<Vec<core::Event>> {
    events.into_iter().map(core::Event::try_from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::engine;
    use chrono::Utc;
    use nimbra_core::calendar::{Answer, Repeats, busy, search};

    /// A provider with one calendar and one meeting, on the 10th at 9.
    #[derive(Default)]
    struct Fake {
        account: String,
        signed_out: bool,
        /// Run while the events are read, once.
        meanwhile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        answered: Mutex<Vec<(String, Answer, Times)>>,
    }

    impl Fake {
        fn calendar(&self) -> core::Calendar {
            core::Calendar {
                id: "work".into(),
                account: self.account.clone(),
                name: "Work".into(),
                color: Some(0x3f51b5),
                writable: true,
                primary: true,
                shown: true,
                video: true,
                own: true,
                answers: true,
                invites: true,
                reminds: Default::default(),
                own_reminders: false,
                deletable: false,
                keeps_private: true,
                keeps_free: true,
            }
        }

        fn event(&self, draft: &core::Draft) -> core::Event {
            core::Event {
                id: "e1".into(),
                account: self.account.clone(),
                calendar: "work".into(),
                uid: "e1@example.com".into(),
                series: None,
                original: None,
                changed_alone: false,
                title: draft.title.clone(),
                start: draft.start,
                end: draft.end,
                place: draft.place.clone(),
                notes: draft.notes.clone(),
                join: None,
                page: None,
                organizer: None,
                made_by: None,
                guests: draft.guests.clone(),
                mine: true,
                can_change: true,
                answer: Some(Answer::Waiting),
                free: draft.free,
                private: false,
                marked_private: false,
                can_set_free: true,
                can_set_private: true,
                reminder: draft.reminder,
                color: draft.color,
            }
        }
    }

    impl core::Provider for Fake {
        fn calendars(&self) -> anyhow::Result<Vec<core::Calendar>> {
            if self.signed_out {
                return Err(mail::SignedOut {
                    account: self.account.clone(),
                }
                .into());
            }
            Ok(vec![self.calendar()])
        }

        fn events(
            &self,
            _: &str,
            from: DateTime<Utc>,
            _: DateTime<Utc>,
        ) -> anyhow::Result<Vec<core::Event>> {
            if let Some(meanwhile) = locked(&self.meanwhile).take() {
                meanwhile();
            }
            let at = from + Duration::days(9) + Duration::hours(9);
            Ok(vec![self.event(&core::Draft {
                key: String::new(),
                title: "Review".into(),
                start: When::At(at),
                end: When::At(at + Duration::hours(1)),
                place: String::new(),
                notes: String::new(),
                guests: Vec::new(),
                repeat: None,
                was: None,
                reminder: None,
                color: Some(0xd50000),
                free: false,
                marked_private: false,
                video: false,
                agreed: 0,
            })])
        }

        fn search(&self, _: &str, _: &search::Asked) -> anyhow::Result<search::Found> {
            unreachable!()
        }

        fn create(&self, _: &str, draft: &core::Draft) -> anyhow::Result<core::Event> {
            Ok(self.event(draft))
        }

        fn update(
            &self,
            _: &core::Event,
            draft: &core::Draft,
            _: Times,
        ) -> anyhow::Result<core::Event> {
            Ok(self.event(draft))
        }

        fn repeats(&self, _: &core::Event) -> anyhow::Result<Repeats> {
            unreachable!()
        }

        fn delete(&self, _: &core::Event, _: Times) -> anyhow::Result<()> {
            Err(core::Changed.into())
        }

        fn answer(&self, event: &core::Event, answer: Answer, times: Times) -> anyhow::Result<()> {
            locked(&self.answered).push((event.id.clone(), answer, times));
            Ok(())
        }

        fn busy(
            &self,
            _: &[String],
            _: DateTime<Utc>,
            _: DateTime<Utc>,
        ) -> anyhow::Result<Vec<busy::Seen>> {
            unreachable!()
        }

        fn create_calendar(&self, _: &str) -> anyhow::Result<core::Calendar> {
            unreachable!()
        }

        fn delete_calendar(&self, _: &str) -> anyhow::Result<()> {
            unreachable!()
        }
    }

    /// A Google account connected to the test engine, whose provider is `fake`.
    fn connect(engine: &Engine, fake: Fake) -> (String, Arc<Fake>) {
        let id = mail::new_account_id().unwrap();
        let fake = Arc::new(Fake {
            account: id.clone(),
            ..fake
        });
        let account = core::Account {
            id: id.clone(),
            service: Service::Google,
            email: format!("{id}@example.com"),
            identity: None,
            region: None,
            server: None,
        };
        engine.calendars.keep(account).unwrap();
        locked(&engine.calendars.providers).insert(id.clone(), fake.clone());
        (id, fake)
    }

    const DECEMBER: CalendarDay = CalendarDay {
        year: 2026,
        month: 12,
        day: 5,
    };

    fn kept_of(engine: &Engine, id: &str) -> Option<CalendarAgenda> {
        let all = engine.kept_events(DECEMBER, DECEMBER).unwrap();
        all.into_iter().find(|agenda| agenda.account_id == id)
    }

    #[test]
    fn what_was_read_is_there_offline_and_a_removed_account_leaves_nothing() {
        let engine = engine();
        let (id, _) = connect(&engine, Fake::default());
        assert!(kept_of(&engine, &id).unwrap().events.is_empty());
        let read = engine
            .refresh_events(id.clone(), DECEMBER, DECEMBER)
            .unwrap();
        assert!(read.is_whole);
        assert_eq!(read.events.len(), 1);
        assert_eq!(read.known_months, [CalendarDay { day: 1, ..DECEMBER }]);
        assert_eq!(kept_of(&engine, &id).unwrap().events, read.events);

        engine
            .set_calendar_shown(id.clone(), "work".into(), false)
            .unwrap();
        assert!(!kept_of(&engine, &id).unwrap().calendars[0].shown);

        engine.remove_calendar_account(id.clone()).unwrap();
        assert!(kept_of(&engine, &id).is_none());
        let names = engine.calendars.store().unwrap().names("events-");
        assert!(!names.iter().any(|name| name.contains(&id)));
        assert!(matches!(
            engine.refresh_events(id, DECEMBER, DECEMBER),
            Err(CalendarError::Failed { .. })
        ));
    }

    #[test]
    fn an_event_comes_back_to_its_provider_as_the_user_saw_it() {
        let engine = engine();
        let (id, fake) = connect(&engine, Fake::default());
        let read = engine
            .refresh_events(id.clone(), DECEMBER, DECEMBER)
            .unwrap();
        let event = read.events[0].clone();
        let there = core::Event::try_from(event.clone()).unwrap();
        assert_eq!(CalendarEvent::from(there), event);

        engine
            .answer_event(event.clone(), EventAnswer::Yes, EventTimes::This)
            .unwrap();
        let answered = locked(&fake.answered).clone();
        assert_eq!(answered, [("e1".to_string(), Answer::Yes, Times::This)]);

        let draft = EventDraft {
            key: String::new(),
            title: " Review of the plans ".into(),
            start: event.start,
            end: event.end,
            place: String::new(),
            notes: String::new(),
            guests: Vec::new(),
            reminder: None,
            free: false,
            marked_private: false,
            video: false,
        };
        assert_eq!(
            engine
                .event_update_times(event.clone(), draft.clone())
                .unwrap(),
            [EventTimes::This]
        );
        let changed = engine
            .update_event(event.clone(), draft, EventTimes::This)
            .unwrap();
        assert_eq!(changed.title, "Review of the plans");
        // Its colour is not in the draft, and stays.
        assert_eq!(changed.color, event.color);

        assert!(matches!(
            engine.delete_event(event, EventTimes::This),
            Err(CalendarError::Changed)
        ));
    }

    #[test]
    fn a_reading_that_a_change_overtook_is_not_kept() {
        let engine = engine();
        let (id, fake) = connect(&engine, Fake::default());
        let read = || engine.refresh_events(id.clone(), DECEMBER, DECEMBER);
        let event = read().unwrap().events[0].clone();
        let is_kept = || !kept_of(&engine, &id).unwrap().events.is_empty();
        assert!(is_kept());
        let store = engine.calendars.store().unwrap();
        kept::remove(&store, &id).unwrap();

        let (there, of) = (Arc::downgrade(&engine), event.clone());
        *locked(&fake.meanwhile) = Some(Box::new(move || {
            let engine = there.upgrade().unwrap();
            engine
                .answer_event(of, EventAnswer::Yes, EventTimes::This)
                .unwrap();
        }));
        assert_eq!(read().unwrap().events.len(), 1);
        assert!(!is_kept());
        read().unwrap();
        assert!(is_kept());
    }

    #[test]
    fn half_a_change_to_a_series_says_which_half() {
        let said = |half: series::HalfDone| CalendarError::from(anyhow::Error::from(half));
        assert!(matches!(said(series::HalfDone::Both), CalendarError::Twice));
        assert!(matches!(
            said(series::HalfDone::TakenBack),
            CalendarError::TakenBack
        ));
    }

    #[test]
    fn a_sign_in_that_ended_names_its_account_and_is_opened_afresh() {
        let engine = engine();
        let fake = Fake {
            signed_out: true,
            ..Fake::default()
        };
        let (id, _) = connect(&engine, fake);
        assert!(matches!(
            engine.refresh_events(id.clone(), DECEMBER, DECEMBER),
            Err(CalendarError::SignedOut { account_id: Some(of) }) if of == id
        ));
        assert!(!locked(&engine.calendars.providers).contains_key(&id));
    }

    #[test]
    fn a_sign_in_needs_its_client_and_ends_with_its_page() {
        let engine = engine();
        let begin =
            |service| engine.begin_calendar_sign_in(service, "msauth.x://auth".into(), None);
        // Google's mail client is not taken for the calendar's.
        for service in [
            CalendarService::Google,
            CalendarService::Zoho,
            CalendarService::CalDav,
        ] {
            assert!(matches!(begin(service), Err(CalendarError::NotSetUp)));
        }
        let config = |calendar: Option<&str>| EngineConfig {
            google_client_id: None,
            google_client_secret: None,
            microsoft_client_id: Some("mail".into()),
            push: false,
            inbox_categories: false,
            google_calendar_client_id: Some("calendar".into()),
            microsoft_calendar_client_id: calendar.map(Into::into),
        };
        let page = |config, service| {
            let config = Calendars::new(&config).config(service).unwrap();
            let started = core::Authorization::start(config, "app:/back", None);
            started.unwrap().1
        };
        assert!(page(config(None), Service::Microsoft).contains("client_id=mail"));
        assert!(page(config(Some("own")), Service::Microsoft).contains("client_id=own"));
        assert!(page(config(None), Service::Google).contains("client_id=calendar"));
        assert!(matches!(
            engine.finish_calendar_sign_in("gone".into(), "app:/back?code=c".into()),
            Err(CalendarError::Failed { .. })
        ));
    }

    #[test]
    fn a_time_taken_is_found_and_another_offered() {
        let fake = Fake::default();
        let noon = Local.with_ymd_and_hms(2026, 12, 16, 12, 0, 0).unwrap();
        let from = noon.to_utc() - Duration::days(9) - Duration::hours(9);
        let events: Vec<CalendarEvent> = core::Provider::events(&fake, "work", from, from)
            .unwrap()
            .into_iter()
            .map(Into::into)
            .collect();
        let near = TimeStretch {
            start_ms: noon.timestamp_millis(),
            end_ms: (noon + Duration::minutes(30)).timestamp_millis(),
        };
        let clashes = |moved| event_clashes(events.clone(), moved, near).unwrap().len();
        assert_eq!(clashes(None), 1);
        assert_eq!(clashes(Some(events[0].clone())), 0);
        let offered = |moved| free_times(events.clone(), moved, near, near.start_ms, 3).unwrap();
        assert_eq!(offered(None).len(), 3);
        assert!(!offered(None).contains(&near));
        assert!(offered(Some(events[0].clone())).contains(&near));
        let backwards = TimeStretch {
            start_ms: near.end_ms,
            end_ms: near.start_ms,
        };
        assert!(
            free_times(events, None, backwards, 0, 3)
                .unwrap()
                .is_empty()
        );
        let no_day = EventTime::Day {
            day: CalendarDay {
                year: 2026,
                month: 2,
                day: 30,
            },
        };
        assert!(When::try_from(no_day).is_err());
    }
}
