//! The copy of the calendars in the encrypted store: it opens at once, and offline. Events are
//! kept by month, as months go here, which is how they are asked for.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use chrono::{DateTime, Datelike as _, Months, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use super::{Account, Calendar, Event, Provider, Service};
use crate::store::Store;

/// The store's name (`Store::open_shared`).
pub const STORE: &str = "calendar";
/// How long what was handed over to be written is waited for before it is deleted.
const WRITING: Duration = Duration::from_secs(10);

/// Calendars asked for side by side. Outlook takes four requests at once for a mailbox, the
/// changes made meanwhile among them.
fn at_once(service: Service) -> usize {
    match service {
        Service::Google => 6,
        Service::Microsoft => 3,
        // Often a small computer at home.
        Service::CalDav => 4,
        Service::Zoho => 2,
    }
}

/// A month, by its first day.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Month(NaiveDate);

impl Month {
    pub fn of(day: NaiveDate) -> Self {
        Month(day.with_day(1).unwrap_or(day))
    }

    pub fn first_day(self) -> NaiveDate {
        self.0
    }

    pub fn next(self) -> Self {
        Month(self.0.checked_add_months(Months::new(1)).unwrap_or(self.0))
    }

    /// Every month from the one of `from` to the one of `to`.
    pub fn between(from: NaiveDate, to: NaiveDate) -> Vec<Month> {
        let last = Month::of(to);
        let mut months = vec![Month::of(from)];
        while let Some(month) = months.last().copied()
            && month < last
            && month.next() > month
        {
            months.push(month.next());
        }
        months
    }

    /// From its first moment here to the next month's: one that starts late on its last day is
    /// in it, wherever the user is.
    fn bounds(self) -> (DateTime<Utc>, DateTime<Utc>) {
        let start = |month: Month| super::midnight(month.0).to_utc();
        (start(self), start(self.next()))
    }

    fn record(self, account: &str) -> String {
        format!("events-{account}-{}", self.0.format("%Y-%m"))
    }
}

fn calendars_record(account: &str) -> String {
    format!("calendars-{account}")
}

/// One account's calendars and their events by month.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Agenda {
    pub calendars: Vec<Calendar>,
    pub months: BTreeMap<Month, Vec<Event>>,
    /// The calendars, by id, that were read for a month, now or before.
    pub read: BTreeSet<(Month, String)>,
}

/// A month as it is kept, with the calendars it was read of.
#[derive(Serialize, Deserialize)]
struct KeptMonth {
    read: Vec<String>,
    events: Vec<Event>,
}

impl Agenda {
    /// Whether all that takes the user's time that month is here: each of their own calendars
    /// was read for it.
    pub fn knows(&self, month: Month) -> bool {
        let mut own = self.calendars.iter().filter(|calendar| calendar.own);
        self.months.contains_key(&month) && own.all(|own| self.has_read(month, &own.id))
    }

    fn has_read(&self, month: Month, calendar: &str) -> bool {
        self.read.contains(&(month, calendar.to_string()))
    }

    /// Every event once: one that goes from a month into the next is in both.
    pub fn events(&self) -> Vec<Event> {
        let mut seen = HashSet::new();
        self.months
            .values()
            .flatten()
            .filter(|event| seen.insert((&event.calendar, &event.id)))
            .cloned()
            .collect()
    }
}

/// What was kept of `account` the last time, for `months`. Blocking (disk).
pub fn load(store: &Store, account: &Account, months: &[Month]) -> Agenda {
    let mut agenda = Agenda {
        calendars: store
            .load(&calendars_record(&account.id))
            .unwrap_or_default(),
        ..Agenda::default()
    };
    for month in months {
        if let Some(kept) = store.load::<KeptMonth>(&month.record(&account.id)) {
            let read = kept.read.into_iter();
            agenda.read.extend(read.map(|calendar| (*month, calendar)));
            agenda.months.insert(*month, kept.events);
        }
    }
    agenda
}

