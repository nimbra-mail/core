//! The Screener: with it on, the first mail from someone the user does not know waits to be
//! answered instead of showing in an inbox or notifying. Yes lets the sender in from then on
//! (`allow`); No blocks them (`blocking::block`).
//!
//! - Waiting mail is not moved: it stays in the inbox on the server, and only inbox lists
//!   here leave it out (`blocking::Screen`). Nothing is lost when Nimbra is closed, and
//!   turned off, everything shows again.
//! - A sender is known when the user wrote to them, saved them as a contact, let them in, or
//!   had mail from them before the day the Screener was turned on. The last is asked of the
//!   server (a search), once for each new sender.
//! - A conversation the user wrote in, or with someone known in it, never waits.
//! - A sender not looked up yet (offline, or the search failed) waits too: their mail is in
//!   the Screener, never nowhere, and is looked up again at the next check.
//! - New is what the server took in since it was turned on (`Summary::arrived_ms`): the date
//!   a message gives itself is its sender's to write.
//! - Each account has its own, kept in its store on this device.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::listing::Row;
use crate::mail::{self, Client, Summary, View};
use crate::store::Store;

const KEY: &str = "screener";
/// A page of the inbox, as `check` reads it.
const INBOX_PAGE: usize = 100;
/// How deep into the inbox `check` looks for waiting mail at most.
const INBOX_MOST: usize = 300;
/// How many threads a search for a sender lists: one is enough, and a few of them may be
/// someone else's (a server may find part of an address).
const FOUND_MOST: usize = 3;
/// The same for the day the Screener was turned on, whose later mail is found first.
const FOUND_THAT_DAY: usize = 10;
/// How many senders are looked up at a time (three searches each): the others wait, and are
/// looked up at the next call.
const LOOKUPS_MOST: usize = 25;
/// How many lookups may fail before the rest are left for the next call.
const FAILURES_MOST: usize = 3;
/// How many of the threads waiting are read again at a time, to see whether they still do.
const REREAD_MOST: usize = 50;
/// How many strangers, and how many threads let through (`Gate::passed`), are kept.
const KEPT_MOST: usize = 5_000;

/// What an account's Screener keeps.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Gate {
    pub on: bool,
    /// When it was turned on (ms since the epoch): mail from before never waits.
    pub since_ms: i64,
    /// Senders let in or found to be known: bare addresses, lowercase.
    pub known: BTreeSet<String>,
    /// Senders looked up and not known: not searched for again (`KEPT_MOST` of them).
    pub strangers: BTreeSet<String>,
    /// Threads let through although a row of theirs names someone not known, and who in
    /// them is known (empty: the user, who wrote in it). `KEPT_MOST` of them.
    pub passed: BTreeMap<String, String>,
    /// The threads waiting, as last listed.
    pub waiting: Vec<Row>,
}

/// The account's Screener. Blocking (disk).
pub fn load(store: &Store) -> Gate {
    store.load(KEY).unwrap_or_default()
}

/// Changes the account's Screener, and writes it only when that changed something: most
/// checks bring nothing new. `make` may be asked twice, the second time of the record as it
/// is by then. Blocking (disk).
fn change(store: &Store, make: impl Fn(&mut Gate)) -> Result<()> {
    let mut gate = load(store);
    let before = serde_json::to_vec(&gate)?;
    make(&mut gate);
    if serde_json::to_vec(&gate)? != before {
        store.update(KEY, |gate: &mut Gate| make(gate))?;
    }
    Ok(())
}

/// `change`, where there is nobody to tell that the disk refused.
fn change_or_say(store: &Store, make: impl Fn(&mut Gate)) {
    if change(store, make).is_err() {
        eprintln!("nimbra: could not save the Screener");
    }
}

/// Turns the account's Screener on from `now_ms`, or off: then nothing waits any more. The
/// senders let in are kept for the next time. Blocking (disk).
pub fn set_on(store: &Store, on: bool, now_ms: i64) -> Result<()> {
    change(store, |gate| {
        if gate.on == on {
            return;
        }
        gate.on = on;
        gate.since_ms = now_ms;
        gate.strangers.clear();
        gate.passed.clear();
        gate.waiting.clear();
    })
}

/// Lets one thread through, whoever wrote in it: the user put it in the inbox by hand, from
/// another account. Its sender is not let in by that. Blocking (disk).
pub fn let_through(store: &Store, thread: &str) -> Result<()> {
    change(store, |gate| {
        if gate.on {
            gate.passed.insert(thread.to_string(), String::new());
            gate.waiting.retain(|row| row.id.as_deref() != Some(thread));
        }
    })
}

/// Lets a sender in, now and from now on. Blocking (disk).
pub fn allow(store: &Store, address: &str) -> Result<()> {
    let address = bare(address);
    change(store, |gate| {
        gate.strangers.remove(&address);
        gate.leave_from(&address);
        gate.known.insert(address.clone());
    })
}

/// Undoes an answer: the sender is asked about again. `rows` are their threads that waited
/// before it, which wait again at once, also offline; any other waits at the next `check`.
/// Blocking (disk).
pub fn ask_again(store: &Store, address: &str, rows: &[Row]) -> Result<()> {
    let address = bare(address);
    change(store, |gate| {
        gate.forget(&address);
        gate.strangers.insert(address.clone());
        for row in rows.iter().filter(|r| bare(&r.sender_address) == address) {
            gate.wait_row(row);
        }
    })
}

/// A sender was blocked: their mail waits no more, and they vouch for nobody. Blocking
/// (disk).
pub(crate) fn blocked(store: &Store, address: &str) -> Result<()> {
    let address = bare(address);
    change(store, |gate| {
        gate.forget(&address);
        gate.leave_from(&address);
    })
}

/// `Store::clear_mail_soon`, but the Screener stays as it was set, with the senders let in:
/// no server has them. The mail that waits goes with the rest, and is listed again as it is
/// downloaded. For the apps to call where they clear an account's kept mail. Blocking (disk).
pub fn clear_mail_soon(store: &Arc<Store>) {
    let gate = store.load::<Gate>(KEY);
    store.clear_mail_soon();
    // Written back after the clear (the store's writer keeps the order).
    if let Some(gate) = gate {
        store.save_soon(
            KEY,
            Gate {
                passed: BTreeMap::new(),
                waiting: Vec::new(),
                ..gate
            },
        );
    }
}

/// The app's saved contacts: whether one has an address (lowercase). Set once, at launch.
static SAVED: OnceLock<fn(&str) -> bool> = OnceLock::new();

pub fn set_saved_contacts(has: fn(&str) -> bool) {
    let _ = SAVED.set(has);
}

fn bare(address: &str) -> String {
    mail::address_of(address).trim().to_lowercase()
}

fn has(labels: &[String], label: &str) -> bool {
    labels.iter().any(|l| l == label)
}

