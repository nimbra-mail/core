//! Calendars on a server that speaks CalDAV (RFC 4791): iCloud, Fastmail, Nextcloud, and any
//! other one signs in to with a password.
//!
//! An event is a file there (`ical`), with every time of a repeating one that was changed by
//! itself. A change rewrites that file as it is by then, only while it is the version just
//! read (`If-Match`), and leaves in it what is not known here. Where a server does not say
//! which version a file is, nothing in it is changed or deleted.
//!
//! - `signin`: finding the server, and the password.
//! - `dav`: one request, and what an answer says.
//! - `ical`, `times`: what a file has, and when its events are.
//! - `change`: what is written in it.
//! - `moving`: to another calendar.
//!
//! The server writes to the guests by itself where it can (RFC 6638,
//! `calendar-auto-schedule`). Where it cannot, nobody is invited (`Calendar::invites`): it is
//! never said that someone was told who was not.

use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use chrono::{DateTime, Duration, Utc};

use super::anew::{self, Anew};
use super::busy::Seen;
use super::repeat::from_its_first;
use super::search::{Asked, Found, Scanned};
use super::series::{self, Refused, Rule, Shift};
use super::{
    Account, Answer, Calendar, Changes, Draft, Event, Gone, Guest, MOST_GUESTS, MOST_IN_A_LINE,
    MOST_NOTES, NotAllowed, Provider, Reminds, Repeats, Service, Times, Unsure, When, colors,
    google, join_in, knows_who_hears, knows_who_loses, link, manage, moving as ways, one_line,
    same_address, short, stretch,
};
use dav::{APPLE, CALDAV, CALENDAR, DAV, Dav, Found as Place, xml};
use ical::{Component, Line};
use times::{Zones, stamp};

mod change;
mod dav;
mod ical;
mod moving;
pub(super) mod signin;
mod times;

pub use signin::{Asked as SignInAsked, Connected, Refused as SignInRefused, Saved, connect};

/// How far each way a search looks: a server is not asked for everything it ever had.
const SEARCHED: Duration = Duration::days(2 * 366);
/// How the calendar a server or an app makes first is called in its path.
const USUAL: [&str; 5] = ["default", "personal", "calendar", "home", "events"];
/// The most files asked for by name at once.
const MOST_NAMED: usize = 50;

/// The account's calendars, with the password saved for it. `SignedOut` when there is none.
/// Blocking (keychain).
pub fn open(account: &Account) -> Result<Box<dyn Provider>> {
    Ok(Box::new(CalDav::new(account, signin::saved(account)?)))
}

pub(super) struct CalDav {
    /// Signed in at the user's principal.
    signed_in: Dav,
    email: String,
    home: Mutex<Option<Arc<Home>>>,
    scanned: Scanned,
}

/// Where the user's calendars are, and what the server does for them.
struct Home {
    dav: Dav,
    principal: String,
    /// The user's own addresses, as the server knows them.
    addresses: Vec<String>,
    /// The server writes to the guests by itself.
    sends: bool,
    /// Where people's time is asked for.
    outbox: Option<String>,
    inbox: Option<String>,
}

/// One file: an event, or a series with the times of it changed alone.
#[derive(Clone)]
struct File {
    path: String,
    etag: Option<String>,
    calendar: Component,
}

impl File {
    fn read(path: &str, etag: Option<String>, text: &str) -> Result<Self> {
        Ok(File {
            path: path.into(),
            etag,
            calendar: Component::parse(text)?,
        })
    }

    /// The event itself, or the whole of a series.
    fn whole(&self) -> Option<&Component> {
        let mut events = self.calendar.children("VEVENT");
        events.find(|event| event.get("RECURRENCE-ID").is_none())
    }

    /// The times changed by themselves, those cancelled so included.
    fn alone(&self) -> impl Iterator<Item = &Component> {
        let events = self.calendar.children("VEVENT");
        events.filter(|event| event.get("RECURRENCE-ID").is_some())
    }

    fn repeats(&self) -> bool {
        self.whole().is_some_and(change::is_repeating)
    }

    /// The name of the event it has: one file has one, with all its times.
    fn uid(&self) -> String {
        let event = self.calendar.children("VEVENT").next();
        event
            .map(|event| event.said("UID").trim().to_string())
            .unwrap_or_default()
    }

    /// The version it was read as, which it must still be to be replaced or deleted.
    /// `NotAllowed` without one: someone else's change could be lost.
    fn version(&self) -> Result<&str> {
        let version = self.etag.as_deref().filter(|etag| is_version(etag));
        version.ok_or_else(|| NotAllowed.into())
    }
}

/// Whether an `ETag` names one version of a file and no other. A weak one can name several,
/// and `*` all of them.
fn is_version(etag: &str) -> bool {
    let is_plain = |c: char| !c.is_control();
    !etag.is_empty() && etag != "*" && !etag.starts_with("W/") && etag.chars().all(is_plain)
}

/// The same place, however its letters are written.
fn is_same_path(one: &str, other: &str) -> bool {
    one == other || crate::mailto::decode(one) == crate::mailto::decode(other)
}

/// The id of one time of what is at `path`.
fn time_id(path: &str, at: When) -> String {
    let at = match at {
        When::At(at) => stamp(at),
        When::Day(day) => day.format("%Y%m%d").to_string(),
    };
    format!("{path}#{at}")
}

/// The file an event is in, and which time of it that is.
fn place_of(id: &str) -> Result<(&str, Option<When>)> {
    match id.split_once('#') {
        None => Ok((id, None)),
        Some((path, at)) => {
            let at = Zones::default().when(&Line::new("", at));
            Ok((path, Some(at.ok_or(Gone)?)))
        }
    }
}

/// What an event is read for.
struct Reader<'a> {
    account: &'a str,
    calendar: &'a str,
    addresses: &'a [String],
}