/// All that was kept of `account`, whichever months it is of, to search in. Blocking (disk).
pub fn load_all(store: &Store, account: &Account) -> Agenda {
    let prefix = format!("events-{}-", account.id);
    let names = store.names(&prefix);
    let months: Vec<Month> = names
        .iter()
        .filter_map(|name| format!("{}-01", name.strip_prefix(&prefix)?).parse().ok())
        .map(Month::of)
        .collect();
    load(store, account, &months)
}

/// Reads `account` at its provider for `months`. A calendar that could not be read has what
/// was kept of it before; the first error is returned beside. Nothing is saved: the caller
/// does (`keep`), once it knows that the account is still there. Blocking (network).
pub fn refresh(
    store: &Store,
    account: &Account,
    provider: &dyn Provider,
    months: &[Month],
) -> Result<(Agenda, Option<anyhow::Error>)> {
    let calendars = provider.calendars()?;
    let before = load(store, account, months);
    let work: Vec<(Month, &Calendar)> = months
        .iter()
        .flat_map(|month| calendars.iter().map(move |calendar| (*month, calendar)))
        .collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let read = std::sync::Mutex::new(Vec::with_capacity(work.len()));
    #[cfg(test)]
    let routes = crate::fetching::routes();
    std::thread::scope(|scope| {
        for _ in 0..at_once(account.service).min(work.len()) {
            scope.spawn(|| {
                #[cfg(test)]
                crate::fetching::set_routes(routes.clone());
                while let Some((month, calendar)) =
                    work.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    let (from, to) = month.bounds();
                    let events = provider.events(&calendar.id, from, to);
                    read.lock().unwrap().push((*month, &calendar.id, events));
                }
            });
        }
    });
    let mut failed = None;
    let mut agenda = Agenda {
        calendars: calendars.clone(),
        months: months.iter().map(|month| (*month, Vec::new())).collect(),
        read: BTreeSet::new(),
    };
    for (month, calendar, events) in read.into_inner().unwrap() {
        let kept = agenda.months.entry(month).or_default();
        match events {
            Ok(events) => {
                kept.extend(events);
                agenda.read.insert((month, calendar.clone()));
            }
            // Gone since the list was read, or refused for good: nothing of it to show.
            Err(error) if error.is::<super::Gone>() || error.is::<super::NotAllowed>() => {}
            Err(error) => {
                if before.has_read(month, calendar) {
                    let events = before.months.get(&month).into_iter().flatten();
                    kept.extend(events.filter(|event| event.calendar == *calendar).cloned());
                    agenda.read.insert((month, calendar.clone()));
                }
                failed.get_or_insert(error);
            }
        }
    }
    for events in agenda.months.values_mut() {
        events.sort_by(|a, b| {
            (a.start.moment(), &a.calendar, &a.id).cmp(&(b.start.moment(), &b.calendar, &b.id))
        });
    }
    Ok((agenda, failed))
}

/// Saves what was read of an account, in the background.
pub fn keep(store: &Arc<Store>, account: &str, agenda: &Agenda) {
    store.save_soon(&calendars_record(account), agenda.calendars.clone());
    for (month, events) in &agenda.months {
        let of_month = agenda.read.iter().filter(|(of, _)| of == month);
        let kept = KeptMonth {
            read: of_month.map(|(_, calendar)| calendar.clone()).collect(),
            events: events.clone(),
        };
        store.save_soon(&month.record(account), kept);
    }
}