/// When a thread's newest message came in. By its date for a row kept before that was asked
/// for (`Summary::arrived_ms`).
fn arrived(thread: &Summary) -> i64 {
    thread.arrived_ms.unwrap_or(thread.timestamp_ms)
}

/// The time of a row's newest message, as it gives it itself.
fn newest(row: &Row) -> i64 {
    row.newest_ms.unwrap_or(row.timestamp_ms)
}

/// A list row as its conversation's: a message listed on its own stands for the thread it is
/// in until that can be read. Without the messages it may hold.
fn as_conversation(row: &Row) -> Row {
    Row {
        id: row.id.as_deref().map(|id| mail::thread_of_row(id).into()),
        message: None,
        body: Default::default(),
        earlier: Default::default(),
        aside: Default::default(),
        html: None,
        loaded: false,
        ..row.clone()
    }
}

impl Gate {
    /// Whether a thread waits, by what is known now.
    pub fn holds(&self, thread: &Summary) -> bool {
        self.holds_latest(thread) && !thread.senders.iter().any(|s| self.known.contains(s))
    }

    /// `holds` by its latest sender alone, as its row is judged.
    fn holds_latest(&self, thread: &Summary) -> bool {
        self.on
            && has(&thread.labels, "INBOX")
            && !thread.message_labels.iter().any(|l| has(l, "SENT"))
            && self.holds_from(&thread.id, &thread.sender_address, arrived(thread))
    }

    /// Whether a list row's thread waits (`holds`; a row does not name every sender, so a
    /// thread let through for another of them is in `passed`).
    pub fn holds_row(&self, row: &Row) -> bool {
        self.on
            && has(&row.labels, "INBOX")
            && !has(&row.labels, "SENT")
            && row.id.as_deref().is_some_and(|id| {
                self.holds_from(
                    id,
                    &row.sender_address,
                    row.arrived_ms.unwrap_or_else(|| newest(row)),
                )
            })
    }

    fn holds_from(&self, id: &str, sender: &str, at: i64) -> bool {
        let sender = bare(sender);
        at > self.since_ms
            && mail::is_address(&sender)
            && !self.known.contains(&sender)
            && !self.passed.contains_key(mail::thread_of_row(id))
    }

    /// Whether a row that does not wait is let through for who wrote in it, not for having
    /// left the inbox.
    pub fn lets_through(&self, row: &Row) -> bool {
        self.known.contains(&bare(&row.sender_address))
            || (row.id.as_deref())
                .is_some_and(|id| self.passed.contains_key(mail::thread_of_row(id)))
    }

    /// The unread threads waiting that `view` would count.
    pub fn unread(&self, view: View) -> u32 {
        let count = self
            .waiting
            .iter()
            .filter(|row| row.unread && view.holds(&row.labels, None) == Some(true))
            .count();
        u32::try_from(count).unwrap_or(u32::MAX)
    }

    /// Puts a thread among those waiting, or its new row in place of the old.
    fn wait(&mut self, thread: &Summary) {
        self.leave(&thread.id);
        self.put(Row::from_summary(thread.clone()));
    }

    /// Puts the conversation of a list row among those waiting, when it waits and is not
    /// there: what the server could not be asked about, or an answer undone.
    fn wait_row(&mut self, row: &Row) {
        let row = as_conversation(row);
        let listed = |id: &str| self.waiting.iter().any(|w| w.id.as_deref() == Some(id));
        if self.holds_row(&row) && !row.id.as_deref().is_some_and(listed) {
            self.put(row);
        }
    }

    fn put(&mut self, row: Row) {
        self.waiting.push(row);
        self.waiting
            .sort_by_key(|row| std::cmp::Reverse(row.timestamp_ms));
    }

    fn leave(&mut self, id: &str) {
        self.waiting.retain(|row| row.id.as_deref() != Some(id));
    }

    /// Takes a sender's threads out of those waiting.
    fn leave_from(&mut self, address: &str) {
        self.waiting
            .retain(|row| bare(&row.sender_address) != address);
    }

    /// The sender is no longer known, nor what was let through on their account.
    fn forget(&mut self, address: &str) {
        self.known.remove(address);
        self.passed.retain(|_, who| who != address);
    }

    /// Whether a thread is among those waiting, as new as `at` or newer.
    fn lists(&self, thread: &str, at: i64) -> bool {
        self.waiting
            .iter()
            .any(|w| w.id.as_deref() == Some(thread) && newest(w) >= at)
    }

    /// Whether a sender was not looked up yet.
    fn undecided(&self, sender: &str) -> bool {
        mail::is_address(sender) && !self.known.contains(sender) && !self.strangers.contains(sender)
    }

    /// Lets go of what is over `KEPT_MOST`, never of what was just learnt nor of the
    /// strangers whose mail waits. What goes is looked up again if it is met again. (`known`
    /// has the user's answers: it is kept whole.)
    fn trim(&mut self, learnt: &Learnt) {
        let over = |len: usize| len.saturating_sub(KEPT_MOST);
        let waiting: BTreeSet<String> = self
            .waiting
            .iter()
            .map(|row| bare(&row.sender_address))
            .collect();
        let old: Vec<String> = self
            .strangers
            .iter()
            .filter(|s| !learnt.strangers.contains(*s) && !waiting.contains(*s))
            .take(over(self.strangers.len()))
            .cloned()
            .collect();
        for sender in &old {
            self.strangers.remove(sender);
        }
        let old: Vec<String> = self
            .passed
            .keys()
            .filter(|thread| !learnt.passed.contains_key(*thread))
            .take(over(self.passed.len()))
            .cloned()
            .collect();
        for thread in &old {
            self.passed.remove(thread);
        }
    }
}

/// What a look at some threads found, to be kept (`Gate`).
#[derive(Default)]
struct Learnt {
    known: BTreeSet<String>,
    strangers: BTreeSet<String>,
    passed: BTreeMap<String, String>,
}

/// One call's look at new mail: what it may still ask of the server.
struct Look<'a> {
    client: &'a Client,
    store: &'a Store,
    lookups: usize,
    failures: usize,
    /// The account's own addresses, its aliases too, once they were needed.
    own: Option<Vec<String>>,
    /// The threads judged so far: not read again for a sender not looked up.
    judged: HashSet<String>,
}

impl<'a> Look<'a> {
    fn new(client: &'a Client, store: &'a Store) -> Self {
        Look {
            client,
            store,
            lookups: 0,
            failures: 0,
            own: None,
            judged: HashSet::new(),
        }
    }

