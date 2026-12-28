//! Notes: one private note on a conversation, as a reminder to oneself. Kept only on this
//! device, encrypted in an app-wide store of its own (`Store::open_shared`), by account and
//! thread (a message listed on its own by its row's id, `mail::message_row_id`): never sent
//! to the mail server. The apps show it at the top of the conversation and under its row's
//! preview, and tell their windows and screens when one changed (`set` and `restore` say
//! whether any did).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::store::Store;

/// The record the notes are kept under.
const RECORD: &str = "notes";
/// The longest note kept, in characters.
pub const MOST_CHARS: usize = 2000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Note {
    pub text: String,
    /// The conversation's subject when the note was written, to list the notes by.
    pub subject: String,
    pub at_ms: i64,
}

/// Every note: by account id, then by thread id.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Notes(HashMap<String, HashMap<String, Note>>);

impl Notes {
    pub fn get(&self, account: &str, thread: &str) -> Option<&Note> {
        self.0.get(account)?.get(thread)
    }

    /// Writes the note on `thread`, or removes it when `text` is blank. Whether it changed.
    pub fn set(
        &mut self,
        account: &str,
        thread: &str,
        text: &str,
        subject: &str,
        at_ms: i64,
    ) -> bool {
        let text: String = text.trim().chars().take(MOST_CHARS).collect();
        if text.is_empty() {
            let Some(threads) = self.0.get_mut(account) else {
                return false;
            };
            let removed = threads.remove(thread).is_some();
            if threads.is_empty() {
                self.0.remove(account);
            }
            return removed;
        }
        let threads = self.0.entry(account.to_string()).or_default();
        if threads.get(thread).is_some_and(|n| n.text == text) {
            return false;
        }
        let subject = subject.to_string();
        threads.insert(
            thread.to_string(),
            Note {
                text,
                subject,
                at_ms,
            },
        );
        true
    }