/// Deletes everything kept of an account that was removed, what was still to be written with
/// it. Blocking (disk).
pub fn remove(store: &Store, account: &str) -> Result<()> {
    let written = store.flush(Instant::now() + WRITING);
    let mut names = store.names(&format!("events-{account}-"));
    names.push(calendars_record(account));
    for name in names {
        store.try_remove(&name)?;
    }
    match written {
        true => Ok(()),
        false => Err(anyhow!("some of the calendar was still being written")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::{Answer, Draft, Service, Times, When};
    use crate::mail::Offline;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Two {
        second_fails: AtomicBool,
        refused: bool,
    }

    fn calendar(id: &str) -> Calendar {
        Calendar {
            id: id.into(),
            account: "abc123".into(),
            name: id.into(),
            color: None,
            writable: true,
            primary: false,
            shown: true,
            video: false,
            own: true,
            answers: true,
            invites: true,
            reminds: Default::default(),
            own_reminders: false,
            deletable: true,
            keeps_private: true,
            keeps_free: true,
        }
    }

    fn event(calendar: &str, id: &str, at: DateTime<Utc>) -> Event {
        Event {
            id: id.into(),
            account: "abc123".into(),
            calendar: calendar.into(),
            uid: id.into(),
            series: None,
            original: None,
            changed_alone: false,
            title: id.into(),
            start: When::At(at),
            end: When::At(at + chrono::Duration::hours(1)),
            place: String::new(),
            notes: String::new(),
            join: None,
            page: None,
            organizer: None,
            made_by: None,
            guests: Vec::new(),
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

    impl Provider for Two {
        fn busy(
            &self,
            _: &[String],
            _: DateTime<Utc>,
            _: DateTime<Utc>,
        ) -> Result<Vec<crate::calendar::busy::Seen>> {
            unreachable!()
        }

        fn create_calendar(&self, _: &str) -> Result<Calendar> {
            unreachable!()
        }

        fn delete_calendar(&self, _: &str) -> Result<()> {
            unreachable!()
        }

        fn calendars(&self) -> Result<Vec<Calendar>> {
            Ok(vec![calendar("a"), calendar("b")])
        }
        fn events(&self, id: &str, from: DateTime<Utc>, _: DateTime<Utc>) -> Result<Vec<Event>> {
            if id == "b" && self.second_fails.load(Ordering::SeqCst) {
                return Err(match self.refused {
                    true => crate::calendar::NotAllowed.into(),
                    false => Offline.into(),
                });
            }
            Ok(vec![event(
                id,
                &format!("{id}-{}", from.format("%m")),
                from,
            )])
        }
        fn search(
            &self,
            _: &str,
            _: &crate::calendar::search::Asked,
        ) -> Result<crate::calendar::search::Found> {
            unreachable!()
        }
        fn create(&self, _: &str, _: &Draft) -> Result<Event> {
            unreachable!()
        }
        fn repeats(&self, _: &Event) -> Result<crate::calendar::Repeats> {
            unreachable!()
        }
        fn update(&self, _: &Event, _: &Draft, _: Times) -> Result<Event> {
            unreachable!()
        }
        fn delete(&self, _: &Event, _: Times) -> Result<()> {
            unreachable!()
        }
        fn answer(&self, _: &Event, _: Answer, _: Times) -> Result<()> {
            unreachable!()
        }
    }

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    #[test]
    fn months_go_from_the_first_to_the_last() {
        let months = Month::between(day("2026-12-28"), day("2027-02-01"));
        let first: Vec<String> = months.iter().map(|m| m.first_day().to_string()).collect();
        assert_eq!(first, ["2026-12-01", "2027-01-01", "2027-02-01"]);
        assert_eq!(
            Month::between(day("2027-02-01"), day("2026-12-28")).len(),
            1
        );
        for month in months {
            let (from, to) = month.bounds();
            assert!(to - from <= chrono::Duration::days(31));
            assert_eq!(from, crate::calendar::midnight(month.first_day()));
            assert_eq!(to, crate::calendar::midnight(month.next().first_day()));
        }
    }

    #[test]
    fn a_calendar_that_fails_keeps_what_was_there_and_a_removed_account_nothing() {
        let store = Arc::new(Store::temp());
        let account = Account {
            id: "abc123".into(),
            service: Service::Google,
            email: "ana@example.com".into(),
            identity: None,
            region: None,
            server: None,
        };
        let months = Month::between(day("2026-12-01"), day("2027-01-31"));
        let provider = Two {
            second_fails: AtomicBool::new(false),
            refused: false,
        };
        let (agenda, failed) = refresh(&store, &account, &provider, &months).unwrap();
        assert!(failed.is_none());
        assert_eq!(agenda.events().len(), 4);
        assert_eq!(load(&store, &account, &months), Agenda::default());
        keep(&store, "abc123", &agenda);
        crate::store::flush_store(&store, Instant::now() + Duration::from_secs(5));
        assert_eq!(load(&store, &account, &months), agenda);
        assert_eq!(load_all(&store, &account), agenda);

        provider.second_fails.store(true, Ordering::SeqCst);
        let (again, failed) = refresh(&store, &account, &provider, &months).unwrap();
        assert!(failed.unwrap().is::<Offline>());
        assert_eq!(again, agenda);

        keep(&store, "abc123", &again);
        remove(&store, "abc123").unwrap();
        crate::store::flush_store(&store, Instant::now() + Duration::from_secs(5));
        assert_eq!(load(&store, &account, &months), Agenda::default());
    }

    #[test]
    fn a_copy_kept_before_calendars_said_their_reminders_still_opens() {
        let mut kept = serde_json::to_value(calendar("a")).unwrap();
        let fields = kept.as_object_mut().unwrap();
        assert!(fields.remove("reminds").is_some() && fields.remove("own_reminders").is_some());
        let opened: Calendar = serde_json::from_value(kept).unwrap();
        assert_eq!(opened, calendar("a"));
        for reminds in [
            crate::calendar::Reminds::Never,
            crate::calendar::Reminds::Before(30),
        ] {
            let said = Calendar {
                reminds,
                ..calendar("a")
            };
            let kept = serde_json::to_vec(&said).unwrap();
            assert_eq!(serde_json::from_slice::<Calendar>(&kept).unwrap(), said);
        }
    }

    #[test]
    fn a_copy_kept_before_calendars_said_they_keep_available_events_offers_it() {
        let mut kept = serde_json::to_value(calendar("a")).unwrap();
        assert!(kept.as_object_mut().unwrap().remove("keeps_free").is_some());
        let opened: Calendar = serde_json::from_value(kept).unwrap();
        assert_eq!(opened, calendar("a"));
        let not = Calendar {
            keeps_free: false,
            ..calendar("a")
        };
        let kept = serde_json::to_vec(&not).unwrap();
        assert_eq!(serde_json::from_slice::<Calendar>(&kept).unwrap(), not);
    }

    #[test]
    fn a_month_a_calendar_was_never_read_for_is_not_known() {
        let store = Arc::new(Store::temp());
        let account = Account {
            id: "abc123".into(),
            service: Service::Google,
            email: "ana@example.com".into(),
            identity: None,
            region: None,
            server: None,
        };
        let months = Month::between(day("2026-12-01"), day("2026-12-31"));
        let refusing = Two {
            second_fails: AtomicBool::new(true),
            refused: true,
        };
        let (agenda, failed) = refresh(&store, &account, &refusing, &months).unwrap();
        assert!(failed.is_none() && !agenda.knows(months[0]));
        let provider = Two {
            refused: false,
            ..refusing
        };
        for _ in 0..2 {
            let (agenda, failed) = refresh(&store, &account, &provider, &months).unwrap();
            assert!(failed.is_some() && !agenda.knows(months[0]));
            assert_eq!((agenda.calendars.len(), agenda.events().len()), (2, 1));
            keep(&store, "abc123", &agenda);
            crate::store::flush_store(&store, Instant::now() + Duration::from_secs(5));
            let kept = load(&store, &account, &months);
            assert_eq!(kept, agenda, "the next time too");
        }
        provider.second_fails.store(false, Ordering::SeqCst);
        let (mut agenda, _) = refresh(&store, &account, &provider, &months).unwrap();
        assert!(agenda.knows(months[0]));
        // One connected since, and read for other months only.
        agenda.calendars.push(calendar("c"));
        keep(&store, "abc123", &agenda);
        crate::store::flush_store(&store, Instant::now() + Duration::from_secs(5));
        assert!(!load(&store, &account, &months).knows(months[0]));
        // A colleague's takes none of the user's time.
        agenda.calendars[2].own = false;
        assert!(agenda.knows(months[0]));
    }
}
