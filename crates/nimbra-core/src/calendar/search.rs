//! Finding an event by its words. What is kept answers first, wherever it is searched
//! (`Words`); each provider then says what it has beyond that (`Provider::search`), and how
//! much of it was looked in (`Limits`): none of them can search everything.
//!
//! What is typed goes to the providers the user connected, in the request alone: it is in no
//! error and no log.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Utc};

use super::api::LATELY;
use super::{Event, Guest, Provider, Service};
use crate::contacts::fold;

/// How many repeating events of a calendar are asked for their next time.
pub(super) const MOST_SERIES: usize = 20;

/// The words an event is looked for by: it has each of them somewhere, whatever their case
/// and accents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Words {
    typed: String,
    folded: Vec<String>,
}

impl Words {
    /// `None` when nothing is typed.
    pub fn new(typed: &str) -> Option<Self> {
        let folded: Vec<String> = typed.split_whitespace().map(fold).collect();
        let folded: Vec<String> = folded.into_iter().filter(|word| !word.is_empty()).collect();
        (!folded.is_empty()).then(|| Words {
            typed: typed.trim().to_string(),
            folded,
        })
    }

    pub(super) fn typed(&self) -> &str {
        &self.typed
    }

    pub fn find(&self, event: &Event) -> bool {
        self.are_in(&text_of(event))
    }

    /// Whether they are all in `text`, an event's `text_of`.
    pub fn are_in(&self, text: &str) -> bool {
        self.folded.iter().all(|word| text.contains(word.as_str()))
    }
}

/// What an event is found by: its title, place, notes, organizer and guests. Nothing of one
/// whose title is hidden from the user.
pub fn text_of(event: &Event) -> String {
    if event.private {
        return String::new();
    }
    let mut text = [&event.title, &event.place, &event.notes]
        .map(|part| fold(part))
        .join("\n");
    let mut name = |who: &Guest| {
        for part in [&who.name, &who.email] {
            text.push('\n');
            text.push_str(&fold(part));
        }
    };
    event.organizer.iter().for_each(&mut name);
    event.guests.iter().for_each(&mut name);
    text
}

/// One search, as a provider is asked for it.
pub struct Asked<'a> {
    pub words: &'a Words,
    /// Of a repeating event, its first time after this is wanted, else its last.
    pub now: DateTime<Utc>,
    /// Whether the answer is still waited for: nothing more is asked once it is not.
    pub wanted: &'a (dyn Fn() -> bool + Sync),
}

/// What of a calendar a search did not look in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    /// Only the titles were searched.
    pub titles_only: bool,
    /// Only what is between these two was searched, in every calendar.
    pub between: Option<(DateTime<Utc>, DateTime<Utc>)>,
    /// A calendar was not searched at all: its provider had been asked for enough. It can be
    /// in a few minutes.
    pub unread: bool,
    /// More was found than was read.
    pub more: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// Of a repeating event, one time at least; there can be more.
    pub events: Vec<Event>,
    pub limits: Limits,
}

/// Searches `calendars` of one account, by their ids. What was found is returned with the
/// first error of those that could not be searched. Blocking (network).
pub fn search(
    service: Service,
    provider: &dyn Provider,
    calendars: &[String],
    asked: &Asked,
) -> (Found, Option<anyhow::Error>) {
    if let Some(answer) = provider.search_together(calendars, asked) {
        return answer;
    }
    // Outlook takes four requests at once for a mailbox, and the calendar is read and
    // changed meanwhile.
    let at_once = match service {
        Service::Google | Service::CalDav => 4,
        Service::Microsoft | Service::Zoho => 1,
    };
    let next = AtomicUsize::new(0);
    let answers = Mutex::new((Found::default(), None));
    #[cfg(test)]
    let routes = crate::fetching::routes();
    std::thread::scope(|scope| {
        for _ in 0..at_once.min(calendars.len()) {
            scope.spawn(|| {
                #[cfg(test)]
                crate::fetching::set_routes(routes.clone());
                while let Some(calendar) = calendars.get(next.fetch_add(1, Ordering::Relaxed))
                    && (asked.wanted)()
                {
                    let answer = provider.search(calendar, asked);
                    let (all, failed) = &mut *answers.lock().unwrap();
                    match answer {
                        Ok(found) => {
                            all.events.extend(found.events);
                            all.limits.titles_only |= found.limits.titles_only;
                            all.limits.between = match (all.limits.between, found.limits.between) {
                                // Where all of them were searched.
                                (Some(one), Some(other)) => {
                                    Some((one.0.max(other.0), one.1.min(other.1)))
                                }
                                (one, other) => one.or(other),
                            };
                            all.limits.unread |= found.limits.unread;
                            all.limits.more |= found.limits.more;
                        }
                        // Gone since the list was read, or refused for good.
                        Err(error)
                            if error.is::<super::Gone>() || error.is::<super::NotAllowed>() => {}
                        Err(error) => {
                            failed.get_or_insert(error);
                        }
                    }
                }
            });
        }
    });
    answers.into_inner().unwrap()
}