impl Reader<'_> {
    fn is_own(&self, email: &str) -> bool {
        self.addresses.iter().any(|own| same_address(own, email))
    }

    /// `event`, which is from `span.0` until `span.1`.
    fn read(
        &self,
        event: &Component,
        span: (When, When),
        id: String,
        series: Option<String>,
        original: Option<When>,
    ) -> Option<Event> {
        if event.is("STATUS", "CANCELLED") {
            return None;
        }
        let (start, end) = stretch(span.0, span.1)?;
        let organizer = event.get("ORGANIZER").map(person);
        let organizer = organizer.filter(|who| !who.email.is_empty());
        let mine = organizer.as_ref().is_none_or(|who| self.is_own(&who.email));
        let own = event
            .all("ATTENDEE")
            .find(|line| self.is_own(&person(line).email));
        let guests = event
            .all("ATTENDEE")
            .filter(|line| !is_thing(line))
            .map(person);
        let guests = guests.filter(|guest| !guest.email.is_empty() && !self.is_own(&guest.email));
        let one = |name: &str| short(one_line(&event.said(name)), MOST_IN_A_LINE);
        let place = one("LOCATION");
        let notes = short(google::plain(event.said("DESCRIPTION").trim()), MOST_NOTES);
        let call = ["CONFERENCE", "X-GOOGLE-CONFERENCE"].iter();
        let call = call
            .filter_map(|name| event.get(name))
            .find_map(|line| link(&line.value));
        Some(Event {
            id,
            account: self.account.into(),
            calendar: self.calendar.into(),
            uid: event.said("UID").trim().to_string(),
            series,
            original,
            changed_alone: false,
            title: one("SUMMARY"),
            start,
            end,
            join: call.or_else(|| join_in(&place, &notes)),
            place,
            notes,
            page: None,
            organizer,
            made_by: None,
            guests: guests.take(MOST_GUESTS).collect(),
            mine,
            can_change: mine,
            answer: own.filter(|_| !mine).map(answer_of),
            free: event.is("TRANSP", "TRANSPARENT"),
            private: false,
            marked_private: event.is("CLASS", "PRIVATE") || event.is("CLASS", "CONFIDENTIAL"),
            can_set_free: true,
            can_set_private: mine,
            reminder: change::reminder(event, start),
            color: None,
        })
    }

    /// The whole of a series, or the one event there is.
    fn whole(&self, file: &File) -> Option<Event> {
        let event = file.whole()?;
        let span = times::span(event, &Zones::of(&file.calendar))?;
        let series = file.repeats().then(|| file.path.clone());
        self.read(event, span, file.path.clone(), series, None)
    }

    /// Each event of `file` that has some of the time from `from` until `to`.
    fn times(&self, file: &File, from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<Event> {
        let zones = Zones::of(&file.calendar);
        let mut events: Vec<Event> = Vec::new();
        let series = file.repeats().then(|| file.path.clone());
        let mut alone = Vec::new();
        for event in file.alone() {
            let Some(at) = event.get("RECURRENCE-ID").and_then(|line| zones.when(line)) else {
                continue;
            };
            alone.push(at);
            let Some(span) = times::span(event, &zones) else {
                continue;
            };
            let id = time_id(&file.path, at);
            events.extend(self.read(event, span, id, series.clone(), Some(at)));
        }
        if let Some(whole) = file.whole() {
            match (times::Times::of(whole, &zones), times::span(whole, &zones)) {
                (Some(times), Some(span)) if series.is_some() => {
                    let lasts = times::length(span);
                    let starts = times.between(from - lasts - Duration::days(1), to);
                    let alone = times::Among::new(alone, times.zone);
                    let starts = starts.into_iter().filter(|at| !alone.has(*at));
                    events.extend(starts.filter_map(|at| {
                        let span = (at, times::after(at, lasts));
                        let id = time_id(&file.path, at);
                        self.read(whole, span, id, series.clone(), Some(at))
                    }));
                }
                (_, Some(span)) => {
                    events.extend(self.read(whole, span, file.path.clone(), None, None));
                }
                _ => {}
            }
        }
        let (from, to) = (
            from.with_timezone(&chrono::Local),
            to.with_timezone(&chrono::Local),
        );
        events.retain(|event| event.within(from, to));
        events
    }

    /// The event `id` as `file` has it. `Gone` when it does not.
    fn find(&self, file: &File, id: &str) -> Result<Event> {
        let (_, Some(at)) = place_of(id)? else {
            let whole = file
                .whole()
                .filter(|whole| !whole.is("STATUS", "CANCELLED"));
            whole.ok_or(Gone)?;
            return self
                .whole(file)
                .ok_or_else(|| anyhow!("the calendar's event was not readable"));
        };
        let from = at.moment().to_utc() - Duration::days(1);
        let to = from + Duration::days(2);
        let near = self.times(file, from, to).into_iter();
        // Moved since, it is somewhere else.
        let alone = file.alone().filter_map(|event| {
            let zones = Zones::of(&file.calendar);
            let named = zones.when(event.get("RECURRENCE-ID")?)?;
            let series = file.repeats().then(|| file.path.clone());
            let span = times::span(event, &zones)?;
            self.read(event, span, time_id(&file.path, named), series, Some(named))
        });
        let found = near.chain(alone).find(|event| event.id == id);
        found.ok_or_else(|| Gone.into())
    }
}

/// Someone an event names.
fn person(line: &Line) -> Guest {
    let value = line.value.trim();
    let mailto = value
        .get(..7)
        .filter(|start| start.eq_ignore_ascii_case("mailto:"));
    let email = match mailto {
        Some(_) => value[7..].to_string(),
        // Some servers name people their own way, with the address beside.
        None => line.param("EMAIL").unwrap_or_default(),
    };
    let one = |text: &str| short(one_line(text), MOST_IN_A_LINE);
    Guest {
        email: one(&email),
        name: one(&line.param("CN").unwrap_or_default()),
        answer: answer_of(line),
        optional: line.is("ROLE", "OPT-PARTICIPANT"),
        // What became of the server's email to them (RFC 6638, 3.2.9): 1 and 2 went well.
        unreached: line
            .param("SCHEDULE-STATUS")
            .is_some_and(|status| status.trim().starts_with(['3', '4', '5'])),
    }
}

/// A room, or a projector.
fn is_thing(line: &Line) -> bool {
    line.is("CUTYPE", "ROOM") || line.is("CUTYPE", "RESOURCE")
}

fn answer_of(line: &Line) -> Answer {
    let said = line
        .param("PARTSTAT")
        .unwrap_or_default()
        .to_ascii_uppercase();
    match said.as_str() {
        "ACCEPTED" => Answer::Yes,
        "TENTATIVE" => Answer::Maybe,
        "DECLINED" => Answer::No,
        _ => Answer::Waiting,
    }
}

impl CalDav {
    fn new(account: &Account, signed_in: Dav) -> Self {
        CalDav {
            signed_in,
            email: account.email.clone(),
            home: Mutex::new(None),
            scanned: Scanned::default(),
        }
    }

    fn account(&self) -> &str {
        &self.signed_in.account
    }