    /// The notes for a backup, by their accounts' addresses (`accounts`: id and address): an
    /// account has another id on another computer. Only the notes' own words go in, not the
    /// conversations' subjects, as no mail goes in that file.
    pub fn for_backup<'a>(&self, accounts: impl Iterator<Item = (&'a str, &'a str)>) -> Notes {
        let mut by_address = Notes::default();
        for (id, address) in accounts {
            let Some(threads) = self.0.get(id) else {
                continue;
            };
            let bare = |note: &Note| Note {
                subject: String::new(),
                ..note.clone()
            };
            let threads = threads.iter().map(|(thread, n)| (thread.clone(), bare(n)));
            by_address
                .0
                .insert(address.trim().to_lowercase(), threads.collect());
        }
        by_address
    }

    /// A backup's notes as its file has them (`for_backup`), and how many could not be read:
    /// those are left out, never the others with them.
    pub fn in_backup(file: &serde_json::Value) -> (Notes, usize) {
        let mut notes = Notes::default();
        let mut unread = 0;
        let Some(accounts) = file.as_object() else {
            return (notes, 1);
        };
        for (address, threads) in accounts {
            let Some(threads) = threads.as_object() else {
                unread += 1;
                continue;
            };
            for (thread, note) in threads {
                match Note::deserialize(note) {
                    Ok(note) => {
                        let of = notes.0.entry(address.clone()).or_default();
                        of.insert(thread.clone(), note);
                    }
                    Err(_) => unread += 1,
                }
            }
        }
        (notes, unread)
    }

    /// A backup's notes (`for_backup`) by the ids `accounts` have here. Those of an account
    /// that is not here are left out, and each note is no longer than one written here.
    pub fn by_ids<'a>(self, accounts: impl Iterator<Item = (&'a str, &'a str)>) -> Notes {
        let mut from = self.0;
        let mut here = Notes::default();
        for (id, address) in accounts {
            for (thread, note) in from
                .remove(&address.trim().to_lowercase())
                .unwrap_or_default()
            {
                here.set(id, &thread, &note.text, &note.subject, note.at_ms);
            }
        }
        here
    }

    /// Adds `from`'s notes (a backup's): on a conversation with a note in both, the newer
    /// one stays. Whether any changed.
    pub fn merge(&mut self, from: Notes) -> bool {
        let mut changed = false;
        for (account, threads) in from.0 {
            let here = self.0.entry(account).or_default();
            for (thread, note) in threads {
                if here.get(&thread).is_none_or(|was| was.at_ms < note.at_ms) {
                    here.insert(thread, note);
                    changed = true;
                }
            }
        }
        self.0.retain(|_, threads| !threads.is_empty());
        changed
    }

    /// Moves the account's notes on conversations that have another id `now`
    /// (`Provider::threads_now`) to it. Of two that meet on one, both texts are kept, the
    /// newer first. Whether any moved.
    fn moved(&mut self, account: &str, now: &HashMap<String, String>) -> bool {
        let Some(threads) = self.0.get_mut(account) else {
            return false;
        };
        let mut moving: Vec<(String, Note)> = Vec::new();
        for id in threads.keys().cloned().collect::<Vec<_>>() {
            let to = match crate::mail::message_row(&id) {
                Some((thread, message)) => now
                    .get(thread)
                    .map(|to| crate::mail::message_row_id(to, message)),
                None => now.get(&id).cloned(),
            };
            if let Some(to) = to
                && let Some(note) = threads.remove(&id)
            {
                moving.push((to, note));
            }
        }
        // The same whichever order the notes come in.
        moving.sort_by(|a, b| (&a.0, a.1.at_ms, &a.1.text).cmp(&(&b.0, b.1.at_ms, &b.1.text)));
        let changed = !moving.is_empty();
        for (to, mut note) in moving {
            if let Some(there) = threads.remove(&to) {
                let (mut newer, older) = if there.at_ms > note.at_ms {
                    (there, note)
                } else {
                    (note, there)
                };
                if newer.text != older.text {
                    newer.text = format!("{}\n\n{}", newer.text, older.text);
                }
                note = newer;
            }
            threads.insert(to, note);
        }
        changed
    }

    /// The account's notes whose text or subject has every word of `query` (any case),
    /// newest first. All of them for a blank query.
    pub fn search(&self, account: &str, query: &str) -> Vec<(String, Note)> {
        let mut found: Vec<(String, Note)> = self
            .0
            .get(account)
            .into_iter()
            .flatten()
            .filter(|(_, note)| has_words(&format!("{} {}", note.text, note.subject), query))
            .map(|(thread, note)| (thread.clone(), note.clone()))
            .collect();
        found.sort_by(|a, b| b.1.at_ms.cmp(&a.1.at_ms).then_with(|| a.0.cmp(&b.0)));
        found
    }
}

/// A note on one line, as a list row and a search result show it: its lines run on, a dot
/// between them so a list's items stay apart, blank ones left out.
pub fn one_line(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines.join(" · ")
}

/// The links in a note, in order, with where each goes: found as in plain-text email
/// (`rich::from_text`): web and email addresses, and bare domains with a common ending.
pub fn links(text: &str) -> Vec<(std::ops::Range<usize>, String)> {
    crate::rich::from_text(vec![text.to_string()])
        .into_iter()
        .flat_map(|block| block.spans)
        .filter_map(|span| Some((span.range, span.link?)))
        .collect()
}

/// Whether `text` has every word of `words`, in any case.
pub fn has_words(text: &str, words: &str) -> bool {
    let text = text.to_lowercase();
    words
        .split_whitespace()
        .all(|word| text.contains(&word.to_lowercase()))
}

struct Kept {
    store: Option<Arc<Store>>,
    notes: Notes,
}

/// None until read from the store (`load`).
static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