    /// Whether a sender is known. `None`: the server could not say, or was asked enough for
    /// now. Blocking (network: three searches at most, and the account's addresses once).
    fn known(&mut self, gate: &Gate, unblocked: &[String], address: &str) -> Option<bool> {
        // Let in by a contact saved, or mail written, since they were looked up.
        if self.client.contacts().is_some_and(|c| c.wrote_to(address))
            || SAVED.get().is_some_and(|has| has(address))
        {
            return Some(true);
        }
        if gate.strangers.contains(address) {
            return Some(false);
        }
        if has(unblocked, address) {
            return Some(true);
        }
        if self.lookups >= LOOKUPS_MOST || self.failures >= FAILURES_MOST {
            return None;
        }
        self.lookups += 1;
        let found = self.look_up(gate.since_ms, address);
        if found.is_err() {
            self.failures += 1;
        }
        found.ok()
    }

    fn look_up(&mut self, since_ms: i64, address: &str) -> Result<bool> {
        if self.own.is_none() {
            let mut own = vec![bare(&self.client.profile()?.0)];
            // Not every server has them, nor every sign-in may read them.
            let aliases = self.client.send_as().unwrap_or_default();
            own.extend(aliases.iter().map(|alias| bare(&alias.address)));
            self.own = Some(own);
        }
        if self.own.as_ref().is_some_and(|own| has(own, address)) {
            return Ok(true);
        }
        Ok(wrote_before(self.client, since_ms, address)? || written_to(self.client, address)?)
    }

    /// Judges threads (never messages listed on their own: `read_hidden`) the server just
    /// gave, and keeps which of them wait. `by_row`: they were read because a row of theirs
    /// would be hidden. Those that do not wait are let through by name (`Gate::passed`),
    /// whoever the row names.
    fn settle(&mut self, threads: &[Summary], by_row: bool) {
        let gate = load(self.store);
        if !gate.on || threads.is_empty() {
            return;
        }
        let list = crate::blocking::load(self.store);
        let label = crate::blocking::known_label(self.store);
        let blocks = |list: &crate::blocking::Blocklist, thread: &Summary| {
            crate::blocking::is_blocked(thread, &list.senders, label.as_deref())
        };
        // What is learnt goes in as it is found: the next thread may be from the same sender.
        let mut seen = gate;
        let mut learnt = Learnt::default();
        for thread in threads {
            self.judged.insert(thread.id.clone());
            if blocks(&list, thread) || !(by_row || seen.holds_latest(thread)) {
                continue;
            }
            let latest = bare(&thread.sender_address);
            // The latest sender first: known, nobody else needs a look.
            let mut senders = vec![latest.clone()];
            senders.extend(thread.senders.iter().filter(|s| **s != latest).cloned());
            let mut vouches = senders.iter().find(|s| seen.known.contains(*s)).cloned();
            let mut all_told = true;
            if vouches.is_none() && seen.holds_latest(thread) {
                for sender in senders {
                    // Blocked, they vouch for nobody.
                    if !mail::is_address(&sender) || list.senders.contains(&sender) {
                        continue;
                    }
                    match self.known(&seen, &list.unblocked, &sender) {
                        Some(true) => {
                            seen.strangers.remove(&sender);
                            learnt.strangers.remove(&sender);
                            seen.known.insert(sender.clone());
                            learnt.known.insert(sender.clone());
                            vouches = Some(sender);
                            break;
                        }
                        Some(false) => {
                            seen.strangers.insert(sender.clone());
                            learnt.strangers.insert(sender);
                        }
                        None => all_told = false,
                    }
                }
            }
            // Someone else in it may still be known: its row names the latest sender alone, who
            // is left to be looked up again (`again`), and the thread with them.
            if vouches.is_none() && !all_told && learnt.strangers.remove(&latest) {
                seen.strangers.remove(&latest);
            }
            let in_inbox = has(&thread.labels, "INBOX");
            match vouches {
                // Its row names whoever is known already.
                Some(who) if who == latest && !by_row => {}
                Some(who) if in_inbox => {
                    learnt.passed.insert(thread.id.clone(), who);
                }
                None if by_row && in_inbox && !seen.holds_latest(thread) => {
                    learnt.passed.insert(thread.id.clone(), String::new());
                }
                _ => {}
            }
        }
        // As it is by now: the lookups take a while, and the user may have blocked someone.
        let list = crate::blocking::load(self.store);
        change_or_say(self.store, |gate| {
            // Answered meanwhile: the answer stands.
            gate.strangers.retain(|s| !learnt.known.contains(s));
            for stranger in &learnt.strangers {
                if !gate.known.contains(stranger) {
                    gate.strangers.insert(stranger.clone());
                }
            }
            gate.known.extend(learnt.known.iter().cloned());
            for (thread, who) in &learnt.passed {
                if who.is_empty() || gate.known.contains(who) {
                    gate.passed.insert(thread.clone(), who.clone());
                }
            }
            for thread in threads {
                if gate.holds(thread) && !blocks(&list, thread) {
                    gate.wait(thread);
                } else {
                    gate.leave(&thread.id);
                }
            }
            let waiting = std::mem::take(&mut gate.waiting);
            gate.waiting = waiting
                .into_iter()
                .filter(|row| gate.holds_row(row))
                .collect();
            gate.trim(&learnt);
        });
    }

    /// Reads threads and judges them; one that is gone waits no more. False when the server
    /// could not be asked. Blocking (network).
    fn read(&mut self, ids: &[String], by_row: bool) -> bool {
        if ids.is_empty() {
            return true;
        }
        let Ok(threads) = self.client.summaries(ids, false) else {
            return false;
        };
        let lost: Vec<&str> = ids
            .iter()
            .zip(&threads)
            .filter(|(_, thread)| thread.is_none())
            .map(|(id, _)| id.as_str())
            .collect();
        gone(self.store, &lost);
        let threads: Vec<Summary> = threads.into_iter().flatten().collect();
        self.settle(&threads, by_row);
        true
    }