    /// Asked for once.
    fn home(&self) -> Result<Arc<Home>> {
        let mut home = self.home.lock().unwrap_or_else(|gone| gone.into_inner());
        if let Some(home) = &*home {
            return Ok(home.clone());
        }
        let page = &self.signed_in;
        let names = "<c:calendar-home-set/><c:calendar-user-address-set/>\
                     <c:schedule-outbox-URL/><c:schedule-inbox-URL/>";
        let answer = page.properties(page.home.path(), 0, names)?;
        let found = answer.first();
        let found =
            found.ok_or_else(|| anyhow!("the calendar's server does not say who signed in"))?;
        let at = found.href_in(CALDAV, "calendar-home-set");
        let at = at.and_then(|at| page.home.join(at).ok());
        let at =
            at.ok_or_else(|| anyhow!("the calendar's server does not say where calendars are"))?;
        // iCloud has them on another of its servers.
        let (host, own) = (at.host_str().unwrap_or_default(), page.home.host_str());
        if at.scheme() != "https" || !signin::is_ours(host, own.unwrap_or_default(), &self.email) {
            return Err(anyhow!("the calendar's server named another one"));
        }
        let known = found.hrefs(CALDAV, "calendar-user-address-set").iter();
        let known = known.filter_map(|address| {
            let (kind, email) = address.split_once(':')?;
            let is_email = kind.eq_ignore_ascii_case("mailto") && crate::mail::is_address(email);
            is_email.then(|| email.to_string())
        });
        let mut addresses: Vec<String> = known.collect();
        let is_named = !addresses.is_empty();
        let dav = page.at(at);
        let can = dav.ask("OPTIONS", dav.home.path(), &[], None);
        let can = can.map(|answer| answer.can).unwrap_or_default();
        let sends = is_named
            && can
                .split(',')
                .any(|one| one.trim() == "calendar-auto-schedule");
        let is_known = addresses
            .iter()
            .any(|known| same_address(known, &self.email));
        // A server that writes to people does it for the addresses it knows, and no other.
        if crate::mail::is_address(&self.email) && (is_known || !sends) {
            // The one the user signed in with goes first: it is the one they invite from.
            addresses.retain(|known| !same_address(known, &self.email));
            addresses.insert(0, self.email.clone());
        }
        let path = |name: &str| Some(dav.url(found.href_in(CALDAV, name)?)?.path().to_string());
        let now = Arc::new(Home {
            principal: page.home.path().to_string(),
            sends,
            outbox: path("schedule-outbox-URL"),
            inbox: path("schedule-inbox-URL"),
            addresses,
            dav,
        });
        *home = Some(now.clone());
        Ok(now)
    }