/// How long a stretch that was read to be searched is not read again: for longer than its
/// reads are counted (`LATELY`), or the next search would have to read it all again, and never
/// go further.
pub(super) const FRESH: Duration = Duration::from_secs(4 * LATELY.as_secs());

type Stretches = HashMap<(String, i64), (Instant, Vec<Event>)>;

/// What was read of a provider that cannot search, by calendar and stretch, so that the next
/// letter typed does not read it all again.
#[derive(Default)]
pub(super) struct Scanned(Mutex<Stretches>);

impl Scanned {
    pub fn read(
        &self,
        calendar: &str,
        stretch: i64,
        read: impl FnOnce() -> Result<Vec<Event>>,
        words: &Words,
    ) -> Result<Vec<Event>> {
        let key = (calendar.to_string(), stretch);
        let found = |events: &[Event]| {
            let found = events.iter().filter(|event| words.find(event));
            found.cloned().collect()
        };
        {
            let mut known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            known.retain(|_, (at, _)| at.elapsed() < FRESH);
            if let Some((_, events)) = known.get(&key) {
                return Ok(found(events));
            }
        }
        let events = read()?;
        let answer = found(&events);
        let mut known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        known.insert(key, (Instant::now(), events));
        Ok(answer)
    }

    /// Whether `read` would ask for nothing.
    pub fn knows(&self, calendar: &str, stretch: i64) -> bool {
        let known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let known = known.get(&(calendar.to_string(), stretch));
        known.is_some_and(|(at, _)| at.elapsed() < FRESH)
    }

    /// Something was changed: what was read may not be so anymore.
    pub fn forget(&self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::When;

    fn event() -> Event {
        let at = |text: &str| When::At(text.parse().unwrap());
        Event {
            id: "e".into(),
            account: "abc123".into(),
            calendar: "c".into(),
            uid: "e".into(),
            series: None,
            original: None,
            changed_alone: false,
            title: "Réunion d'équipe".into(),
            start: at("2026-12-22T10:00:00Z"),
            end: at("2026-12-22T11:00:00Z"),
            place: "Café Zoé".into(),
            notes: "Bring the BUDGET".into(),
            join: None,
            page: None,
            made_by: None,
            organizer: Some(Guest {
                email: "ana@example.com".into(),
                name: "Ana Petrović".into(),
                ..Guest::default()
            }),
            guests: vec![Guest {
                email: "leo@example.org".into(),
                ..Guest::default()
            }],
            mine: true,
            can_change: true,
            answer: None,
            free: false,
            private: false,
            marked_private: false,
            can_set_free: true,
            can_set_private: true,
            reminder: None,
            color: None,
        }
    }

    #[test]
    fn an_event_is_found_by_every_word_whatever_its_case_and_accents() {
        let finds = |typed: &str| Words::new(typed).unwrap().find(&event());
        for typed in [
            "reunion",
            "ÉQUIPE",
            "cafe zoe",
            "budget",
            "petrovic",
            "leo@example",
            "budget ana réun",
        ] {
            assert!(finds(typed), "{typed}");
        }
        for typed in ["dentist", "reunion dentist"] {
            assert!(!finds(typed), "{typed}");
        }
        assert_eq!(Words::new("  \n"), None);
        // A lone accent is no word that everything has.
        assert_eq!(Words::new("\u{301}"), None);
    }

    #[test]
    fn nothing_of_a_private_event_is_searched() {
        let mut event = event();
        event.private = true;
        assert!(!Words::new("reunion").unwrap().find(&event));
        assert!(!Words::new("ana").unwrap().find(&event));
    }
}