    /// Judges the conversations of rows that would be hidden and are not among those
    /// waiting, as they may not wait at all: a row does not say who else is in its thread.
    /// When they cannot be read, they are listed as the rows have them, so that nothing
    /// hidden is nowhere. Blocking (network, only for new threads).
    fn read_hidden(&mut self, rows: &[Row]) {
        let gate = load(self.store);
        let mut ids: Vec<String> = Vec::new();
        let mut hidden: Vec<&Row> = Vec::new();
        let screen = crate::blocking::Screen {
            gate: Gate::default(),
            ..crate::blocking::Screen::load(self.store)
        };
        // Blocked mail is hidden without waiting.
        let rows = rows
            .iter()
            .filter(|row| gate.holds_row(row) && !screen.hides_row(row));
        for row in rows {
            let Some(id) = row.id.as_deref().map(mail::thread_of_row) else {
                continue;
            };
            let id = id.to_string();
            if gate.lists(&id, newest(row)) {
                continue;
            }
            hidden.push(row);
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        if !self.read(&ids, true) {
            self.failures += 1;
            // The newest message's row stands for its conversation.
            hidden.sort_by_key(|row| std::cmp::Reverse(newest(row)));
            change_or_say(self.store, |gate| {
                for row in &hidden {
                    gate.wait_row(row);
                }
            });
        }
    }

    /// Looks up again the senders of waiting threads that could not be looked up before,
    /// the threads read afresh for who else is in them. Blocking (network, only when there
    /// are any).
    fn again(&mut self) {
        if self.failures > 0 || self.lookups >= LOOKUPS_MOST {
            return;
        }
        let gate = load(self.store);
        if !gate.on {
            return;
        }
        let ids: Vec<String> = gate
            .waiting
            .iter()
            .filter(|row| gate.undecided(&bare(&row.sender_address)))
            .filter_map(|row| row.id.clone())
            .filter(|id| !self.judged.contains(id))
            .take(LOOKUPS_MOST - self.lookups)
            .collect();
        self.read(&ids, false);
    }
}

/// Whether a search's thread counts: what the user threw away says nothing.
fn counts(thread: &Summary) -> bool {
    !has(&thread.labels, "SPAM") && !has(&thread.labels, "TRASH")
}

/// Whether mail came from `address` before the Screener was turned on. The server is asked
/// by when it took the mail in, so a date the sender made up does not count. A search knows
/// only days: of the day it was turned on, a thread counts when all of it is from before.
/// Blocking (network: two searches at most).
fn wrote_before(client: &Client, since_ms: i64, address: &str) -> Result<bool> {
    let (Some(address), Some(since)) = (
        mail::searchable_address(address),
        chrono::DateTime::from_timestamp_millis(since_ms),
    ) else {
        return Ok(false);
    };
    let day = since.with_timezone(&chrono::Local).date_naive();
    let found = |before: chrono::NaiveDate, most: usize| -> Result<Vec<Summary>> {
        let words = format!("from:{address} before:{}", before.format("%Y-%m-%d"));
        let (found, _) = client.threads_page(View::Search, Some(&words), most, None)?;
        Ok(found)
    };
    // A server may find part of an address, or go by the message's own date.
    let theirs = |t: &Summary| {
        counts(t)
            && t.senders.iter().any(|s| s == address)
            && (t.people.is_empty()
                || t.people.iter().any(|met| {
                    met.timestamp_ms <= since_ms && met.from.address.eq_ignore_ascii_case(address)
                }))
    };
    if found(day, FOUND_MOST)?
        .iter()
        .any(|t| theirs(t) && (t.message_count > 1 || arrived(t) <= since_ms))
    {
        return Ok(true);
    }
    let Some(next) = day.succ_opt() else {
        return Ok(false);
    };
    Ok(found(next, FOUND_THAT_DAY)?
        .iter()
        .any(|t| theirs(t) && arrived(t) <= since_ms))
}

/// Whether the user wrote to `address`. Blocking (network: one search).
fn written_to(client: &Client, address: &str) -> Result<bool> {
    let Some(address) = mail::searchable_address(address) else {
        return Ok(false);
    };
    let words = format!("in:sent to:{address}");
    let (found, _) = client.threads_page(View::Search, Some(&words), FOUND_MOST, None)?;
    Ok(found.iter().filter(|t| counts(t)).any(|t| {
        if t.people.is_empty() {
            // A row kept does not say who it was to: Gmail finds whole addresses.
            return t.message_labels.iter().any(|l| has(l, "SENT"));
        }
        t.people.iter().filter(|met| met.sent).any(|met| {
            met.to
                .iter()
                .chain(&met.cc)
                .any(|to| to.address.trim().eq_ignore_ascii_case(address))
        })
    }))
}

/// Looks up the senders of `threads` not looked up yet, and keeps which of the threads wait.
/// To call with what the server just listed, conversations or messages, before the list is
/// screened (`blocking::Screen`). Senders that could not be looked up before are looked up
/// again. Nothing is asked while the Screener is off. Blocking (network).
pub fn judge(client: &Client, store: &Store, threads: &[Summary]) {
    if !load(store).on {
        return;
    }
    let mut look = Look::new(client, store);
    let (messages, threads): (Vec<&Summary>, Vec<&Summary>) = threads
        .iter()
        .partition(|thread| mail::is_message_row(&thread.id));
    look.settle(&threads.into_iter().cloned().collect::<Vec<_>>(), false);
    let messages: Vec<Row> = messages
        .into_iter()
        .map(|message| Row::from_summary(message.clone()))
        .collect();
    look.read_hidden(&messages);
    look.again();
}

/// `judge` for rows already made of what the server listed (a page of `view`, before it is
/// screened): the threads of those that would be hidden without being among the ones
/// waiting are read. A page of the inbox also says which of the threads waiting are read by
/// now, and which it should have and has not: those are read again, and wait no more when
/// they were moved or deleted elsewhere. Blocking (network, only for those threads).
pub fn judge_rows<T: AsRef<Row>>(client: &Client, store: &Store, view: View, rows: &[T]) {
    judge_page(client, store, view, rows, false);
}

/// `judge_rows` for the first page of `view`, also when it is empty: a thread waiting that is
/// newer than all of it should be there too. Blocking (network, as `judge_rows`).
pub fn judge_first_rows<T: AsRef<Row>>(client: &Client, store: &Store, view: View, rows: &[T]) {
    judge_page(client, store, view, rows, true);
}

fn judge_page<T: AsRef<Row>>(client: &Client, store: &Store, view: View, rows: &[T], first: bool) {
    let gate = load(store);
    if !gate.on {
        return;
    }
    let mut look = Look::new(client, store);
    if view.base() == View::Inbox {
        let listed: HashSet<&str> = rows
            .iter()
            .filter_map(|row| Some(mail::thread_of_row(row.as_ref().id.as_deref()?)))
            .collect();
        change_or_say(store, |gate| {
            for w in &mut gate.waiting {
                // (A message's row does not say whether the others of its thread are read.)
                let row = rows.iter().find(|row| row.as_ref().id == w.id);
                if let Some(row) = row {
                    w.unread = row.as_ref().unread;
                }
            }
        });
        let times = || rows.iter().map(|row| row.as_ref().timestamp_ms);
        let due = |at: i64| match (times().min(), times().max()) {
            (Some(oldest), Some(newest)) => at > oldest && (first || at <= newest),
            _ => first,
        };
        let missing: Vec<String> = gate
            .waiting
            .iter()
            .filter(|w| due(w.timestamp_ms))
            .filter_map(|w| w.id.clone())
            .filter(|id| !listed.contains(id.as_str()))
            .take(REREAD_MOST)
            .collect();
        if !look.read(&missing, false) {
            look.failures += 1;
        }
    }
    let hidden: Vec<Row> = rows
        .iter()
        .map(|row| -> &Row { row.as_ref() })
        .filter(|row| gate.holds_row(row))
        .cloned()
        .collect();
    look.read_hidden(&hidden);
    look.again();
}

/// The user made `change` to conversations, wherever they are listed: those that wait are
/// read there too, or gone with it. One brought back waits again at the next listing or
/// `check`. A message's own row says nothing of its conversation. Blocking (disk).
pub fn changed(store: &Store, ids: &[String], change: mail::Change) {
    use mail::Change::{Archive, MarkRead, MarkUnread, Spam, Trash};
    if !matches!(change, Archive | MarkRead | MarkUnread | Spam | Trash) {
        return;
    }
    change_or_say(store, |gate| {
        for id in ids {
            if matches!(change, MarkRead | MarkUnread) {
                for row in &mut gate.waiting {
                    if row.id.as_deref() == Some(id) {
                        row.unread = change == MarkUnread;
                    }
                }
            } else {
                gate.leave(id);
            }
        }
    });
}

/// The threads the change feed says are gone wait no more. Blocking (disk).
pub fn gone(store: &Store, ids: &[&str]) {
    if !ids.is_empty() {
        change_or_say(store, |gate| ids.iter().for_each(|id| gate.leave(id)));
    }
}

/// Lists the inbox back to when the Screener was turned on (`INBOX_MOST` threads at most) and
/// keeps which threads wait. Those that waited before and are not listed are read again:
/// answered, moved or deleted elsewhere, they are gone. Blocking (network: one list request
/// a page, `judge`, and those threads' rows).
pub fn check(client: &Client, store: &Store) {
    let gate = load(store);
    if !gate.on {
        return;
    }
    let mut threads: Vec<Summary> = Vec::new();
    let mut page: Option<String> = None;
    while threads.len() < INBOX_MOST {
        let Ok((listed, next)) =
            client.threads_page(View::Inbox, None, INBOX_PAGE, page.as_deref())
        else {
            return;
        };
        let older = listed.iter().any(|t| arrived(t) <= gate.since_ms);
        let empty = listed.is_empty();
        threads.extend(listed);
        page = next;
        if older || empty || page.is_none() {
            break;
        }
    }
    let mut look = Look::new(client, store);
    look.settle(&threads, false);
    // Only what waited when the list was asked for: mail that came since is not in it. Read,
    // not dropped: mail with an old date is listed further down than this looks.
    let missing: Vec<String> = gate
        .waiting
        .iter()
        .filter_map(|w| w.id.clone())
        .filter(|id| !threads.iter().any(|t| t.id == *id))
        .take(REREAD_MOST)
        .collect();
    look.read(&missing, false);
    look.again();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocking::{self, Screen};
    use crate::mail::{Met, Person};
    use crate::testing::Fake;
    use std::sync::atomic::Ordering::SeqCst;

    /// Turned on at noon of the tenth day: `NOW + 100` is after it, `BEFORE` days earlier,
    /// wherever the tests run.
    const DAY: i64 = 86_400_000;
    const NOW: i64 = 10 * DAY + DAY / 2;
    const BEFORE: i64 = 5 * DAY;

    fn account() -> (Arc<Fake>, Arc<Client>, Store) {
        let fake = Fake::new("me@example.com");
        let client: Arc<Client> = fake.clone();
        let store = Store::temp();
        set_on(&store, true, NOW).unwrap();
        (fake, client, store)
    }

    fn ids(rows: Vec<Row>) -> Vec<String> {
        rows.into_iter().filter_map(|r| r.id).collect()
    }

    fn waiting(store: &Store) -> Vec<String> {
        ids(load(store).waiting)
    }

    fn inbox(client: &Client, store: &Store) -> Vec<String> {
        let (mut threads, _) = client.threads_page(View::Inbox, None, 50, None).unwrap();
        judge(client, store, &threads);
        Screen::load(store).drop_threads(View::Inbox, &mut threads);
        threads.into_iter().map(|t| t.id).collect()
    }

    /// The inbox's messages, one row each, as a list of messages shows them.
    fn messages(client: &Client, store: &Store) -> Vec<String> {
        let (mut rows, _) = client.messages_page(View::Inbox, None, 50, None).unwrap();
        judge(client, store, &rows);
        Screen::load(store).drop_threads(View::Inbox, &mut rows);
        rows.into_iter().map(|t| t.id).collect()
    }

    fn page(client: &Client) -> Vec<Row> {
        let (threads, _) = client.threads_page(View::Inbox, None, 50, None).unwrap();
        threads.into_iter().map(Row::from_summary).collect()
    }

    fn person(address: &str) -> Person {
        Person {
            name: String::new(),
            address: address.into(),
        }
    }

    /// Mail from `sender` that came in at `at`, filed away.
    fn mail_from(sender: &str, at: i64) -> Summary {
        let mut thread = Fake::thread("before", &[], at);
        thread.sender_address = sender.into();
        thread.senders = vec![sender.into()];
        thread
    }

    /// A message the user sent to `to`.
    fn sent_to(to: &str) -> Summary {
        let mut thread = Fake::thread("sent", &["SENT"], BEFORE);
        thread.senders = vec!["me@example.com".into()];
        thread.people = vec![Met {
            from: person("me@example.com"),
            to: vec![person(to)],
            sent: true,
            ..Met::default()
        }];
        thread
    }

    /// A thread the user put in the inbox by hand does not wait, though nobody knows its
    /// sender; the rest of theirs still does.
    #[test]
    fn a_thread_let_through_does_not_wait_and_its_sender_still_does() {
        let (fake, client, store) = account();
        for id in ["put", "other"] {
            let mut thread = Fake::thread(id, &["INBOX"], NOW + 100);
            thread.sender_address = "stranger@example.org".into();
            thread.senders = vec!["stranger@example.org".into()];
            fake.add(thread);
        }
        let_through(&store, "put").unwrap();
        assert_eq!(inbox(&*client, &store), ["put"]);
        assert_eq!(waiting(&store), ["other"]);
        // One that waited already comes in too.
        let_through(&store, "other").unwrap();
        assert!(waiting(&store).is_empty());
    }

    #[test]
    fn off_nothing_waits_and_nothing_is_asked() {
        let (fake, client, store) = account();
        set_on(&store, false, 0).unwrap();
        fake.add(Fake::thread("new", &["INBOX", "UNREAD"], NOW + 100));
        assert_eq!(inbox(&*client, &store), ["new"]);
        assert!(waiting(&store).is_empty());
        let rows = page(&*client);
        let threads = vec![Fake::thread("new", &["INBOX"], NOW + 100)];
        let updates = vec![("new".to_string(), Some(threads[0].clone()))];
        let asked = fake.requests.load(SeqCst);
        judge(&*client, &store, &threads);
        judge_rows(&*client, &store, View::Inbox, &rows);
        judge_first_rows(&*client, &store, View::Inbox, &[] as &[Row]);
        check(&*client, &store);
        crate::listing::screened_updates(&*client, &store, View::Inbox, &updates);
        assert_eq!(
            blocking::screen(&*client, &store, vec!["new".into()]),
            ["new"]
        );
        assert_eq!(fake.requests.load(SeqCst), asked);
        assert!(waiting(&store).is_empty());
    }

    #[test]
    fn a_strangers_mail_waits_unmoved_and_does_not_notify() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("old", &["INBOX"], BEFORE));
        fake.add(Fake::thread("new", &["INBOX", "UNREAD"], NOW + 100));
        assert_eq!(inbox(&*client, &store), ["old"]);
        assert_eq!(waiting(&store), ["new"]);
        assert_eq!(load(&store).unread(View::Inbox), 1);
        assert!(blocking::screen(&*client, &store, vec!["new".into()]).is_empty());
        assert_eq!(fake.labels_of("new"), ["INBOX", "UNREAD"], "not moved");
        // Turned off, it is back.
        set_on(&store, false, 0).unwrap();
        assert_eq!(inbox(&*client, &store), ["new", "old"]);
    }

    #[test]
    fn someone_who_wrote_before_is_known() {
        let (fake, client, store) = account();
        fake.add(mail_from("new@example.com", BEFORE));
        fake.add(Fake::thread("new", &["INBOX", "UNREAD"], NOW + 100));
        assert_eq!(inbox(&*client, &store), ["new"]);
        assert_eq!(
            blocking::screen(&*client, &store, vec!["new".into()]),
            ["new"]
        );

        // Their mail in Spam does not make them known, nor that of an address theirs is a
        // part of.
        for (sender, labels) in [
            ("new@example.com", vec!["SPAM".to_string()]),
            ("brand-new@example.com", vec![]),
        ] {
            let (fake, client, store) = account();
            fake.add(Summary {
                labels,
                ..mail_from(sender, BEFORE)
            });
            fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
            assert!(inbox(&*client, &store).is_empty(), "{sender}");
        }
    }

    #[test]
    fn someone_who_wrote_before_and_continues_that_thread_is_known() {
        let (fake, client, store) = account();
        let mut newer = Fake::thread("m:trip:second", &["INBOX"], NOW + 100);
        newer.sender_address = "ana@example.com".into();
        newer.senders = vec!["ana@example.com".into()];
        fake.messages.lock().unwrap().push(newer);
        // Makes the thread's row again from both.
        fake.add_message("trip", "ana", &["INBOX"], BEFORE);
        assert_eq!(client.summary("trip", false).unwrap().message_count, 2);
        assert_eq!(inbox(&*client, &store), ["trip"]);
        assert!(load(&store).known.contains("ana@example.com"));
    }

    #[test]
    fn a_strangers_own_new_mail_does_not_make_them_known() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("new", &["INBOX"], NOW + 200));
        fake.add(mail_from("new@example.com", NOW + 100));
        assert!(inbox(&*client, &store).is_empty());
        assert_eq!(waiting(&store), ["new"]);
    }

    #[test]
    fn someone_who_wrote_earlier_the_day_it_was_turned_on_is_known() {
        let (fake, client, store) = account();
        // Their mail since, that same day, is found before it.
        for n in 1..=FOUND_MOST {
            fake.add(Summary {
                id: format!("later{n}"),
                ..mail_from("new@example.com", NOW + n as i64)
            });
        }
        fake.add(mail_from("new@example.com", NOW - 100));
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        assert_eq!(inbox(&*client, &store), ["new"]);

        // A conversation begun since says nothing, however many messages it has.
        let (fake, client, store) = account();
        fake.add(Summary {
            message_count: 2,
            ..mail_from("new@example.com", NOW + 50)
        });
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        assert!(inbox(&*client, &store).is_empty());
        assert_eq!(waiting(&store), ["new"]);
    }

    #[test]
    fn mail_dated_back_by_its_sender_waits_too() {
        let (fake, client, store) = account();
        let mut new = Fake::thread("new", &["INBOX"], BEFORE);
        new.arrived_ms = Some(NOW + 100);
        fake.add(new);
        fake.add(Fake::thread("old", &["INBOX"], BEFORE + 100));
        assert_eq!(inbox(&*client, &store), ["old"]);
        assert_eq!(waiting(&store), ["new"]);
        // Its row, and a check that lists it far down, say the same.
        assert!(load(&store).holds_row(&load(&store).waiting[0]));
        check(&*client, &store);
        assert_eq!(waiting(&store), ["new"]);
    }

    #[test]
    fn someone_written_to_is_known() {
        let (fake, client, store) = account();
        fake.add(sent_to("New@example.com"));
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        assert_eq!(inbox(&*client, &store), ["new"]);
    }

    #[test]
    fn mail_sent_to_an_address_theirs_is_a_part_of_does_not_count() {
        let (fake, client, store) = account();
        // An IMAP server finds any part of an address.
        fake.add(sent_to("brand-new@example.com"));
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        assert!(inbox(&*client, &store).is_empty());
        assert_eq!(waiting(&store), ["new"]);
    }

    #[test]
    fn a_saved_contact_never_waits() {
        set_saved_contacts(|address| address == "saved@example.com");
        let (fake, client, store) = account();
        fake.add(Fake::thread("saved", &["INBOX"], NOW + 100));
        assert_eq!(inbox(&*client, &store), ["saved"]);
        assert!(waiting(&store).is_empty());
    }

    #[test]
    fn a_known_sender_not_looked_up_yet_notifies_and_is_listed() {
        let mail = |fake: &Fake| {
            fake.add(mail_from("new@example.com", BEFORE));
            fake.add(Fake::thread("new", &["INBOX", "UNREAD"], NOW + 100));
            fake.add(Fake::thread("other", &["INBOX", "UNREAD"], NOW + 110));
        };
        let (fake, client, store) = account();
        mail(&fake);
        assert_eq!(
            blocking::screen(&*client, &store, vec!["new".into(), "other".into()]),
            ["new"]
        );
        let (fake, client, store) = account();
        mail(&fake);
        let listed = crate::listing::refresh(&*client, &store, View::Inbox, None).unwrap();
        assert_eq!(ids(listed.rows), ["new"]);
        assert_eq!(load(&store).unread(View::Inbox), 1);
    }

    #[test]
    fn a_conversation_with_the_user_or_someone_known_never_waits() {
        let (fake, client, store) = account();
        fake.add_message("mine", "me", &["SENT"], NOW + 50);
        fake.add_message("mine", "stranger", &["INBOX"], NOW + 100);
        fake.add_message("shared", "ana", &["INBOX"], NOW + 50);
        fake.add_message("shared", "colleague", &["INBOX"], NOW + 110);
        allow(&store, "ana@example.com").unwrap();
        assert_eq!(inbox(&*client, &store), ["shared", "mine"]);
        // Its row, which names only the latest sender, stays too.
        let shared = client.summary("shared", false).unwrap();
        judge(&*client, &store, std::slice::from_ref(&shared));
        assert!(!load(&store).holds_row(&Row::from_summary(shared.clone())));
        // Until who is known in it is asked about again.
        ask_again(&store, "ana@example.com", &[]).unwrap();
        assert!(load(&store).holds_row(&Row::from_summary(shared)));
    }

    #[test]
    fn messages_listed_on_their_own_are_judged_by_their_conversation() {
        let (fake, client, store) = account();
        fake.add_message("mine", "me", &["SENT"], NOW + 50);
        fake.add_message("mine", "stranger", &["INBOX"], NOW + 100);
        fake.add_message("shared", "ana", &["INBOX"], NOW + 50);
        fake.add_message("shared", "colleague", &["INBOX"], NOW + 110);
        fake.add_message("known-last", "someone", &["INBOX"], NOW + 60);
        fake.add_message("known-last", "ana", &["INBOX"], NOW + 120);
        fake.add_message("cold", "seller", &["INBOX", "UNREAD"], NOW + 130);
        allow(&store, "ana@example.com").unwrap();
        assert_eq!(
            messages(&*client, &store),
            [
                "m:known-last:ana",
                "m:shared:colleague",
                "m:mine:stranger",
                "m:known-last:someone",
                "m:shared:ana",
            ]
        );
        // Hidden, it is in the Screener, as its conversation.
        assert_eq!(waiting(&store), ["cold"]);
        assert!(load(&store).waiting[0].message.is_none());
        assert!(!load(&store).passed.contains_key("cold"));
        // Told already: nothing is read again.
        let asked = fake.requests.load(SeqCst);
        let (rows, _) = client.messages_page(View::Inbox, None, 50, None).unwrap();
        judge(&*client, &store, &rows);
        assert_eq!(fake.requests.load(SeqCst), asked + 1, "the page alone");
    }

    #[test]
    fn yes_lets_the_sender_in_and_can_be_undone() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        inbox(&*client, &store);
        let rows = load(&store).waiting;
        allow(&store, "New <NEW@example.com>").unwrap();
        assert!(waiting(&store).is_empty());
        assert_eq!(inbox(&*client, &store), ["new"]);
        // Offline too.
        fake.offline.store(true, SeqCst);
        ask_again(&store, "new@example.com", &rows).unwrap();
        check(&*client, &store);
        assert_eq!(waiting(&store), ["new"]);
        fake.offline.store(false, SeqCst);
        assert!(inbox(&*client, &store).is_empty());
        assert_eq!(waiting(&store), ["new"]);
    }

    #[test]
    fn no_blocks_the_sender_and_unblocking_lets_them_in() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("new", &["INBOX", "UNREAD"], NOW + 100));
        inbox(&*client, &store);
        let (label, moved) = blocking::block(&*client, &store, "new@example.com").unwrap();
        assert_eq!(moved, 1);
        assert_eq!(fake.labels_of("new"), std::slice::from_ref(&label));
        assert!(waiting(&store).is_empty());
        blocking::unblock(&*client, &store, "new@example.com", Some("new")).unwrap();
        assert_eq!(inbox(&*client, &store), ["new"]);
    }

    #[test]
    fn a_blocked_senders_mail_never_waits() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        inbox(&*client, &store);
        assert_eq!(waiting(&store), ["new"]);
        // Offline: only the list of senders changes.
        blocking::set(&store, "new@example.com", true).unwrap();
        assert!(waiting(&store).is_empty());
        // Mail from them since is hidden as blocked, and nobody is asked about it.
        assert!(inbox(&*client, &store).is_empty());
        judge_rows(&*client, &store, View::Inbox, &page(&*client));
        assert!(waiting(&store).is_empty());
        assert_eq!(load(&store).unread(View::Inbox), 0);
    }

    #[test]
    fn the_blocked_sweep_never_moves_waiting_mail() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("bad", &["INBOX"], NOW + 110));
        fake.add(Fake::thread("new", &["INBOX", "UNREAD"], NOW + 100));
        blocking::set(&store, "bad@example.com", true).unwrap();
        blocking::label_id(&*client).unwrap();
        assert_eq!(blocking::sweep(&*client, &store), 1);
        assert_eq!(fake.labels_of("new"), ["INBOX", "UNREAD"]);
        assert_eq!(waiting(&store), ["new"]);
    }

    #[test]
    fn offline_a_new_sender_waits_until_they_can_be_looked_up() {
        let (fake, client, store) = account();
        let new = Fake::thread("new", &["INBOX"], NOW + 100);
        fake.add(new.clone());
        fake.add(mail_from("new@example.com", BEFORE));
        fake.offline.store(true, SeqCst);
        judge(&*client, &store, &[new]);
        assert_eq!(waiting(&store), ["new"]);
        fake.offline.store(false, SeqCst);
        check(&*client, &store);
        assert!(waiting(&store).is_empty());
        assert_eq!(inbox(&*client, &store), ["new"]);
    }

    #[test]
    fn a_failed_lookup_is_tried_again_at_the_next_look() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        fake.add(mail_from("new@example.com", BEFORE));
        fake.searches_fail.store(true, SeqCst);
        assert!(inbox(&*client, &store).is_empty());
        assert_eq!(waiting(&store), ["new"]);
        assert!(load(&store).strangers.is_empty(), "not known to be one");
        fake.searches_fail.store(false, SeqCst);
        // A look that brings nothing of theirs, not even a thread.
        judge(&*client, &store, &[]);
        assert!(waiting(&store).is_empty());
        assert!(load(&store).known.contains("new@example.com"));
    }

    #[test]
    fn a_thread_waits_to_be_looked_at_again_for_anyone_in_it() {
        let (fake, client, store) = account();
        // Enough new senders that the lookups end between the two of the last thread.
        for n in 1..LOOKUPS_MOST {
            fake.add(Fake::thread(
                &format!("s{n}"),
                &["INBOX"],
                NOW + 200 + n as i64,
            ));
        }
        fake.add(mail_from("ana@example.com", BEFORE));
        fake.add_message("shared", "ana", &["INBOX"], NOW + 100);
        fake.add_message("shared", "colleague", &["INBOX"], NOW + 110);
        assert!(inbox(&*client, &store).is_empty());
        assert!(waiting(&store).contains(&"shared".to_string()));
        assert_eq!(inbox(&*client, &store), ["shared"]);
        assert!(!waiting(&store).contains(&"shared".to_string()));
    }

    #[test]
    fn so_many_senders_are_looked_up_at_a_time_and_the_rest_next() {
        let (fake, client, store) = account();
        let senders = LOOKUPS_MOST + 5;
        for n in 0..senders {
            fake.add(Fake::thread(
                &format!("s{n}"),
                &["INBOX"],
                NOW + 100 + n as i64,
            ));
        }
        assert!(inbox(&*client, &store).is_empty());
        assert_eq!(waiting(&store).len(), senders, "all listed at once");
        assert_eq!(load(&store).strangers.len(), LOOKUPS_MOST);
        judge(&*client, &store, &[]);
        assert_eq!(load(&store).strangers.len(), senders);
        assert_eq!(waiting(&store).len(), senders);
    }

    #[test]
    fn offline_what_the_list_hides_is_in_the_screener() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("new", &["INBOX", "UNREAD"], NOW + 100));
        fake.add_message("talk", "someone", &["INBOX"], NOW + 90);
        let mut rows = page(&*client);
        let (messages, _) = client.messages_page(View::Inbox, None, 50, None).unwrap();
        rows.retain(|row| row.id.as_deref() == Some("new"));
        rows.extend(messages.into_iter().map(Row::from_summary));
        fake.offline.store(true, SeqCst);
        judge_rows(&*client, &store, View::Inbox, &rows);
        Screen::load(&store).drop_rows(View::Inbox, &mut rows);
        assert!(rows.is_empty());
        assert_eq!(waiting(&store), ["new", "talk"]);
        assert_eq!(load(&store).unread(View::Inbox), 1);
    }

    #[test]
    fn rows_that_cannot_be_read_wait_and_are_looked_at_again() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        fake.add(mail_from("new@example.com", BEFORE));
        let rows = page(&*client);
        // The server answers, but not this.
        fake.summaries_fail.store(true, SeqCst);
        judge_rows(&*client, &store, View::Inbox, &rows);
        assert_eq!(waiting(&store), ["new"]);
        fake.summaries_fail.store(false, SeqCst);
        judge_rows(&*client, &store, View::Inbox, &rows);
        assert!(waiting(&store).is_empty());
        assert!(!load(&store).holds_row(&rows[0]));
    }

    #[test]
    fn a_check_forgets_what_left_the_inbox() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        fake.add(Fake::thread("other", &["INBOX"], NOW + 110));
        check(&*client, &store);
        assert_eq!(waiting(&store), ["other", "new"]);
        fake.add(Fake::thread("new", &[], NOW + 100));
        check(&*client, &store);
        assert_eq!(waiting(&store), ["other"]);
        gone(&store, &["other"]);
        assert!(waiting(&store).is_empty());
    }

    #[test]
    fn a_page_of_the_inbox_says_what_waits_no_more() {
        let (fake, client, store) = account();
        for (id, at) in [("a", 100), ("b", 110), ("c", 120)] {
            fake.add(Fake::thread(id, &["INBOX", "UNREAD"], NOW + at));
        }
        judge_rows(&*client, &store, View::Inbox, &page(&*client));
        assert_eq!(waiting(&store), ["c", "b", "a"]);
        // Read, and archived, elsewhere.
        fake.add(Fake::thread("a", &["INBOX"], NOW + 100));
        fake.add(Fake::thread("b", &["UNREAD"], NOW + 110));
        judge_first_rows(&*client, &store, View::Primary, &page(&*client));
        assert_eq!(
            waiting(&store).len(),
            3,
            "a tab does not list the whole inbox"
        );
        judge_rows(&*client, &store, View::Inbox, &page(&*client));
        assert_eq!(waiting(&store), ["c", "a"]);
        assert_eq!(load(&store).unread(View::Inbox), 1);
    }

    #[test]
    fn a_first_page_says_that_the_newest_waits_no_more() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("old", &["INBOX"], BEFORE));
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        judge_first_rows(&*client, &store, View::Inbox, &page(&*client));
        assert_eq!(waiting(&store), ["new"]);
        // Archived elsewhere. A page further down says nothing of what is newer.
        fake.add(Fake::thread("new", &[], NOW + 100));
        judge_rows(&*client, &store, View::Inbox, &page(&*client));
        assert_eq!(waiting(&store), ["new"]);
        judge_first_rows(&*client, &store, View::Inbox, &page(&*client));
        assert!(waiting(&store).is_empty());

        // The whole inbox emptied; what is still in it stays, whatever the page says.
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        fake.add(Fake::thread("kept", &["INBOX"], NOW + 110));
        judge_first_rows(&*client, &store, View::Inbox, &page(&*client));
        fake.threads.lock().unwrap().retain(|t| t.id != "new");
        judge_first_rows(&*client, &store, View::Inbox, &[] as &[Row]);
        assert_eq!(waiting(&store), ["kept"]);
    }

    #[test]
    fn clearing_the_kept_mail_keeps_the_answers() {
        let (fake, client, store) = account();
        let store = Arc::new(store);
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        allow(&store, "ana@example.com").unwrap();
        inbox(&*client, &store);
        crate::accounts::clear_kept_mail(&store, &*client);
        let gate = load(&store);
        assert!(gate.on && gate.since_ms == NOW);
        assert!(gate.known.contains("ana@example.com"));
        assert!(gate.waiting.is_empty(), "no mail stays");
        assert!(inbox(&*client, &store).is_empty());
        assert_eq!(waiting(&store), ["new"]);
    }

    #[test]
    fn what_is_kept_has_an_end_but_for_the_answers() {
        let mut gate = Gate {
            on: true,
            ..Gate::default()
        };
        for n in 0..KEPT_MOST + 10 {
            gate.known.insert(format!("k{n}@example.com"));
            gate.strangers.insert(format!("s{n:05}@example.com"));
            gate.passed.insert(format!("t{n:05}"), String::new());
        }
        gate.waiting.push(Row {
            sender_address: "s00000@example.com".into(),
            ..Row::default()
        });
        let learnt = Learnt {
            strangers: ["s00001@example.com".to_string()].into(),
            passed: [("t00000".to_string(), String::new())].into(),
            ..Learnt::default()
        };
        gate.trim(&learnt);
        assert_eq!(gate.known.len(), KEPT_MOST + 10);
        assert_eq!(gate.strangers.len(), KEPT_MOST);
        assert_eq!(gate.passed.len(), KEPT_MOST);
        assert!(gate.strangers.contains("s00000@example.com"), "waits");
        assert!(gate.strangers.contains("s00001@example.com"), "just learnt");
        assert!(gate.passed.contains_key("t00000"));
    }

    #[test]
    fn a_look_that_changes_nothing_writes_nothing() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("new", &["INBOX"], NOW + 100));
        inbox(&*client, &store);
        let made = std::cell::Cell::new(0);
        change(&store, |_| made.set(made.get() + 1)).unwrap();
        assert_eq!(made.get(), 1, "not made to the record");
        change(&store, |gate| {
            made.set(made.get() + 1);
            gate.known.insert("ana@example.com".into());
        })
        .unwrap();
        assert_eq!(made.get(), 3);
        assert!(load(&store).known.contains("ana@example.com"));
    }
}