    fn reader<'a>(&'a self, home: &'a Home, calendar: &'a str) -> Reader<'a> {
        Reader {
            account: self.account(),
            calendar,
            addresses: &home.addresses,
        }
    }

    /// The files of `calendar` with an event between these two.
    fn files(
        &self,
        home: &Home,
        calendar: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<File>> {
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><c:calendar-query xmlns:d=\"DAV:\" \
             xmlns:c=\"{CALDAV}\"><d:prop><d:getetag/><c:calendar-data/></d:prop><c:filter>\
             <c:comp-filter name=\"VCALENDAR\"><c:comp-filter name=\"VEVENT\">\
             <c:time-range start=\"{}\" end=\"{}\"/></c:comp-filter></c:comp-filter></c:filter>\
             </c:calendar-query>",
            stamp(from),
            stamp(to)
        );
        let found = home.dav.report(calendar, &body)?;
        let (mut files, mut named) = (Vec::new(), Vec::new());
        for one in &found {
            let Some(path) = home.dav.url(&one.href).map(|url| url.path().to_string()) else {
                continue;
            };
            match one
                .text(CALDAV, "calendar-data")
                .filter(|text| !text.is_empty())
            {
                Some(text) => {
                    let etag = one.text(DAV, "getetag").map(String::from);
                    // One file that is broken does not hide the others.
                    files.extend(File::read(&path, etag, text));
                }
                None if one.text(DAV, "getetag").is_some() => named.push(path),
                None => {}
            }
        }
        // Some servers only say which they are.
        for some in named.chunks(MOST_NAMED) {
            files.extend(self.named(home, calendar, some)?);
        }
        Ok(files)
    }

    fn asked_for(&self, home: &Home, calendar: &str, paths: &[String]) -> Result<Vec<Place>> {
        let paths: String = paths
            .iter()
            .map(|path| format!("<d:href>{}</d:href>", xml(path)))
            .collect();
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><c:calendar-multiget xmlns:d=\"DAV:\" \
             xmlns:c=\"{CALDAV}\"><d:prop><d:getetag/><c:calendar-data/></d:prop>{paths}\
             </c:calendar-multiget>"
        );
        home.dav.report(calendar, &body)
    }

    fn named(&self, home: &Home, calendar: &str, paths: &[String]) -> Result<Vec<File>> {
        let found = self.asked_for(home, calendar, paths)?;
        let files = found.iter().filter_map(|one| {
            let path = home.dav.url(&one.href)?.path().to_string();
            let etag = one.text(DAV, "getetag").map(String::from);
            File::read(&path, etag, one.text(CALDAV, "calendar-data")?).ok()
        });
        Ok(files.collect())
    }

    /// The file at `path`, as it is by now. `Gone` when there is none.
    fn file(&self, home: &Home, calendar: &str, path: &str) -> Result<File> {
        let found = self.asked_for(home, calendar, &[path.to_string()])?;
        let is_it = |one: &&Place| {
            let url = home.dav.url(&one.href);
            url.is_some_and(|url| is_same_path(url.path(), path))
        };
        let mut found = found.iter().filter(is_it);
        if let (Some(one), None) = (found.next(), found.next())
            && let Some(etag) = one.text(DAV, "getetag").filter(|etag| is_version(etag))
            && let Some(text) = one.text(CALDAV, "calendar-data")
            && !text.is_empty()
        {
            return File::read(path, Some(etag.into()), text);
        }
        // Not said in full, or not clearly: the file itself says it, or that it is not there.
        let answer = home.dav.ask("GET", path, &[], None)?;
        File::read(path, answer.etag, &answer.text)
    }

    /// The file `event` is in, at `path`. `Changed` when that is another event's by now.
    fn file_of(&self, home: &Home, event: &Event, path: &str) -> Result<File> {
        let file = self.file(home, &event.calendar, path)?;
        match event.uid.is_empty() || file.uid() == event.uid {
            true => Ok(file),
            false => Err(super::Changed.into()),
        }
    }

    /// Writes `now` in place of `file`, once, and only as it was read. `is_done` says whether
    /// a change whose answer got lost was made. Returns it as the server has it then.
    fn write(
        &self,
        home: &Home,
        calendar: &str,
        file: &File,
        mut now: Component,
        is_done: impl Fn(&File) -> bool,
    ) -> Result<File> {
        let version = [("If-Match", file.version()?)];
        change::describe_zones(&mut now);
        let text = now.write();
        let put = || {
            home.dav
                .ask("PUT", &file.path, &version, Some((CALENDAR, &text)))
        };
        let written = match put() {
            Err(error) if error.is::<Unsure>() => {
                let there = self.file(home, calendar, &file.path).map_err(|_| Unsure)?;
                if is_done(&there) {
                    Ok(())
                } else if there.etag != file.etag {
                    Err(Unsure.into())
                } else {
                    // The first may still get there: refused now, it may be because of that.
                    put().map(drop).map_err(|_| Unsure.into())
                }
            }
            answer => answer.map(drop),
        };
        self.scanned.forget();
        written?;
        // As the server keeps it, which can be more than what was sent.
        Ok(self.file(home, calendar, &file.path).unwrap_or(File {
            path: file.path.clone(),
            etag: None,
            calendar: now,
        }))
    }

    /// Makes a file by a name of ours: asked for twice, it is there once.
    fn make(&self, home: &Home, calendar: &str, key: &str, mut now: Component) -> Result<File> {
        change::describe_zones(&mut now);
        let path = format!("{}/{key}.ics", calendar.trim_end_matches('/'));
        let text = now.write();
        let put = || {
            home.dav
                .ask(
                    "PUT",
                    &path,
                    &[("If-None-Match", "*")],
                    Some((CALENDAR, &text)),
                )
                .map(drop)
        };
        let made = match put() {
            Err(error) if error.is::<Unsure>() => put(),
            made => made,
        };
        self.scanned.forget();
        match made {
            // It is taken, or no answer came twice: it is there by that name if it was made.
            Err(error) if error.is::<Unsure>() || error.is::<super::Changed>() => {
                let there = self.file(home, calendar, &path).map_err(|_| Unsure)?;
                match there.uid() == key {
                    true => Ok(there),
                    false => Err(Unsure.into()),
                }
            }
            Err(error) => Err(error),
            Ok(()) => Ok(self.file(home, calendar, &path).unwrap_or(File {
                path,
                etag: None,
                calendar: now,
            })),
        }
    }

    /// Deletes `file`, of `calendar`, as it was read, or finds it gone.
    fn drop_file(&self, home: &Home, calendar: &str, file: &File) -> Result<()> {
        let version = [("If-Match", file.version()?)];
        let answer = super::twice(|| home.dav.ask("DELETE", &file.path, &version, None));
        self.scanned.forget();
        match super::deleted(answer.map(|_| serde_json::Value::Null)) {
            // What is not there is no version of it either: the first try may have deleted it.
            Err(error) if error.is::<super::Changed>() => {
                match self.file(home, calendar, &file.path) {
                    Err(gone) if gone.is::<Gone>() => Ok(()),
                    _ => Err(error),
                }
            }
            answer => answer,
        }
    }

    fn writer<'a>(&self, home: &'a Home) -> change::Writer<'a> {
        change::Writer {
            own: home.addresses.first().map(String::as_str),
            sends: home.sends,
        }
    }

    fn create_bare(&self, calendar: &str, draft: &Draft) -> Result<Event> {
        let draft = &from_its_first(draft, Service::CalDav)?;
        let home = self.home()?;
        let made = self.writer(&home).made(draft)?;
        let file = self.make(&home, calendar, &draft.key, made)?;
        let reader = self.reader(&home, calendar);
        let id = match draft.repeat {
            Some(_) => time_id(&file.path, draft.start),
            None => file.path.clone(),
        };
        // It is there: not to be told as if it was not.
        reader.find(&file, &id).map_err(|_| Unsure.into())
    }

    /// Changes one event, or one time of a series.
    fn update_one(&self, event: &Event, draft: &Draft) -> Result<Event> {
        let home = self.home()?;
        let reader = self.reader(&home, &event.calendar);
        let id = Times::This.id_of(event)?;
        let (path, at) = place_of(id)?;
        let file = self.file_of(&home, event, path)?;
        is_still_once(event, &file)?;
        let known = reader.find(&file, id)?;
        let changes = Changes::between(event, draft, &known)?;
        if changes.is_none() {
            return Ok(known);
        }
        if !known.mine && (changes.concern_guests() || changes.marked_private.is_some()) {
            return Err(NotAllowed.into());
        }
        let mut now = file.calendar.clone();
        let one = change::time_in(&mut now, at)?;
        self.writer(&home)
            .apply(one, &changes, &Zones::of(&file.calendar))?;
        let written = self.write(&home, &event.calendar, &file, now, |there| {
            let there = reader.find(there, id);
            there.is_ok_and(|there| series::has_all(event, draft, &there))
        })?;
        Ok(reader
            .find(&written, id)
            .unwrap_or_else(|_| as_written(&known, draft)))
    }

    /// Everything a change to a whole series starts from.
    fn series(&self, home: &Home, event: &Event) -> Result<Series> {
        let file = self.file_of(home, event, Times::All.id_of(event)?)?;
        let reader = self.reader(home, &event.calendar);
        let whole = reader.whole(&file).ok_or(Refused::Rule)?;
        if !whole.mine {
            return Err(NotAllowed.into());
        }
        let zones = Zones::of(&file.calendar);
        let start = file.whole().and_then(|whole| whole.get("DTSTART"));
        let zone = match whole.start.is_day() {
            true => chrono_tz::UTC,
            false => start
                .and_then(|line| zones.at(line))
                .unwrap_or_else(times::here),
        };
        Ok(Series {
            known: reader.find(&file, Times::This.id_of(event)?)?,
            alone: change::alone(&file, &zones),
            others: others(&reader, &file, &zones),
            file,
            whole,
            zones,
            zone,
        })
    }

    fn update_series(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        let home = &*self.home()?;
        let all = self.series(home, event)?;
        if Changes::between(event, draft, &all.known)?.is_none() {
            return Ok(all.known);
        }
        if !series::choices(Service::CalDav, event, Some(draft)).contains(&times) {
            return Err(NotAllowed.into());
        }
        series::same_guests(&all.known, &all.whole)?;
        let original = event.original.ok_or(Refused::Rule)?;
        let shift = series::shift(event, draft, &all.known, all.zone)?;
        // From its first time on, that is all of it.
        let is_all = times == Times::All || original == all.whole.start;
        let meant = if is_all { Times::All } else { Times::Following };
        series::agrees(series::lost(Some(&all.alone), event, draft, meant), draft)?;
        let mut wanted = series::for_whole(event, draft, &all.whole);
        if is_all {
            let mut rule = None;
            if let Some(shift) = &shift {
                // None of them stays as it is.
                all.has_no_other_guests(None)?;
                (wanted.start, wanted.end) = shift.times(all.whole.start)?;
                rule = Some(all.rule()?.moved(all.whole.start, original, shift)?);
            }
            let written = self.rewrite(home, &all, &wanted, |now| match &rule {
                Some(rule) => change::repeat_anew(now, Some(rule)),
                None => Ok(()),
            })?;
            let at = if shift.is_some() {
                draft.start
            } else {
                original
            };
            let id = time_id(&all.file.path, at);
            let there = self.reader(home, &event.calendar).find(&written, &id);
            return Ok(there.unwrap_or_else(|_| Event {
                id,
                original: Some(at),
                ..as_written(&all.known, draft)
            }));
        }
        let mut rule = all.rule()?.from(all.whole.start, original, all.zone)?;
        let old = (all.whole.start, all.whole.end);
        let times = match &shift {
            Some(shift) => {
                rule = rule.moved(original, original, shift)?;
                shift.times(original)?
            }
            None => Shift::between(old, old, all.zone)?.times(original)?,
        };
        self.split(
            home,
            &all,
            original,
            &wanted,
            times,
            Some(rule),
            shift.is_some(),
        )
    }

    /// Changes the whole of a series to `wanted`, and what `also` does to it.
    fn rewrite(
        &self,
        home: &Home,
        all: &Series,
        wanted: &Draft,
        also: impl Fn(&mut Component) -> Result<()>,
    ) -> Result<File> {
        let changes = Changes::between(&all.whole, wanted, &all.whole)?;
        let writer = self.writer(home);
        let reader = self.reader(home, &all.whole.calendar);
        let mut now = all.file.calendar.clone();
        writer.apply(change::whole_in(&mut now)?, &changes, &all.zones)?;
        also(&mut now)?;
        // What was changed in one time of it alone stays its own; the rest changes there too.
        for one in now
            .inside
            .iter_mut()
            .filter(|one| one.get("RECURRENCE-ID").is_some())
        {
            let Some(span) = times::span(one, &all.zones) else {
                continue;
            };
            let Some(was) = reader.read(one, span, String::new(), None, None) else {
                continue;
            };
            let same = change::as_whole(&changes, &was, &all.whole);
            if same.concern_guests() {
                has_no_others(&was.guests, &all.whole)?;
            }
            if !same.is_none() {
                writer.apply(one, &same, &all.zones)?;
            }
        }
        let wanted_rule = change::rules(&now);
        self.write(home, &all.whole.calendar, &all.file, now, |there| {
            let whole = reader.whole(there);
            change::rules(&there.calendar) == wanted_rule
                && whole.is_some_and(|whole| series::has_all(&all.whole, wanted, &whole))
        })
    }

    /// Ends a series before its time at `cut`, and makes what comes in its place.
    #[allow(clippy::too_many_arguments)]
    fn split(
        &self,
        home: &Home,
        all: &Series,
        cut: When,
        wanted: &Draft,
        times: (When, When),
        rule: Option<Rule>,
        asks_again: bool,
    ) -> Result<Event> {
        let was = all.rule()?;
        all.has_no_other_guests(Some(cut))?;
        // The old one could not be ended then.
        all.file.version()?;
        let wanted = &Draft {
            start: times.0,
            end: times.1,
            ..wanted.clone()
        };
        let key = Draft::new_key();
        let mut new = all.file.calendar.clone();
        new.inside
            .retain(|inside| inside.get("RECURRENCE-ID").is_none());
        let whole = change::whole_in(&mut new)?;
        // Files kept by the server are that event's alone.
        if whole
            .all("ATTACH")
            .any(|file| file.param("MANAGED-ID").is_some())
        {
            return Err(Refused::Extras.into());
        }
        let changes = Changes {
            times: Some(times),
            ..Changes::between(&all.whole, wanted, &all.whole)?
        };
        self.writer(home).apply(whole, &changes, &all.zones)?;
        change::name_anew(whole, &key, asks_again);
        change::repeat_anew(&mut new, rule.as_ref())?;
        let calendar = &all.whole.calendar;
        // Nothing is taken from the old one until the new one is seen there, all of it.
        let made = self.make(home, calendar, &key, new.clone());
        let made = made.and_then(|made| match made.etag.is_some() && made.has_all_of(&new) {
            true => Ok(made),
            false => Err(Unsure.into()),
        });
        let file = series::split(
            made,
            !wanted.guests.is_empty() || !all.whole.guests.is_empty(),
            || self.end(home, all, &was, cut).map(drop),
            |made| self.drop_file(home, calendar, made),
        )?;
        let id = match rule {
            Some(_) => time_id(&file.path, times.0),
            None => file.path.clone(),
        };
        let there = self.reader(home, calendar).find(&file, &id);
        Ok(there.unwrap_or_else(|_| Event {
            series: rule.is_some().then(|| file.path.clone()),
            original: rule.is_some().then_some(times.0),
            uid: key,
            id,
            ..as_written(&all.known, wanted)
        }))
    }

    /// Ends a series before its time at `cut`.
    fn end(&self, home: &Home, all: &Series, was: &Rule, cut: When) -> Result<()> {
        if was.is_over_before(cut) {
            return Ok(());
        }
        let ended = was.ended_before(cut);
        let mut now = all.file.calendar.clone();
        now.inside.retain(|inside| {
            let at = inside
                .get("RECURRENCE-ID")
                .and_then(|line| all.zones.when(line));
            at.is_none_or(|at| at.moment() < cut.moment())
        });
        let whole = change::whole_in(&mut now)?;
        whole.set(Line::new("RRULE", ended.to_string()));
        change::touch(whole, true);
        let wanted = change::rules(&now);
        self.write(home, &all.whole.calendar, &all.file, now, |there| {
            change::rules(&there.calendar) == wanted
        })
        .map(drop)
    }

    fn repeats_of(&self, all: &File, whole: &Event) -> Repeats {
        let Some(event) = all.whole().filter(|_| all.repeats()) else {
            return Repeats::Once;
        };
        let zones = Zones::of(&all.calendar);
        let read = || {
            let start = event.get("DTSTART")?;
            let zone = match whole.start.is_day() {
                true => chrono_tz::UTC,
                false => zones.at(start).unwrap_or_else(times::here),
            };
            anew::read_rule(&change::only_rule(event).ok()?, whole.start, zone)
        };
        let written = change::rules(&all.calendar).join("\n");
        Repeats::Series(anew::Series::new(
            read(),
            whole.start,
            written,
            Service::CalDav,
        ))
    }

    /// Changes how `event` repeats, with all else that `draft` changes.
    fn update_repeat(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        if event.series.is_none() {
            return self.repeat_from_now(event, draft);
        }
        if !series::choices(Service::CalDav, event, Some(draft)).contains(&times) {
            return Err(NotAllowed.into());
        }
        let home = &*self.home()?;
        let all = self.series(home, event)?;
        series::same_guests(&all.known, &all.whole)?;
        let plan = anew::plan(
            (event, draft, times),
            (&all.known, &all.whole),
            &self.repeats_of(&all.file, &all.whole),
            all.zone,
            Service::CalDav,
        )?;
        if plan.anew == Anew::Done {
            return Ok(all.known);
        }
        let is_all = event.original == Some(all.whole.start);
        let meant = if is_all { Times::All } else { times };
        series::agrees(series::lost(Some(&all.alone), event, draft, meant), draft)?;
        let mut wanted = series::for_whole(event, draft, &all.whole);
        let rule_of =
            |repeat: &super::Repeat| Rule::parse(&repeat.rule(plan.times.0, Service::CalDav));
        match &plan.anew {
            Anew::Done => Ok(all.known),
            Anew::EndsBefore(cut) => {
                all.has_no_other_guests(Some(*cut))?;
                self.end(home, &all, &all.rule()?, *cut)?;
                Ok(all.known)
            }
            Anew::Whole(repeat) => {
                // More dates or a second rule are more than is said.
                all.rule()?;
                all.has_no_other_guests(None)?;
                (wanted.start, wanted.end) = plan.times;
                let rule = repeat.as_ref().map(rule_of).transpose()?;
                let written = self.rewrite(home, &all, &wanted, |now| {
                    change::repeat_anew(now, rule.as_ref())
                })?;
                let path = &all.file.path;
                let (id, shown) = match (&rule, is_all) {
                    (None, _) => (path.clone(), plan.times),
                    (Some(_), true) => (time_id(path, plan.times.0), plan.times),
                    (Some(_), false) => (time_id(path, draft.start), (draft.start, draft.end)),
                };
                let there = self.reader(home, &event.calendar).find(&written, &id);
                Ok(there.unwrap_or_else(|_| Event {
                    id,
                    start: shown.0,
                    end: shown.1,
                    original: rule.is_some().then_some(shown.0),
                    series: rule.is_some().then(|| path.clone()),
                    ..as_written(&all.known, draft)
                }))
            }
            Anew::New(repeat) => {
                let cut = event.original.ok_or(Refused::Rule)?;
                let rule = repeat.as_ref().map(rule_of).transpose()?;
                let asks_again = plan.is_moved || rule.is_some();
                self.split(home, &all, cut, &wanted, plan.times, rule, asks_again)
            }
        }
    }

    /// An event that is there once repeats from now on: the same one, for its guests too.
    fn repeat_from_now(&self, event: &Event, draft: &Draft) -> Result<Event> {
        let draft = &from_its_first(draft, Service::CalDav)?;
        let repeat = draft.repeat.as_ref().ok_or(NotAllowed)?;
        let rule = Rule::parse(&repeat.rule(draft.start, Service::CalDav))?;
        let home = &*self.home()?;
        let reader = self.reader(home, &event.calendar);
        let path = Times::This.id_of(event)?;
        // One time of a series that is not there whole has nothing to repeat.
        if place_of(path)?.1.is_some() {
            return Err(NotAllowed.into());
        }
        let file = self.file_of(home, event, path)?;
        let known = reader.find(&file, path)?;
        let is_done = |there: &File| {
            let only = there
                .whole()
                .and_then(|whole| change::only_rule(whole).ok());
            only.is_some_and(|now| now.is_like(&rule))
                && reader
                    .whole(there)
                    .is_some_and(|now| series::has_all(event, draft, &now))
        };
        let mut written = file.clone();
        if !is_done(&file) {
            if file.repeats() || draft.was != Some(Repeats::Once) {
                return Err(super::Changed.into());
            }
            if !known.mine {
                return Err(NotAllowed.into());
            }
            knows_who_hears(event, &draft.guests, &known.guests)?;
            let changes = Changes::between(event, draft, &known)?;
            let mut now = file.calendar.clone();
            let whole = change::whole_in(&mut now)?;
            self.writer(home)
                .apply(whole, &changes, &Zones::of(&file.calendar))?;
            // Its days are chosen here: it stays at its hour here all year.
            change::put_here(whole, draft.start, draft.end);
            whole.set(Line::new("RRULE", rule.to_string()));
            if changes.is_none() || !changes.concern_guests() {
                change::touch(whole, true);
            }
            written = self.write(home, &event.calendar, &file, now, is_done)?;
        }
        let id = time_id(path, draft.start);
        Ok(reader.find(&written, &id).unwrap_or_else(|_| Event {
            id,
            series: Some(path.to_string()),
            original: Some(draft.start),
            ..as_written(&known, draft)
        }))
    }
}