fn kept<T>(f: impl FnOnce(&mut Option<Kept>) -> T) -> T {
    f(&mut KEPT.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Reads the notes from their store, once: whether this call did. Blocking (disk and the
/// keychain): off the main thread. When they cannot be read (the keychain is locked, say)
/// nothing is taken as read, so no note is written over those kept: ask again later.
pub fn load() -> Result<bool> {
    load_for(None)
}

/// `load`, and lets go of the notes of accounts that are not `here` (every account's id): one
/// removed while its notes could not be read left them. `None` when it is not known which
/// accounts are here; that, or no account at all, lets go of none.
pub fn load_for(here: Option<&HashSet<String>>) -> Result<bool> {
    if is_loaded() {
        return Ok(false);
    }
    // Tests keep theirs in memory: they never open the user's stores.
    if cfg!(test) {
        return Ok(keep_in_memory());
    }
    Ok(take(
        Kept::read(Arc::new(Store::open_shared(RECORD)?))?,
        here,
    ))
}

/// Starts without any note kept, and keeps those written in memory only (a test copy, sample
/// mail, screenshots). Whether this call did: not once the notes were read.
pub fn keep_in_memory() -> bool {
    let empty = Kept {
        store: None,
        notes: Notes::default(),
    };
    take(empty, None)
}

/// Whether the notes were read (`load`).
pub fn is_loaded() -> bool {
    kept(|k| k.is_some())
}

fn take(mut read: Kept, here: Option<&HashSet<String>>) -> bool {
    kept(|k| {
        let first = k.is_none();
        if first {
            read.keep_only(here);
            *k = Some(read);
        }
        first
    })
}

impl Kept {
    fn save(&self) {
        if let Some(store) = &self.store {
            store.save_soon(RECORD, self.notes.clone());
        }
    }

    /// Lets go of the notes of accounts that are not `here` (`load_for`).
    fn keep_only(&mut self, here: Option<&HashSet<String>>) {
        let Some(here) = here.filter(|here| !here.is_empty()) else {
            return;
        };
        let before = self.notes.0.len();
        self.notes.0.retain(|account, _| here.contains(account));
        if self.notes.0.len() < before {
            self.save();
        }
    }

    /// The notes in `store`. A record that is there and cannot be read is an error, never
    /// taken for no notes: the next one written would take their place.
    fn read(store: Arc<Store>) -> Result<Self> {
        let notes = match store.load::<Notes>(RECORD) {
            Some(notes) => notes,
            None if store.has_record(RECORD)? => bail!("Your notes could not be read."),
            None => Notes::default(),
        };
        Ok(Self {
            store: Some(store),
            notes,
        })
    }
}

/// Every note, to look up many at once; None before they are read.
pub fn read<T>(f: impl FnOnce(&Notes) -> T) -> Option<T> {
    kept(|k| k.as_ref().map(|k| f(&k.notes)))
}

/// The colour notes have out of the box, as `0xrrggbb`: the yellow of the labels' colours
/// (`label_colors::PALETTE`).
pub const YELLOW: u32 = 0xfad165;

/// The note on a conversation; None before the notes are read.
pub fn get(account: &str, thread: &str) -> Option<Note> {
    kept(|k| k.as_ref()?.notes.get(account, thread).cloned())
}

/// Writes (or, blank, removes) the note on a conversation and keeps it. Whether it changed:
/// never before the notes are read.
pub fn set(account: &str, thread: &str, text: &str, subject: &str) -> bool {
    let at_ms = chrono::Utc::now().timestamp_millis();
    change(|notes| notes.set(account, thread, text, subject, at_ms))
}

/// Moves the notes on conversations of `account` that `client` knows by another id now to
/// it, so they stay on their rows. After each look at the account. Whether any moved; never
/// before the notes are read. Not the network.
pub fn follow(client: &crate::mail::Client, account: &str) -> bool {
    let ids: Vec<String> = read(|notes| {
        let threads = notes.0.get(account).into_iter().flat_map(HashMap::keys);
        threads
            .map(|id| crate::mail::thread_of_row(id).to_string())
            .collect()
    })
    .unwrap_or_default();
    if ids.is_empty() {
        return false;
    }
    let now = client.threads_now(&ids);
    !now.is_empty() && change(|notes| notes.moved(account, &now))
}

/// A backup's notes, added to these (`Notes::merge`). Whether any changed.
pub fn restore(from: Notes) -> bool {
    change(|notes| notes.merge(from))
}

/// Changes the notes with `f` and, if it did, keeps them.
fn change(f: impl FnOnce(&mut Notes) -> bool) -> bool {
    change_in(&KEPT, f)
}

fn change_in(slot: &Mutex<Option<Kept>>, f: impl FnOnce(&mut Notes) -> bool) -> bool {
    let mut kept = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(kept) = kept.as_mut() else {
        return false;
    };
    let changed = f(&mut kept.notes);
    if changed {
        // Handed over while they are held: of two changes at once, the later is saved last.
        kept.save();
    }
    changed
}

/// The account's notes matching `query` (`Notes::search`).
pub fn search(account: &str, query: &str) -> Vec<(String, Note)> {
    kept(|k| {
        k.as_ref()
            .map(|k| k.notes.search(account, query))
            .unwrap_or_default()
    })
}

/// The search word for conversations with a note.
pub const HAS_NOTE: &str = "has:note";

/// What a search asks of the notes: `has:note` alone or with words (only conversations
/// with a note, whose note or subject has the words), plain words (also conversations whose
/// note has them, besides what the server finds), or nothing (a search with other search
/// words, which notes can't answer). `in:` words don't count: a note is in no folder.
#[derive(Debug, PartialEq)]
pub enum Asks {
    Only(String),
    Also(String),
    Nothing,
}

impl Asks {
    pub fn of(query: &str) -> Asks {
        let mut only = false;
        let mut words = Vec::new();
        for word in query.split_whitespace() {
            if word.eq_ignore_ascii_case(HAS_NOTE) {
                only = true;
            } else if !word.to_ascii_lowercase().starts_with("in:") {
                words.push(word);
            }
        }
        let other = |w: &&str| w.contains(':') || w.starts_with(['-', '"', '(']);
        let plain = words.iter().filter(|w| !other(w)).copied();
        let plain = plain.collect::<Vec<_>>().join(" ");
        if only {
            Asks::Only(plain)
        } else if plain.is_empty() || words.iter().any(other) {
            Asks::Nothing
        } else {
            Asks::Also(plain)
        }
    }

    /// The words of the search the notes are searched for.
    pub fn words(&self) -> Option<&str> {
        match self {
            Asks::Only(words) | Asks::Also(words) => Some(words),
            Asks::Nothing => None,
        }
    }
}

/// The conversations of `account` a search finds by their notes (`Asks`), newest note
/// first; none when they cannot be read. Blocking: reads them from the account.
pub fn found(
    client: &crate::mail::Client,
    account: &str,
    asks: &Asks,
) -> Vec<crate::mail::Summary> {
    find(client, account, asks).unwrap_or_default()
}

/// The same, for who needs to know why it did not work (a search for the notes alone).
pub fn find(
    client: &crate::mail::Client,
    account: &str,
    asks: &Asks,
) -> Result<Vec<crate::mail::Summary>> {
    let Some(words) = asks.words() else {
        return Ok(Vec::new());
    };
    let ids: Vec<String> = search(account, words)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = crate::mail::rows_of(client, &ids, false)?;
    Ok(rows.into_iter().flatten().collect())
}

/// A search's results with those found by notes (`found`) among them, newest first.
pub fn add_found(threads: &mut Vec<crate::mail::Summary>, found: Vec<crate::mail::Summary>) {
    if found.is_empty() {
        return;
    }
    for summary in found {
        if !threads.iter().any(|t| t.id == summary.id) {
            threads.push(summary);
        }
    }
    threads.sort_by_key(|t| std::cmp::Reverse(t.timestamp_ms));
}

/// Lets go of a removed account's notes.
pub fn forget_account(account: &str) {
    change(|notes| notes.0.remove(account).is_some());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_store() -> (Arc<Store>, Kept) {
        let (store, release) = Store::temp_held();
        drop(release);
        let kept = Kept {
            store: Some(store.clone()),
            notes: Notes::default(),
        };
        (store, kept)
    }

    #[test]
    fn notes_follow_their_conversations_and_two_that_meet_are_both_kept() {
        let mut notes = Notes::default();
        let row = crate::mail::message_row_id("b", "m");
        notes.set("one", "a", "First", "A", 1);
        notes.set("one", "b", "Second", "B", 2);
        notes.set("one", &row, "On a message", "B", 3);
        notes.set("one", "z", "Elsewhere", "Z", 4);
        notes.set("two", "b", "Another account's", "B", 5);
        let now = HashMap::from(["a", "b"].map(|id| (id.to_string(), "g".to_string())));
        assert!(notes.moved("one", &now));
        assert_eq!(notes.get("one", "g").unwrap().text, "Second\n\nFirst");
        let row = crate::mail::message_row_id("g", "m");
        assert_eq!(notes.get("one", &row).unwrap().text, "On a message");
        assert!(notes.get("one", "a").is_none() && notes.get("one", "b").is_none());
        assert_eq!(notes.get("one", "z").unwrap().text, "Elsewhere");
        assert_eq!(notes.get("two", "b").unwrap().text, "Another account's");
        assert!(!notes.moved("one", &now), "once");
    }

    fn on_disk(store: &Arc<Store>) -> Notes {
        let soon = std::time::Instant::now() + std::time::Duration::from_secs(10);
        assert!(crate::store::flush_store(store, soon));
        Store::temp_like(store).load(RECORD).unwrap_or_default()
    }

    #[test]
    fn of_notes_written_at_once_none_is_lost_on_disk() {
        for _ in 0..50 {
            let (store, kept) = in_store();
            let slot = Mutex::new(Some(kept));
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|scope| {
                for n in 0..4 {
                    let (slot, start) = (&slot, &start);
                    scope.spawn(move || {
                        start.wait();
                        for thread in 0..10 {
                            let thread = format!("{n}-{thread}");
                            assert!(change_in(slot, |notes| notes.set("a", &thread, "x", "", 1)));
                        }
                    });
                }
            });
            let slot = slot.into_inner().unwrap().unwrap();
            assert_eq!(slot.notes.search("a", "").len(), 40);
            assert_eq!(on_disk(&store), slot.notes);
        }
    }

    #[test]
    fn a_removed_accounts_notes_go_once_they_are_read_and_never_on_a_guess() {
        let (store, mut kept) = in_store();
        kept.notes.set("here", "t", "stays", "", 1);
        kept.notes.set("gone", "t", "goes", "", 1);
        let both = kept.notes.clone();
        kept.save();
        // Which accounts are here is not known, or none was read.
        kept.keep_only(None);
        kept.keep_only(Some(&HashSet::new()));
        assert_eq!(kept.notes, both);
        assert_eq!(on_disk(&store), both);
        kept.keep_only(Some(&HashSet::from(["here".to_string()])));
        let left = on_disk(&store);
        assert!(left.get("here", "t").is_some() && left.get("gone", "t").is_none());
    }

    #[test]
    fn an_unreadable_note_in_a_backup_is_left_out_alone() {
        let good = serde_json::json!({ "text": "Kept", "subject": "", "at_ms": 5 });
        let (notes, unread) = Notes::in_backup(&serde_json::json!({
            "ana@x.example": { "t1": good, "t2": { "text": 3 }, "t3": good },
            "ben@x.example": [],
        }));
        assert_eq!(unread, 2);
        assert_eq!(notes.search("ana@x.example", "").len(), 2);
        assert_eq!(Notes::in_backup(&serde_json::json!("no")).1, 1);
        assert_eq!(
            Notes::in_backup(&serde_json::json!({})),
            (Notes::default(), 0)
        );
    }

    #[test]
    fn a_notes_links_are_found_as_in_mail() {
        let text = "See https://x.example/a, www.fedex.com/track, acme.com/order or mail \
                    (sam@acme.com). Not report.pdf, v0.1.82 or @handle.";
        let links: Vec<(&str, String)> = links(text)
            .into_iter()
            .map(|(range, link)| (&text[range], link))
            .collect();
        assert_eq!(
            links,
            [
                ("https://x.example/a", "https://x.example/a".to_string()),
                (
                    "www.fedex.com/track",
                    "https://www.fedex.com/track".to_string()
                ),
                ("acme.com/order", "https://acme.com/order".to_string()),
                ("sam@acme.com", "mailto:sam@acme.com".to_string()),
            ]
        );
    }

    #[test]
    fn a_note_on_one_line_runs_its_lines_on() {
        assert_eq!(
            one_line("A test.\nA checklist:\n\n1. Task 1\n"),
            "A test. · A checklist: · 1. Task 1"
        );
    }

    #[test]
    fn a_search_asks_the_notes_for_its_plain_words() {
        assert_eq!(Asks::of("has:note"), Asks::Only(String::new()));
        assert_eq!(
            Asks::of("Airport HAS:NOTE in:anywhere"),
            Asks::Only("Airport".into())
        );
        assert_eq!(
            Asks::of("airport in:anywhere"),
            Asks::Also("airport".into())
        );
        // Words a note can't answer: the server's alone.
        assert_eq!(Asks::of("from:ana airport"), Asks::Nothing);
        assert_eq!(Asks::of("-airport"), Asks::Nothing);
        assert_eq!(Asks::of("in:inbox"), Asks::Nothing);
        assert_eq!(Asks::of("has:note from:ana"), Asks::Only(String::new()));
    }

    #[test]
    fn a_backups_notes_are_added_and_the_newer_of_two_stays() {
        let mut here = Notes::default();
        here.set("a", "t1", "kept: newer here", "", 5);
        here.set("a", "t2", "older here", "", 1);
        let mut file = Notes::default();
        file.set("a", "t1", "older in the file", "", 2);
        file.set("a", "t2", "newer in the file", "", 3);
        file.set("b", "t3", "only in the file", "", 4);
        assert!(here.merge(file.clone()));
        assert_eq!(here.get("a", "t1").unwrap().text, "kept: newer here");
        assert_eq!(here.get("a", "t2").unwrap().text, "newer in the file");
        assert_eq!(here.get("b", "t3").unwrap().text, "only in the file");
        assert!(!here.merge(file), "nothing new the second time");
    }

    #[test]
    fn a_backups_notes_follow_their_address_to_another_computer() {
        let mut here = Notes::default();
        here.set("id-1", "t1", "Call back", "A subject", 5);
        here.set("gone", "t2", "Of an account not here", "", 5);
        let file = here.for_backup([("id-1", "Ana@Example.com")].into_iter());
        let written = serde_json::to_string(&file).unwrap();
        assert!(written.contains("Call back"));
        assert!(!written.contains("A subject"), "no mail in the file");
        assert!(!written.contains("not here"));

        // There the account has another id, and another account is there too.
        let accounts = [("x", "bo@example.com"), ("y", "ana@example.com ")];
        let there = file.clone().by_ids(accounts.into_iter());
        assert_eq!(there.get("y", "t1").unwrap().text, "Call back");
        assert_eq!(there.get("y", "t1").unwrap().at_ms, 5);
        assert!(there.0.len() == 1);
        // Imported where it was made, nothing changes: the subject is still known.
        let again = file.by_ids([("id-1", "ana@example.com")].into_iter());
        assert!(!here.merge(again));
        assert_eq!(here.get("id-1", "t1").unwrap().subject, "A subject");

        // A file made by hand can't bring one longer than a note is.
        let long = "x".repeat(MOST_CHARS + 10);
        let note = Note {
            text: long,
            subject: String::new(),
            at_ms: 1,
        };
        let threads = HashMap::from([("t1".to_string(), note)]);
        let file = Notes(HashMap::from([("ana@example.com".to_string(), threads)]));
        let there = file.by_ids([("y", "ana@example.com")].into_iter());
        assert_eq!(there.get("y", "t1").unwrap().text.len(), MOST_CHARS);
    }

    #[test]
    fn a_note_is_one_per_conversation_and_blank_removes_it() {
        let mut notes = Notes::default();
        assert!(notes.set("a1", "t1", "  Call back Friday ", "Quote", 1));
        assert_eq!(notes.get("a1", "t1").unwrap().text, "Call back Friday");
        assert!(!notes.set("a1", "t1", "Call back Friday", "Quote", 2));
        assert!(notes.set("a1", "t1", "Call back Monday", "Quote", 3));
        assert_eq!(notes.get("a1", "t1").unwrap().at_ms, 3);
        assert!(notes.get("a2", "t1").is_none());
        assert!(notes.set("a1", "t1", "   ", "Quote", 4));
        assert_eq!(notes, Notes::default());
        assert!(!notes.set("a1", "t1", "", "Quote", 5));
    }

    #[test]
    fn a_long_note_is_cut() {
        let mut notes = Notes::default();
        notes.set("a1", "t1", &"x".repeat(MOST_CHARS + 10), "", 1);
        assert_eq!(
            notes.get("a1", "t1").unwrap().text.chars().count(),
            MOST_CHARS
        );
    }

    #[test]
    fn search_finds_every_word_in_the_note_or_subject_newest_first() {
        let mut notes = Notes::default();
        notes.set("a1", "t1", "Pay the deposit", "Barn door", 1);
        notes.set("a1", "t2", "Ask about the deposit", "Roof repair", 2);
        notes.set("a2", "t3", "Deposit", "Other account", 3);
        let ids = |q: &str| -> Vec<String> {
            notes.search("a1", q).into_iter().map(|(t, _)| t).collect()
        };
        assert_eq!(ids("deposit"), ["t2", "t1"]);
        assert_eq!(ids("DEPOSIT barn"), ["t1"]);
        assert_eq!(ids(""), ["t2", "t1"]);
        assert!(ids("invoice").is_empty());
    }

    #[test]
    fn the_notes_are_kept_as_the_desktop_app_wrote_them() {
        let store = Arc::new(Store::temp());
        assert_eq!(Kept::read(store.clone()).unwrap().notes, Notes::default());
        // The record as desktop's versions before the engine kept notes wrote it.
        let written = r#"{"a1":{"t1":{"text":"Call back","subject":"Quote","at_ms":5}}}"#;
        let json: serde_json::Value = serde_json::from_str(written).unwrap();
        store.save(RECORD, &json).unwrap();
        let read = Kept::read(store).unwrap().notes;
        assert_eq!(read.get("a1", "t1").unwrap().text, "Call back");
        assert_eq!(serde_json::to_string(&read).unwrap(), written);
    }

    #[test]
    fn notes_that_cannot_be_read_are_never_taken_for_none() {
        let store = Arc::new(Store::temp());
        store.save(RECORD, &"not the notes").unwrap();
        assert!(Kept::read(store).is_err());
    }

    #[test]
    fn a_search_finds_conversations_and_single_messages_by_their_notes() {
        use crate::testing::Fake;
        keep_in_memory();
        let account = "notes-found";
        let fake = Fake::new("notes@example.com");
        fake.add(Fake::thread("n1", &["INBOX"], 1));
        fake.add(Fake::thread("n2", &["INBOX"], 2));
        assert!(set(account, "n1", "Call the bank", "Loan"));
        assert!(set(account, "gone", "Call again", ""));
        let ids = |query: &str| -> Vec<String> {
            let found = found(&*fake, account, &Asks::of(query));
            found.into_iter().map(|row| row.id).collect()
        };
        assert_eq!(ids("has:note"), ["n1"], "one that is gone is left out");
        assert_eq!(ids("bank"), ["n1"]);
        assert!(ids("from:ana bank").is_empty());
        let mut rows = vec![Fake::thread("n2", &["INBOX"], 2)];
        add_found(&mut rows, find(&*fake, account, &Asks::of("bank")).unwrap());
        assert_eq!(
            rows.iter().map(|r| &r.id[..]).collect::<Vec<_>>(),
            ["n2", "n1"]
        );
        forget_account(account);
        assert!(get(account, "n1").is_none());
    }
}