/// A series, one time of it, and what was changed in it alone.
struct Series {
    file: File,
    whole: Event,
    /// The time the user changes, as it is by now.
    known: Event,
    alone: Vec<When>,
    /// The guests of each time changed alone.
    others: Vec<(When, Vec<Guest>)>,
    zones: Zones,
    zone: chrono_tz::Tz,
}

impl Series {
    fn rule(&self) -> Result<Rule> {
        change::only_rule(self.file.whole().ok_or(Refused::Rule)?)
    }

    /// `Refused` when a time changed alone, from `cut` on, has someone the series does not:
    /// they would hear of a change to all of it, and the user did not see them there.
    fn has_no_other_guests(&self, cut: Option<When>) -> Result<()> {
        let is_meant = |at: &When| cut.is_none_or(|cut| at.moment() >= cut.moment());
        let mut others = self.others.iter().filter(|(at, _)| is_meant(at));
        others.try_for_each(|(_, guests)| has_no_others(guests, &self.whole))
    }
}

/// The guests of each time of `file` that was changed alone.
fn others(reader: &Reader, file: &File, zones: &Zones) -> Vec<(When, Vec<Guest>)> {
    let of = |event: &Component| {
        let at = zones.when(event.get("RECURRENCE-ID")?)?;
        let span = times::span(event, zones).unwrap_or((at, at));
        let event = reader.read(event, span, String::new(), None, Some(at))?;
        Some((at, event.guests))
    };
    file.alone().filter_map(of).collect()
}

fn has_no_others(guests: &[Guest], whole: &Event) -> Result<()> {
    let is_known = |guest: &Guest| {
        let mut known = whole.guests.iter().chain(&whole.organizer);
        known.any(|known| same_address(&known.email, &guest.email))
    };
    match guests.iter().all(is_known) {
        true => Ok(()),
        false => Err(Refused::Guests.into()),
    }
}

/// `Changed` when `event`, seen as one that is there once, repeats since: what is done to it
/// would be done to times the user never saw.
fn is_still_once(event: &Event, file: &File) -> Result<()> {
    match event.series.is_none() && file.repeats() {
        true => Err(super::Changed.into()),
        false => Ok(()),
    }
}

/// `known` as `draft` has it.
fn as_written(known: &Event, draft: &Draft) -> Event {
    Event {
        title: draft.title.clone(),
        start: draft.start,
        end: draft.end,
        place: draft.place.clone(),
        notes: draft.notes.clone(),
        guests: draft.guests.clone(),
        reminder: draft.reminder,
        free: draft.free,
        marked_private: draft.marked_private,
        ..known.clone()
    }
}

impl Provider for CalDav {
    fn calendars(&self) -> Result<Vec<Calendar>> {
        let home = self.home()?;
        let names = "<d:resourcetype/><d:displayname/><d:owner/><d:current-user-privilege-set/>\
                     <c:supported-calendar-component-set/><a:calendar-color/>";
        let found = home.dav.properties(home.dav.home.path(), 1, names)?;
        let usual = home.inbox.as_deref().and_then(|inbox| {
            let names = "<c:schedule-default-calendar-URL/>";
            let answer = home.dav.properties(inbox, 0, names).ok()?;
            let usual = answer
                .first()?
                .href_in(CALDAV, "schedule-default-calendar-URL")?;
            Some(home.dav.url(usual)?.path().to_string())
        });
        let mut calendars = Vec::new();
        for one in &found {
            let is_calendar = one.has("resourcetype", (CALDAV, "calendar")) == Some(true);
            let has_events = one
                .kinds()
                .is_none_or(|kinds| kinds.iter().any(|kind| kind == "VEVENT"));
            let Some(url) = home
                .dav
                .url(&one.href)
                .filter(|_| is_calendar && has_events)
            else {
                continue;
            };
            let may = |names: &[&str]| {
                let mut names = names.iter();
                names.any(|name| one.has("current-user-privilege-set", (DAV, name)) == Some(true))
            };
            let is_said = one
                .has("current-user-privilege-set", (DAV, "privilege"))
                .is_some();
            let writable = !is_said || may(&["all", "write", "write-content", "bind"]);
            let owner = one
                .href_in(DAV, "owner")
                .and_then(|owner| home.dav.home.join(owner).ok());
            let same = |a: &str, b: &str| a.trim_end_matches('/') == b.trim_end_matches('/');
            let own = owner.is_none_or(|owner| same(owner.path(), &home.principal)) && writable;
            let id = url.path().to_string();
            let name = short(
                one_line(one.text(DAV, "displayname").unwrap_or("")),
                MOST_IN_A_LINE,
            );
            let color = one.text(APPLE, "calendar-color");
            calendars.push(Calendar {
                name: match name.is_empty() {
                    true => last_part(&id),
                    false => name,
                },
                // Apple's have how solid it is after it.
                color: color.and_then(|color| super::color(color.get(..7)?)),
                account: self.account().into(),
                primary: usual.as_deref().is_some_and(|usual| same(usual, &id)),
                writable,
                shown: true,
                video: false,
                own,
                answers: own && home.sends,
                invites: home.sends,
                reminds: Reminds::Unsaid,
                own_reminders: own,
                deletable: own && (!is_said || may(&["all", "write", "unbind"])),
                keeps_private: own,
                keeps_free: true,
                id,
            });
        }
        for calendar in &mut calendars {
            calendar.deletable &= !calendar.primary;
        }
        // Where the server names none, new events go to the one that servers and apps make
        // first, else to the first of the user's own.
        if !calendars.iter().any(|calendar| calendar.primary) {
            let is_usual = |calendar: &Calendar| {
                USUAL.contains(&last_part(&calendar.id).to_ascii_lowercase().as_str())
            };
            let own = || (0..calendars.len()).filter(|at| calendars[*at].own);
            let first = own().find(|at| is_usual(&calendars[*at])).or(own().next());
            if let Some(first) = first {
                calendars[first].primary = true;
            }
        }
        Ok(calendars)
    }

    fn events(&self, calendar: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Event>> {
        let home = self.home()?;
        let files = self.files(&home, calendar, from, to)?;
        let reader = self.reader(&home, calendar);
        let events = files.iter().flat_map(|file| reader.times(file, from, to));
        Ok(events.collect())
    }

    /// Few servers search, and none the same way: what is around now is read, and searched
    /// here.
    fn search(&self, calendar: &str, asked: &Asked) -> Result<Found> {
        let (from, to) = (asked.now - SEARCHED, asked.now + SEARCHED);
        let read = || {
            let home = self.home()?;
            let files = self.files(&home, calendar, from, to)?;
            let reader = self.reader(&home, calendar);
            let mut events = Vec::new();
            for file in &files {
                let mut all = reader.times(file, from, to);
                if file.repeats() {
                    // Its next time, else its last.
                    all.sort_by_key(|event| event.start.moment());
                    let next = all.iter().position(|event| event.end.moment() > asked.now);
                    let at = next.unwrap_or(all.len().saturating_sub(1));
                    all = all.into_iter().skip(at).take(1).collect();
                }
                events.extend(all);
            }
            Ok(events)
        };
        let mut found = Found {
            events: self.scanned.read(calendar, 0, read, asked.words)?,
            ..Found::default()
        };
        found.limits.between = Some((from, to));
        Ok(found)
    }

    fn create(&self, calendar: &str, draft: &Draft) -> Result<Event> {
        colors::made(draft, |draft| self.create_bare(calendar, draft))
    }

    fn update(&self, event: &Event, draft: &Draft, times: Times) -> Result<Event> {
        colors::updated(event, draft, |event, draft| match () {
            _ if draft.was.is_some() => self.update_repeat(event, draft, times),
            _ if times != Times::This && event.series.is_some() => {
                self.update_series(event, draft, times)
            }
            _ => self.update_one(event, draft),
        })
    }

    fn repeats(&self, event: &Event) -> Result<Repeats> {
        let home = self.home()?;
        let (path, at) = place_of(Times::All.id_of(event)?)?;
        let file = self.file_of(&home, event, path)?;
        match self.reader(&home, &event.calendar).whole(&file) {
            Some(whole) if at.is_none() => Ok(self.repeats_of(&file, &whole)),
            _ => Ok(Repeats::Once),
        }
    }

    fn changed_alone(&self, event: &Event) -> Result<Option<Vec<When>>> {
        let home = self.home()?;
        let file = self.file_of(&home, event, Times::All.id_of(event)?)?;
        Ok(Some(change::alone(&file, &Zones::of(&file.calendar))))
    }

    fn delete(&self, event: &Event, times: Times) -> Result<()> {
        let home = &*self.home()?;
        let id = times.id_of(event)?;
        let (path, at) = place_of(id)?;
        let deleted = || -> Result<()> {
            if times == Times::Following && event.series.is_some() {
                let all = self.series(home, event)?;
                let cut = event.original.ok_or(Refused::Rule)?;
                if cut != all.whole.start {
                    knows_who_loses(event, &all.whole.guests, times)?;
                    if event.guests.is_empty() {
                        all.has_no_other_guests(Some(cut))?;
                    }
                    return self.end(home, &all, &all.rule()?, cut);
                }
            }
            let file = self.file_of(home, event, path)?;
            is_still_once(event, &file)?;
            let reader = self.reader(home, &event.calendar);
            let known = reader.find(&file, id)?;
            // Deleted by its organizer it is cancelled, by a guest it is declined.
            let is_same = |(one, other): (&Guest, &Guest)| same_address(&one.email, &other.email);
            let organizers = event.organizer.as_ref().zip(known.organizer.as_ref());
            if event.mine != known.mine || !organizers.is_none_or(is_same) {
                return Err(super::Changed.into());
            }
            if event.mine {
                knows_who_loses(event, &known.guests, times)?;
                if at.is_none() && event.guests.is_empty() {
                    let others = others(&reader, &file, &Zones::of(&file.calendar));
                    let mut others = others.iter();
                    others.try_for_each(|(_, guests)| has_no_others(guests, &known))?;
                }
            }
            let Some(at) = at else {
                return self.drop_file(home, &event.calendar, &file);
            };
            let mut now = file.calendar.clone();
            change::leave_out(&mut now, at, known.mine)?;
            let left = File {
                calendar: now.clone(),
                ..file.clone()
            };
            // The last one there was takes the file with it.
            if !change::has_any(&left) {
                return self.drop_file(home, &event.calendar, &file);
            }
            self.write(home, &event.calendar, &file, now, |there| {
                reader
                    .find(there, id)
                    .is_err_and(|error| error.is::<Gone>())
            })
            .map(drop)
        };
        match deleted() {
            Err(error) if error.is::<Gone>() => Ok(()),
            deleted => deleted,
        }
    }

    fn answer(&self, event: &Event, answer: Answer, times: Times) -> Result<()> {
        let home = &*self.home()?;
        if !home.sends {
            return Err(NotAllowed.into());
        }
        let id = times.id_of(event)?;
        let (path, at) = place_of(id)?;
        let file = self.file_of(home, event, path)?;
        is_still_once(event, &file)?;
        let reader = self.reader(home, &event.calendar);
        reader.find(&file, id)?;
        let mut now = file.calendar.clone();
        let one = change::time_in(&mut now, at)?;
        // Invited by two of their addresses, whose answer it would be is not known.
        let all = one.all("ATTENDEE").map(|line| person(line).email);
        let own: Vec<String> = all.filter(|email| reader.is_own(email)).collect();
        let who = own.first().ok_or(NotAllowed)?;
        if own.iter().any(|other| !same_address(other, who)) {
            return Err(NotAllowed.into());
        }
        let is_own = |line: &Line| same_address(&person(line).email, who);
        change::answer(one, answer, is_own)?;
        if at.is_none() {
            // Asked of one time of it alone, it is answered with the rest.
            for one in now
                .inside
                .iter_mut()
                .filter(|one| one.get("RECURRENCE-ID").is_some())
            {
                change::answer(one, answer, is_own).ok();
            }
        }
        self.write(home, &event.calendar, &file, now, |there| {
            reader
                .find(there, id)
                .is_ok_and(|there| there.answer == Some(answer))
        })
        .map(drop)
    }

    fn ways(&self, event: &Event) -> Result<ways::Ways> {
        self.ways_of(event)
    }

    fn notes_are_text(&self, event: &Event) -> Result<bool> {
        let home = self.home()?;
        let id = Times::This.id_of(event)?;
        let (path, at) = place_of(id)?;
        let file = self.file_of(&home, event, path)?;
        let known = self.reader(&home, &event.calendar).find(&file, id)?;
        let mut calendar = file.calendar.clone();
        let is_text = change::notes_are_text(change::time_in(&mut calendar, at)?);
        Ok(is_text && known.notes.trim() == event.notes.trim())
    }

    fn move_to(&self, event: &Event, calendar: &str) -> Result<Event> {
        self.moved(event, calendar)
    }

    fn copy(&self, _: &Event, calendar: &str, draft: &Draft) -> Result<Event> {
        self.create_bare(calendar, draft)
    }

    fn busy(&self, people: &[String], from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Seen>> {
        let home = self.home()?;
        let (Some(outbox), Some(own)) = (home.outbox.as_deref(), home.addresses.first()) else {
            return Ok(vec![Seen::Hidden; people.len()]);
        };
        let body = change::asks_busy(own, people, from, to);
        let answer = home.dav.ask("POST", outbox, &[], Some((CALENDAR, &body)));
        let answer = match answer {
            Err(error) if error.is::<NotAllowed>() || error.is::<Gone>() => {
                return Ok(vec![Seen::Hidden; people.len()]);
            }
            Err(error) if error.is::<Unsure>() => return Err(crate::mail::Offline.into()),
            answer => answer?,
        };
        let said = dav::schedules(&answer.text)?;
        Ok(people
            .iter()
            .map(|email| {
                let mut said = said.iter();
                let one = said.find(|(who, _, _)| {
                    let who = who
                        .rsplit_once(':')
                        .map_or(who.as_str(), |(_, email)| email);
                    same_address(who, email)
                });
                match one {
                    None => Seen::Unread,
                    Some((_, false, _)) => Seen::Hidden,
                    Some((_, true, data)) => change::busy_in(data, (from, to)),
                }
            })
            .collect())
    }

    fn create_calendar(&self, name: &str) -> Result<Calendar> {
        let home = self.home()?;
        let path = format!(
            "{}/{}/",
            home.dav.home.path().trim_end_matches('/'),
            Draft::new_key()
        );
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><c:mkcalendar xmlns:d=\"DAV:\" \
             xmlns:c=\"{CALDAV}\"><d:set><d:prop><d:displayname>{}</d:displayname>\
             <c:supported-calendar-component-set><c:comp name=\"VEVENT\"/>\
             </c:supported-calendar-component-set></d:prop></d:set></c:mkcalendar>",
            xml(&one_line(name))
        );
        let ask = || {
            let kind = "application/xml; charset=utf-8";
            home.dav
                .ask("MKCALENDAR", &path, &[], Some((kind, &body)))?;
            Ok(serde_json::json!(path))
        };
        manage::make(self, name, ask, |made| made.as_str().map(String::from))
    }

    fn delete_calendar(&self, calendar: &str) -> Result<()> {
        let home = self.home()?;
        manage::delete(self, calendar, || {
            home.dav.ask("DELETE", calendar, &[], None)?;
            Ok(serde_json::Value::Null)
        })
    }
}

/// The name of a calendar without any: the last part of its path.
fn last_part(path: &str) -> String {
    let last = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path);
    let said = url::form_urlencoded::parse(last.replace('+', "%2B").as_bytes())
        .next()
        .map(|(name, _)| name.into_owned());
    short(one_line(&said.unwrap_or_default()), MOST_IN_A_LINE)
}

#[cfg(test)]
#[path = "caldav/tests.rs"]
mod tests;
