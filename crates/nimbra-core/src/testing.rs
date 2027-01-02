//! A mail server in memory, for tests here and in the apps (`test-support`): threads with
//! labels, a scripted change feed, and a record of what was asked of it. Nothing leaves the
//! process.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

use crate::mail::{
    Busy, Change, Changes, Draft, DraftGone, HistoryExpired, Label, Message, Offline, Outgoing,
    Person, Provider, RateLimited, SavedDraft, SearchCount, SignedOut, Summary, View,
};
use crate::store::Store;

mod keychain;
pub use keychain::keychain_in_memory;
mod login;
pub use login::LoginServer;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The change feed point that is too old (`HistoryExpired`).
pub const EXPIRED: &str = "expired";

/// Holds what comes to it (a request of a fake server's) until the test opens it: the test
/// then knows where the work is, without waiting for a time.
#[derive(Default)]
pub struct Gate {
    /// How many came, and whether it is open.
    state: Mutex<(usize, bool)>,
    moved: Condvar,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Comes to the gate, and goes on once it is open (or after a minute, so a test that
    /// failed leaves nothing waiting for good).
    pub fn pass(&self) {
        let mut state = locked(&self.state);
        state.0 += 1;
        self.moved.notify_all();
        let _open = self
            .moved
            .wait_timeout_while(state, Duration::from_secs(60), |(_, open)| !*open)
            .unwrap_or_else(PoisonError::into_inner);
    }

    /// Waits until `count` came. Panics when they do not within half a minute.
    #[track_caller]
    pub fn wait_for(&self, count: usize) {
        let state = locked(&self.state);
        let (state, _) = self
            .moved
            .wait_timeout_while(state, Duration::from_secs(30), |(came, _)| *came < count)
            .unwrap_or_else(PoisonError::into_inner);
        assert!(state.0 >= count, "only {} of {count} came", state.0);
    }

    pub fn open(&self) {
        locked(&self.state).1 = true;
        self.moved.notify_all();
    }
}

/// Why reading one thread fails (`Fake::fail_thread`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Offline,
    RateLimited,
    Busy,
    SignedOut,
    /// The server has no such thread any more.
    Gone,
    /// The thread's folder was numbered anew meanwhile.
    Renumbered,
    /// It is more than the engine reads (`mail::TooLarge`).
    TooLarge,
}

impl Failure {
    fn error(self) -> anyhow::Error {
        match self {
            Failure::Offline => Offline.into(),
            Failure::RateLimited => RateLimited.into(),
            Failure::Busy => Busy.into(),
            Failure::SignedOut => SignedOut {
                account: String::new(),
            }
            .into(),
            Failure::Gone => crate::mail::Answered::gone("no such thread").into(),
            Failure::Renumbered => crate::mail::Renumbered::gone("no such thread"),
            Failure::TooLarge => crate::mail::TooLarge.into(),
        }
    }
}

/// A message put into a `Fake` from elsewhere (`Provider::import_message`).
#[derive(Clone, Debug, PartialEq)]
pub struct Imported {
    /// Its row id here, as `import_message` answered.
    pub row: String,
    /// The label it was put under.
    pub label: String,
    /// The whole message.
    pub raw: Vec<u8>,
    /// What it kept of where it was.
    pub state: crate::mail::Carried,
}

/// A provider in memory.
pub struct Fake {
    pub email: String,
    /// Every thread, as rows.
    pub threads: Mutex<Vec<Summary>>,
    /// Every message added with `add_message`, as its own row (`mail::message_row_id`):
    /// their threads' rows are made from them. None: the fake lists only threads.
    pub messages: Mutex<Vec<Summary>>,
    /// What the change feed says next, whatever point it is read from (but `EXPIRED`).
    pub changes: Mutex<Changes>,
    /// The feed's point now.
    pub latest: Mutex<String>,
    /// Labels.
    pub labels: Mutex<Vec<Label>>,
    /// Every change asked for, in order.
    pub asked: Mutex<Vec<(String, String)>>,
    /// What `download` gives for a message's key; `b"file"` for the others.
    pub originals: Mutex<HashMap<String, Vec<u8>>>,
    /// Every message put here from elsewhere (`import_message`), in order.
    pub imported: Mutex<Vec<Imported>>,
    /// What `carried` says of a message, by its key; nothing for the others.
    pub carried: Mutex<HashMap<String, crate::mail::Carried>>,
    /// `import_message` fails as the server refusing it.
    pub refuses_import: AtomicBool,
    /// Messages sent.
    pub sent: Mutex<Vec<Outgoing>>,
    /// Drafts by id.
    pub drafts: Mutex<HashMap<String, Outgoing>>,
    /// The thread each draft is in now, by draft id. As on Gmail, a save puts a draft that
    /// is not a reply in a new thread.
    pub draft_threads: Mutex<HashMap<String, String>>,
    /// Everything fails as offline.
    pub offline: AtomicBool,
    /// How many requests it was sent, those that failed too.
    pub requests: AtomicU64,
    /// Searches fail (`Busy`) while the rest is answered.
    pub searches_fail: AtomicBool,
    /// When the change feed was read, each time, whether or not it was answered.
    pub feed_read: Mutex<Vec<Instant>>,
    /// Reading the change feed fails so while the rest is answered.
    pub feed_fails: Mutex<Option<Failure>>,
    /// What the change feed says from a point, once, in place of `changes`.
    pub changes_since: Mutex<HashMap<String, Changes>>,
    /// Reading a thread's row fails (`Busy`) while the rest is answered.
    pub summaries_fail: AtomicBool,
    /// Reading a thread's row fails (`Busy`) once this many more were read.
    pub summaries_left: AtomicUsize,
    /// Every thread whose row was read, in order.
    pub summaries_read: Mutex<Vec<String>>,
    /// Everything fails as the server saying to slow down (`RateLimited`).
    pub rate_limited: AtomicBool,
    /// Bytes "downloaded" (`Provider::downloaded`): a thousand for each thread read.
    pub downloaded: AtomicU64,
    /// Changes to these threads fail as offline while the server answers the rest (a
    /// server that drops the connection on one request).
    pub unreachable_threads: Mutex<Vec<String>>,
    /// Changes to these threads are refused (the server says no) while it answers the rest.
    pub refused_threads: Mutex<Vec<String>>,
    /// These labels were deleted: listing one is refused, as Gmail does (400).
    pub gone_labels: Mutex<Vec<String>>,
    /// These threads come with no messages, as an IMAP server answers a thread it no
    /// longer has.
    pub empty_threads: Mutex<Vec<String>>,
    /// Sending fails as offline while the server answers the rest (its SMTP server, say).
    pub sending_unreachable: AtomicBool,
    /// The server accepts submissions but filing in Sent cannot be confirmed.
    pub sent_copy_missing: AtomicBool,
    /// Copies kept on the device for a later filing (`retry_sent_copies`): one for each
    /// message sent while `sent_copy_missing`.
    pub kept_copies: AtomicUsize,
    /// The server takes what is sent, but its answer never comes (`MayHaveArrived`).
    pub send_answer_lost: AtomicBool,
    /// Changes and sending fail as `Busy` (the server had no room for them) while the
    /// server answers the rest.
    pub busy: AtomicBool,
    /// Done is the Archive folder alone, as on an IMAP server that keeps mail in folders
    /// (`Provider::done_label`).
    pub done_is_archive: AtomicBool,
    /// Done is this label alone, as on Gmail with one chosen for Archive
    /// (`Provider::done_label`).
    pub done_label: Mutex<Option<String>>,
    /// The server refuses every message sent (`550`) while it answers the rest.
    pub refuses_sending: AtomicBool,
    /// The server refuses every save of a draft while it answers the rest.
    pub refuses_saving: AtomicBool,
    /// Each save of a draft makes another, in place of the one before, as on IMAP and JMAP.
    pub new_draft_each_save: AtomicBool,
    /// Runs as a draft is saved, before the server has it.
    pub on_save: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Called as a message is imported: what happens elsewhere meanwhile.
    pub on_import: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Messages that moved to another folder, as on IMAP: their id (`add_message`) and the
    /// key each has now. Their row ids stay.
    pub moved_keys: Mutex<HashMap<String, String>>,
    /// `wait_for_change` says there was one.
    pub changed: AtomicBool,
    /// How many times `counts` was asked.
    pub counts_asked: AtomicU64,
    /// It keeps tags (`Provider::keeps_tags`), as an IMAP server with keywords does. Off
    /// unless a test turns it on.
    pub keeps_tags: AtomicBool,
    /// It keeps them on this device alone (`Provider::tags_only_here`), as on Exchange.
    pub tags_only_here: AtomicBool,
    /// The names `create_tag` was asked for, in order (refused ones too).
    pub tags_asked: Mutex<Vec<String>>,
    /// How many times `message_rows` was asked.
    pub message_rows_asked: AtomicU64,
    /// `message_rows` fails (the server had no room for it) while the rest is answered.
    pub message_rows_fail: AtomicBool,
    /// Each message listed costs a request of its own, as on Gmail
    /// (`lists_messages_cheaply` false).
    pub messages_cost: AtomicBool,
    /// The rows the background fill lists in a step (`Provider::fill_page`).
    pub fill_page: AtomicUsize,
    /// Whether the account's inbox is sorted, as it was last told (`Provider::sort_inbox`).
    pub sorts: AtomicBool,
    /// The senders put in a category, in order (`Provider::choose_category`).
    pub chosen: Mutex<Vec<(String, Option<crate::sorting::Category>)>>,
    /// The files of each thread's message, by thread id (none unless a test adds them).
    pub files: Mutex<HashMap<String, Vec<crate::mail::Attachment>>>,
    /// How many threads a step of the background fill reads (`Provider::fill_threads`).
    pub fill_threads: AtomicUsize,
    /// `Provider::threads` answers for every thread asked for, as IMAP and JMAP do, rather
    /// than stop at the first that fails, as Gmail's API does.
    pub answers_every_thread: AtomicBool,
    /// Threads whose reading fails, and how many times more (`fail_thread`).
    failing: Mutex<HashMap<String, (Failure, usize)>>,
    /// Threads whose reading waits at a gate (`gate_thread`).
    gates: Mutex<HashMap<String, Arc<Gate>>>,
    /// Every thread read, or tried, and when, in order (`threads_read`).
    read: Mutex<Vec<(String, Instant)>>,
    clock: crate::listing::CountClock,
    serial: AtomicU64,
}

impl Fake {
    fn filing_result(&self) -> crate::mail::SentCopy {
        if self.sent_copy_missing.load(Ordering::SeqCst) {
            self.kept_copies.fetch_add(1, Ordering::SeqCst);
            crate::mail::SentCopy::SavedLocally
        } else {
            crate::mail::SentCopy::ProviderManaged
        }
    }

    pub fn new(email: &str) -> Arc<Self> {
        Arc::new(Fake {
            email: email.to_string(),
            threads: Mutex::new(Vec::new()),
            messages: Mutex::new(Vec::new()),
            changes: Mutex::new(Changes::default()),
            latest: Mutex::new("1".into()),
            labels: Mutex::new(Vec::new()),
            asked: Mutex::new(Vec::new()),
            originals: Mutex::new(HashMap::new()),
            imported: Mutex::new(Vec::new()),
            carried: Mutex::new(HashMap::new()),
            refuses_import: AtomicBool::new(false),
            sent: Mutex::new(Vec::new()),
            drafts: Mutex::new(HashMap::new()),
            draft_threads: Mutex::new(HashMap::new()),
            offline: AtomicBool::new(false),
            requests: AtomicU64::new(0),
            searches_fail: AtomicBool::new(false),
            feed_read: Mutex::new(Vec::new()),
            feed_fails: Mutex::new(None),
            changes_since: Mutex::new(HashMap::new()),
            summaries_fail: AtomicBool::new(false),
            summaries_left: AtomicUsize::new(usize::MAX),
            summaries_read: Mutex::new(Vec::new()),
            rate_limited: AtomicBool::new(false),
            downloaded: AtomicU64::new(0),
            refuses_sending: AtomicBool::new(false),
            refuses_saving: AtomicBool::new(false),
            new_draft_each_save: AtomicBool::new(false),
            on_save: Mutex::new(None),
            on_import: Mutex::new(None),
            moved_keys: Mutex::new(HashMap::new()),
            unreachable_threads: Mutex::new(Vec::new()),
            refused_threads: Mutex::new(Vec::new()),
            gone_labels: Mutex::new(Vec::new()),
            empty_threads: Mutex::new(Vec::new()),
            sending_unreachable: AtomicBool::new(false),
            sent_copy_missing: AtomicBool::new(false),
            kept_copies: AtomicUsize::new(0),
            send_answer_lost: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            done_is_archive: AtomicBool::new(false),
            done_label: Mutex::new(None),
            changed: AtomicBool::new(false),
            counts_asked: AtomicU64::new(0),
            keeps_tags: AtomicBool::new(false),
            tags_only_here: AtomicBool::new(false),
            tags_asked: Mutex::new(Vec::new()),
            message_rows_asked: AtomicU64::new(0),
            message_rows_fail: AtomicBool::new(false),
            messages_cost: AtomicBool::new(false),
            fill_page: AtomicUsize::new(50),
            sorts: AtomicBool::new(false),
            chosen: Mutex::new(Vec::new()),
            files: Mutex::new(HashMap::new()),
            fill_threads: AtomicUsize::new(10),
            answers_every_thread: AtomicBool::new(false),
            failing: Mutex::new(HashMap::new()),
            gates: Mutex::new(HashMap::new()),
            read: Mutex::new(Vec::new()),
            clock: crate::listing::CountClock::default(),
            serial: AtomicU64::new(0),
        })
    }

    /// A thread row with these labels, from `sender`, at `at`.
    pub fn thread(id: &str, labels: &[&str], at: i64) -> Summary {
        Summary {
            id: id.into(),
            sender: format!("Sender {id}"),
            sender_address: format!("{id}@example.com"),
            brand_domain: None,
            authenticity: Default::default(),
            proof: Default::default(),
            subject: format!("Subject {id}"),
            snippet: format!("Snippet {id}"),
            timestamp_ms: at,
            received_ms: None,
            arrived_ms: None,
            message_count: 1,
            unread: labels.contains(&"UNREAD"),
            starred: labels.contains(&"STARRED"),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            message_labels: vec![labels.iter().map(|l| l.to_string()).collect()],
            senders: vec![format!("{id}@example.com")],
            message_ids: Vec::new(),
            has_attachments: None,
            has_invite: None,
            urgent: false,
            people: Vec::new(),
            shapes: Vec::new(),
        }
    }

    /// Adds message `message` to thread `thread` (made when new), with these labels, at
    /// `at`: listed on its own by `messages_page`, and in its thread's row, which is made
    /// again from its messages (`regroup`). From then on the fake lists messages too.
    pub fn add_message(&self, thread: &str, message: &str, labels: &[&str], at: i64) {
        let id = crate::mail::message_row_id(thread, message);
        let mut row = Fake::thread(&id, labels, at);
        row.sender = format!("Sender {message}");
        row.sender_address = format!("{message}@example.com");
        row.subject = format!("Subject {thread}");
        row.snippet = format!("Snippet {message}");
        row.senders = vec![row.sender_address.clone()];
        {
            let mut messages = locked(&self.messages);
            messages.retain(|m| m.id != id);
            messages.push(row);
        }
        self.regroup(thread);
    }

    /// A thread's messages, oldest first.
    pub fn messages_of(&self, thread: &str) -> Vec<Summary> {
        let mut found: Vec<Summary> = locked(&self.messages)
            .iter()
            .filter(|m| crate::mail::message_row(&m.id).is_some_and(|(t, _)| t == thread))
            .cloned()
            .collect();
        found.sort_by_key(|m| m.timestamp_ms);
        found
    }

    /// Makes a thread's row again from its messages (`add_message`); takes it out when it
    /// has none left. A thread with no messages added is left as it is.
    fn regroup(&self, thread: &str) {
        let messages = self.messages_of(thread);
        let mut threads = locked(&self.threads);
        threads.retain(|t| t.id != thread);
        let Some(latest) = messages.last() else {
            return;
        };
        let mut row = Fake::thread(thread, &[], latest.timestamp_ms);
        row.sender = latest.sender.clone();
        row.sender_address = latest.sender_address.clone();
        row.snippet = latest.snippet.clone();
        row.message_count = messages.len();
        row.message_labels = messages.iter().map(|m| m.labels.clone()).collect();
        row.labels = Vec::new();
        for label in row.message_labels.iter().flatten() {
            if !row.labels.contains(label) {
                row.labels.push(label.clone());
            }
        }
        row.unread = row.labels.iter().any(|l| l == "UNREAD");
        row.starred = row.labels.iter().any(|l| l == "STARRED");
        row.senders = messages.iter().flat_map(|m| m.senders.clone()).collect();
        row.received_ms = messages
            .iter()
            .filter(|m| crate::mail::came_in(&m.labels))
            .map(|m| m.timestamp_ms)
            .max();
        row.arrived_ms = messages.iter().filter_map(|m| m.arrived_ms).max();
        row.people = messages.iter().flat_map(|m| m.people.clone()).collect();
        threads.push(row);
    }

    pub fn add(&self, summary: Summary) {
        let mut threads = locked(&self.threads);
        threads.retain(|t| t.id != summary.id);
        threads.push(summary);
    }

    /// The next `times` this thread's messages are read, it fails so; the others are read.
    pub fn fail_thread(&self, id: &str, failure: Failure, times: usize) {
        locked(&self.failing).insert(id.to_string(), (failure, times));
    }

    /// Reading this thread's messages waits at the gate given, before it is answered.
    pub fn gate_thread(&self, id: &str) -> Arc<Gate> {
        let gate = Gate::new();
        locked(&self.gates).insert(id.to_string(), gate.clone());
        gate
    }

    /// Every thread whose messages were asked for, and when, in order: those that failed
    /// or wait at a gate too.
    pub fn threads_read(&self) -> Vec<(String, Instant)> {
        locked(&self.read).clone()
    }

    /// What `gate_thread` and `fail_thread` do to a thread being read.
    fn reading(&self, id: &str) -> Result<()> {
        locked(&self.read).push((id.to_string(), Instant::now()));
        let gate = locked(&self.gates).get(id).cloned();
        if let Some(gate) = gate {
            gate.pass();
        }
        match locked(&self.failing).get_mut(id) {
            Some((failure, times)) if *times > 0 => {
                *times -= 1;
                Err(failure.error())
            }
            _ => Ok(()),
        }
    }

    pub fn labels_of(&self, id: &str) -> Vec<String> {
        locked(&self.threads)
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.labels.clone())
            .unwrap_or_default()
    }

    /// The changes asked for, as `(thread, what)`.
    pub fn asked(&self) -> Vec<(String, String)> {
        locked(&self.asked).clone()
    }

    /// After a message was taken: fails as an answer that never came, when it is to.
    fn answered(&self) -> Result<()> {
        if self.send_answer_lost.load(Ordering::SeqCst) {
            return Err(anyhow!(Offline).context(crate::mail::MayHaveArrived));
        }
        Ok(())
    }

    /// Refused before anything is sent, as sealing it is (`protection::seal`).
    fn sealed(&self, outgoing: &Outgoing) -> Result<()> {
        if self.refuses_sending.load(Ordering::SeqCst) {
            anyhow::bail!("550 no such mailbox");
        }
        match outgoing.hidden_apart()? {
            Some(_) => Err(crate::protection::ShowsBcc.into()),
            None => Ok(()),
        }
    }

    fn online(&self) -> Result<()> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        if self.offline.load(Ordering::SeqCst) {
            return Err(Offline.into());
        }
        if self.rate_limited.load(Ordering::SeqCst) {
            return Err(RateLimited.into());
        }
        Ok(())
    }

    fn edit(&self, id: &str, add: &[&str], remove: &[&str]) -> Result<()> {
        // A message row is that message alone; a thread made of messages, each of them.
        let thread = crate::mail::thread_of_row(id);
        let messages: Vec<String> = match crate::mail::message_row(id) {
            Some(_) => vec![id.to_string()],
            None => self.messages_of(id).into_iter().map(|m| m.id).collect(),
        };
        if !messages.is_empty() || crate::mail::message_row(id).is_some() {
            {
                let mut all = locked(&self.messages);
                let mut found = false;
                for message in all.iter_mut().filter(|m| messages.contains(&m.id)) {
                    found = true;
                    relabelled(message, add, remove);
                }
                if !found {
                    return Err(anyhow!("Gmail error 404: no such message"));
                }
            }
            self.regroup(thread);
            return Ok(());
        }
        let mut threads = locked(&self.threads);
        let thread = threads
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow!("Gmail error 404: no such thread"))?;
        relabelled(thread, add, remove);
        Ok(())
    }

    /// Whether a search finds a row: its subject has the words as typed, or it is one of
    /// people (`from:` or `to:`, with `before:` and `in:sent`) that one of its messages
    /// matches whole. As on an IMAP server, part of an address is enough, and `before:`
    /// goes by when the message came in.
    fn finds(&self, thread: &Summary, words: &str) -> bool {
        use crate::query::{Place, Query, What, midnight};
        if thread.subject.contains(words) {
            return true;
        }
        let Ok(query) = Query::parse(words) else {
            return false;
        };
        let terms: Vec<&What> = query
            .groups
            .iter()
            .flat_map(|group| &group.0)
            .map(|term| &term.what)
            .collect();
        if !terms
            .iter()
            .any(|what| matches!(what, What::From(_) | What::To(_)))
        {
            return false;
        }
        let messages = self.messages_of(&thread.id);
        let messages = if messages.is_empty() {
            std::slice::from_ref(thread)
        } else {
            &messages[..]
        };
        let today = chrono::Local::now().date_naive();
        messages.iter().any(|message| {
            terms.iter().all(|what| match what {
                What::From(who) => message.senders.iter().any(|s| s.contains(who.as_str())),
                What::To(who) => message
                    .people
                    .iter()
                    .flat_map(|met| &met.to)
                    .any(|to| to.address.to_lowercase().contains(who.as_str())),
                What::Before(when) => when.day(today).is_some_and(|day| {
                    message.arrived_ms.unwrap_or(message.timestamp_ms) < midnight(day) * 1000
                }),
                What::In(Place::Sent) => message.labels.iter().any(|l| l == "SENT"),
                _ => false,
            })
        })
    }

    /// `threads_page`'s choice and paging, of these rows.
    fn listed(
        &self,
        rows: &[Summary],
        view: View,
        label_id: Option<&str>,
        limit: usize,
        page: Option<&str>,
    ) -> (Vec<Summary>, Option<String>) {
        let mut rows: Vec<Summary> = rows
            .iter()
            .filter(|t| match view {
                View::Search => label_id.is_some_and(|q| self.finds(t, q)),
                View::Snoozed | View::Reminders | View::Scheduled | View::Screener => false,
                view => view.takes_on(t, label_id, self.done_label().as_deref()),
            })
            .cloned()
            .collect();
        rows.sort_by_key(|t| std::cmp::Reverse(t.timestamp_ms));
        let from: usize = page.map_or(0, |p| p.parse().unwrap_or(0));
        let next = (from + limit < rows.len()).then(|| (from + limit).to_string());
        (rows.into_iter().skip(from).take(limit).collect(), next)
    }

    /// A message of a row, as `thread` and `message` give it.
    fn message_of(&self, id: &str, summary: &Summary) -> Message {
        let from = Person {
            name: summary.sender.clone(),
            address: summary.sender_address.clone(),
        };
        Message {
            key: crate::mail::message_row(id).map_or_else(
                || format!("{id}-1"),
                |(_, m)| {
                    let moved = locked(&self.moved_keys).get(m).cloned();
                    moved.unwrap_or_else(|| m.into())
                },
            ),
            from: from.clone(),
            to: vec![Person {
                name: String::new(),
                address: self.email.clone(),
            }],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: None,
            attachments: locked(&self.files).get(id).cloned().unwrap_or_default(),
            unsubscribe: None,
            one_click: false,
            address: from.address.clone(),
            message_id: format!("<{id}@example.com>"),
            references: Vec::new(),
            others: Vec::new(),
            sender: summary.sender.clone(),
            snippet: summary.snippet.clone(),
            timestamp_ms: summary.timestamp_ms,
            blocks: crate::rich::from_text(vec![format!("Body of {id}")]),
            html: None,
            authenticity: Default::default(),
            signers: Vec::new(),
            enforced: false,
            proof: crate::mail::Proof::Unread,
            on_list: false,
            list: None,
            size: None,
            own_copy: summary.labels.iter().any(|l| l == "SENT" || l == "DRAFT"),
            draft: crate::mail::is_unsent(&summary.labels),
            unread: false,
            bin: crate::mail::Bin::of_labels(&summary.labels),
            delivered_to: Vec::new(),
            security: Default::default(),
            protected_subject: None,
        }
    }
}

/// A row with labels added and taken off, its flags and each message's labels with them.
fn relabelled(row: &mut Summary, add: &[&str], remove: &[&str]) {
    row.labels.retain(|l| !remove.contains(&l.as_str()));
    for label in add {
        if !row.labels.iter().any(|l| l == label) {
            row.labels.push(label.to_string());
        }
    }
    row.message_labels = vec![row.labels.clone()];
    row.unread = row.labels.iter().any(|l| l == "UNREAD");
    row.starred = row.labels.iter().any(|l| l == "STARRED");
}

impl Provider for Fake {
    fn done_label(&self) -> Option<String> {
        let archive = self.done_is_archive.load(Ordering::SeqCst);
        locked(&self.done_label)
            .clone()
            .or_else(|| archive.then(|| "ARCHIVE".to_string()))
    }
    fn profile(&self) -> Result<(String, String)> {
        self.online()?;
        Ok((self.email.clone(), locked(&self.latest).clone()))
    }
    fn writes(&self) -> u64 {
        locked(&self.asked).len() as u64
    }
    fn downloaded(&self) -> u64 {
        self.downloaded.load(Ordering::SeqCst)
    }
    fn forget_rows(&self) {}
    fn sort_inbox(&self, on: bool) {
        self.sorts.store(on, Ordering::SeqCst);
    }
    fn chosen_category(&self, address: &str) -> Option<crate::sorting::Category> {
        locked(&self.chosen)
            .iter()
            .rev()
            .find(|(sender, _)| sender == address)
            .and_then(|(_, category)| *category)
    }
    fn choose_category(&self, address: &str, category: Option<crate::sorting::Category>) {
        locked(&self.chosen).push((address.to_string(), category));
    }
    fn keep_rows_in(&self, _: &Arc<Store>) {}
    fn history(&self, start: &str) -> Result<Changes> {
        locked(&self.feed_read).push(Instant::now());
        self.online()?;
        if let Some(failure) = *locked(&self.feed_fails) {
            return Err(failure.error());
        }
        if start == EXPIRED {
            return Err(HistoryExpired.into());
        }
        let since = locked(&self.changes_since).remove(start);
        let changes = since.unwrap_or_else(|| std::mem::take(&mut *locked(&self.changes)));
        let latest = if changes.latest.is_empty() {
            locked(&self.latest).clone()
        } else {
            changes.latest.clone()
        };
        *locked(&self.latest) = latest.clone();
        Ok(Changes { latest, ..changes })
    }
    fn wait_for_change(&self, _: Duration) -> bool {
        self.changed.swap(false, Ordering::SeqCst)
    }
    /// What each thread's row says of its files, as Gmail's own list would answer.
    fn attachment_flags(
        &self,
        _view: View,
        _label_id: Option<&str>,
        ids: &[String],
        _newest_ms: i64,
    ) -> Result<Vec<crate::mail::Attached>> {
        self.online()?;
        let threads = locked(&self.threads);
        Ok(ids
            .iter()
            .map(|id| {
                let thread = threads.iter().find(|t| &t.id == id);
                crate::mail::Attached {
                    files: thread.and_then(|t| t.has_attachments),
                    invite: thread.and_then(|t| t.has_invite),
                }
            })
            .collect())
    }
    /// The threads whose subject has `query` in it, as `threads_page` finds them; none
    /// for a blank query, as Gmail and IMAP count it.
    fn search_count(&self, query: &str) -> Result<Option<SearchCount>> {
        self.online()?;
        if query.trim().is_empty() {
            return Ok(Some(SearchCount::NONE));
        }
        let results = locked(&self.threads)
            .iter()
            .filter(|t| t.subject.contains(query))
            .count();
        Ok(Some(SearchCount {
            results,
            exact: true,
        }))
    }
    fn threads_page(
        &self,
        view: View,
        label_id: Option<&str>,
        limit: usize,
        page: Option<&str>,
    ) -> Result<(Vec<Summary>, Option<String>)> {
        self.online()?;
        if view == View::Search && self.searches_fail.load(Ordering::SeqCst) {
            return Err(Busy.into());
        }
        if label_id.is_some_and(|id| locked(&self.gone_labels).iter().any(|gone| gone == id)) {
            return Err(crate::mail::Answered {
                code: 400,
                text: "Invalid label".into(),
                from: Some("Gmail"),
            }
            .into());
        }
        let threads = locked(&self.threads).clone();
        Ok(self.listed(&threads, view, label_id, limit, page))
    }
    /// Once a message was added (`add_message`).
    fn lists_messages(&self) -> bool {
        !locked(&self.messages).is_empty()
    }
    fn lists_messages_cheaply(&self) -> bool {
        !self.messages_cost.load(Ordering::SeqCst)
    }
    fn fill_page(&self) -> usize {
        self.fill_page.load(Ordering::SeqCst)
    }
    fn messages_page(
        &self,
        view: View,
        label_id: Option<&str>,
        limit: usize,
        page: Option<&str>,
    ) -> Result<(Vec<Summary>, Option<String>)> {
        self.online()?;
        let messages = locked(&self.messages).clone();
        Ok(self.listed(&messages, view, label_id, limit, page))
    }
    fn message_rows(
        &self,
        threads: &[String],
        _recipient: bool,
    ) -> Result<Vec<Option<Vec<Summary>>>> {
        self.online()?;
        self.message_rows_asked.fetch_add(1, Ordering::SeqCst);
        if self.message_rows_fail.load(Ordering::SeqCst) {
            return Err(Busy.into());
        }
        let known = locked(&self.threads).clone();
        Ok(threads
            .iter()
            .map(|id| {
                known
                    .iter()
                    .any(|t| &t.id == id)
                    .then(|| self.messages_of(id))
            })
            .collect())
    }
    fn message_row_of(&self, thread: &str, key: &str, _: &str) -> Option<String> {
        let moved = locked(&self.moved_keys);
        let id = moved.iter().find(|(_, now)| *now == key);
        let id = id.map_or(key, |(id, _)| id);
        (!thread.is_empty() && !id.is_empty()).then(|| crate::mail::message_row_id(thread, id))
    }
    fn message(&self, id: &str) -> Result<Message> {
        self.online()?;
        let summary = locked(&self.messages)
            .iter()
            .find(|m| m.id == id)
            .cloned()
            .ok_or_else(|| anyhow!(crate::mail::Answered::gone("no such message")))?;
        Ok(self.message_of(id, &summary))
    }
    fn page_after(
        &self,
        view: View,
        label_id: Option<&str>,
        count: usize,
    ) -> Result<Option<String>> {
        let (all, _) = self.threads_page(view, label_id, usize::MAX / 2, None)?;
        Ok((count < all.len()).then(|| count.to_string()))
    }
    fn summary(&self, id: &str, _: bool) -> Result<Summary> {
        self.online()?;
        if self.summaries_fail.load(Ordering::SeqCst) {
            return Err(Busy.into());
        }
        let left = self.summaries_left.load(Ordering::SeqCst);
        if left == 0 {
            return Err(Busy.into());
        }
        self.summaries_left.store(left - 1, Ordering::SeqCst);
        locked(&self.summaries_read).push(id.to_string());
        locked(&self.threads)
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .ok_or_else(|| {
                crate::mail::Answered {
                    code: 404,
                    text: "no such thread".into(),
                    from: Some("Gmail"),
                }
                .into()
            })
    }
    /// The thread one of whose messages has this Message-ID (`Summary::message_ids`), as
    /// a server finds it.
    fn find_message(&self, message_id: &str) -> Result<Option<String>> {
        let Some(id) = crate::mail::normal_message_id(message_id) else {
            return Ok(None);
        };
        Ok(self
            .threads
            .lock()
            .unwrap()
            .iter()
            .find(|thread| thread.message_ids.contains(&id))
            .map(|thread| thread.id.clone()))
    }
    fn fill_threads(&self) -> usize {
        self.fill_threads.load(Ordering::SeqCst)
    }
    fn threads(&self, ids: &[String]) -> Vec<Result<Vec<Message>>> {
        let every = self.answers_every_thread.load(Ordering::SeqCst);
        let mut all = Vec::new();
        for id in ids {
            let thread = crate::quota::go_on()
                .map_err(anyhow::Error::from)
                .and_then(|()| self.thread(id));
            let failed = thread.is_err();
            all.push(thread);
            if failed && !every {
                break;
            }
        }
        all
    }
    fn thread(&self, id: &str) -> Result<Vec<Message>> {
        self.reading(id)?;
        let summary = self.summary(id, false)?;
        self.downloaded.fetch_add(1_000, Ordering::SeqCst);
        if locked(&self.empty_threads).iter().any(|t| t == id) {
            return Ok(Vec::new());
        }
        let messages = self.messages_of(id);
        if messages.is_empty() {
            return Ok(vec![self.message_of(id, &summary)]);
        }
        Ok(messages.iter().map(|m| self.message_of(&m.id, m)).collect())
    }
    fn download(&self, key: &str, _: &str) -> Result<Vec<u8>> {
        self.online()?;
        let kept = locked(&self.originals).get(key).cloned();
        Ok(kept.unwrap_or_else(|| b"file".to_vec()))
    }
    fn carried(&self, key: &str) -> Option<crate::mail::Carried> {
        locked(&self.carried).get(key).cloned()
    }
    /// As a server does: the same message already under the label is named again, not kept
    /// twice.
    fn import_message(
        &self,
        raw: &[u8],
        label: &str,
        state: &crate::mail::Carried,
    ) -> Result<String> {
        self.online()?;
        if self.refuses_import.load(Ordering::SeqCst) {
            return Err(anyhow!("the server refused the message"));
        }
        crate::mime::headers(raw)
            .and_then(|head| crate::mail::normal_message_id(&head.message_id))
            .ok_or(crate::mail::NoMessageId)?;
        if let Some(on_import) = locked(&self.on_import).as_ref() {
            on_import();
        }
        let mut imported = locked(&self.imported);
        let same = |kept: &&Imported| kept.label == label && kept.raw == raw;
        if let Some(kept) = imported.iter().find(same) {
            return Ok(kept.row.clone());
        }
        let name = format!("imported{}", imported.len() + 1);
        let row = crate::mail::message_row_id(&name, &name);
        imported.push(Imported {
            row: row.clone(),
            label: label.to_string(),
            raw: raw.to_vec(),
            state: state.clone(),
        });
        Ok(row)
    }
    fn change(&self, id: &str, change: Change) -> Result<()> {
        self.online()?;
        if self.busy.load(Ordering::SeqCst) {
            return Err(Busy.into());
        }
        if locked(&self.unreachable_threads).iter().any(|t| t == id) {
            // Marked as an IMAP connection that drops is (`imap_mail`).
            return Err(anyhow!("the server closed the connection").context(Offline));
        }
        if locked(&self.refused_threads).iter().any(|t| t == id) {
            return Err(anyhow!("the server refused the change"));
        }
        locked(&self.asked).push((id.to_string(), format!("{change:?}")));
        let (add, remove): (&[&str], &[&str]) = match change {
            Change::Archive => (&[], &["INBOX"]),
            Change::Unarchive => (&["INBOX"], &[]),
            Change::Trash => (&["TRASH"], &["INBOX"]),
            Change::Untrash => (&[], &["TRASH"]),
            Change::Star => (&["STARRED"], &[]),
            Change::Unstar => (&[], &["STARRED"]),
            Change::MarkRead => (&[], &["UNREAD"]),
            Change::MarkUnread => (&["UNREAD"], &[]),
            Change::Spam => (&["SPAM"], &["INBOX"]),
            Change::NotSpam => (&["INBOX"], &["SPAM"]),
        };
        self.edit(id, add, remove)
    }
    /// The draft in the thread a save last put it in; [`DraftGone`] when none is.
    fn draft_for_thread(&self, thread_id: &str) -> Result<Draft> {
        self.online()?;
        let id = locked(&self.draft_threads)
            .iter()
            .find(|(_, thread)| *thread == thread_id)
            .map(|(id, _)| id.clone())
            .ok_or(DraftGone)?;
        self.draft(&id)
    }
    fn draft(&self, id: &str) -> Result<Draft> {
        self.online()?;
        let out = locked(&self.drafts).get(id).cloned().ok_or(DraftGone)?;
        let thread_id = locked(&self.draft_threads)
            .get(id)
            .cloned()
            .unwrap_or_default();
        Ok(Draft {
            id: id.to_string(),
            thread_id,
            from: out.from,
            to: out.to,
            cc: out.cc,
            bcc: out.bcc,
            attachments: out.kept,
            subject: out.subject,
            body: out.body,
            quoted: None,
            html: out.html,
            reply: out.reply,
            protection: out.protection,
            urgent: out.urgent,
        })
    }
    /// Over a draft that is gone (sent or discarded) it fails with `DraftGone`, as Gmail's
    /// does. Each save is a new message; one that is not a reply is in a new thread too.
    fn save_draft(&self, id: Option<&str>, outgoing: &Outgoing) -> Result<SavedDraft> {
        self.online()?;
        if let Some(id) = id
            && !locked(&self.drafts).contains_key(id)
        {
            return Err(crate::mail::DraftGone.into());
        }
        if self.refuses_saving.load(Ordering::SeqCst) {
            anyhow::bail!("the mailbox is full");
        }
        if let Some(on_save) = locked(&self.on_save).as_ref() {
            on_save();
        }
        let serial = self.serial.fetch_add(1, Ordering::SeqCst);
        let before = id.filter(|_| self.new_draft_each_save.load(Ordering::SeqCst));
        if let Some(before) = before {
            locked(&self.drafts).remove(before);
            locked(&self.draft_threads).remove(before);
        }
        let id = id
            .filter(|_| before.is_none())
            .map(String::from)
            .unwrap_or_else(|| format!("draft-{serial}"));
        let thread_id = match &outgoing.reply {
            Some(reply) if !reply.thread_id.is_empty() => reply.thread_id.clone(),
            _ => format!("draft-thread-{serial}"),
        };
        locked(&self.drafts).insert(id.clone(), outgoing.clone());
        locked(&self.draft_threads).insert(id.clone(), thread_id.clone());
        Ok(SavedDraft {
            id,
            message_id: format!("draft-message-{serial}"),
            thread_id,
        })
    }
    fn send_draft(&self, id: &str, outgoing: &Outgoing) -> Result<()> {
        self.online()?;
        if self.busy.load(Ordering::SeqCst) {
            return Err(Busy.into());
        }
        if !locked(&self.drafts).contains_key(id) {
            return Err(crate::mail::DraftGone.into());
        }
        self.sealed(outgoing)?;
        locked(&self.drafts).remove(id);
        locked(&self.draft_threads).remove(id);
        locked(&self.sent).push(outgoing.clone());
        self.answered()
    }
    fn keep_as_draft(&self, id: Option<&str>, outgoing: &Outgoing) -> Result<SavedDraft> {
        self.save_draft(id, outgoing)
    }
    fn send_saved_draft(&self, id: &str) -> Result<()> {
        self.online()?;
        if let Some(draft) = locked(&self.drafts).get(id) {
            self.sealed(draft)?;
        }
        locked(&self.draft_threads).remove(id);
        let draft = locked(&self.drafts)
            .remove(id)
            .ok_or_else(|| anyhow!("Gmail error 404: no such draft"))?;
        locked(&self.sent).push(draft);
        self.answered()
    }
    fn delete_draft(&self, id: &str) -> Result<()> {
        self.online()?;
        locked(&self.drafts).remove(id);
        locked(&self.draft_threads).remove(id);
        Ok(())
    }
    fn send_with_copy(
        &self,
        draft: Option<&str>,
        outgoing: &Outgoing,
    ) -> Result<crate::mail::SentCopy> {
        match draft {
            Some(id) => self.send_draft(id, outgoing)?,
            None => self.send_message(outgoing)?,
        }
        Ok(self.filing_result())
    }
    fn send_saved_with_copy(&self, id: &str) -> Result<crate::mail::SentCopy> {
        self.send_saved_draft(id)?;
        Ok(self.filing_result())
    }
    fn send_message(&self, outgoing: &Outgoing) -> Result<()> {
        self.online()?;
        if self.busy.load(Ordering::SeqCst) {
            return Err(Busy.into());
        }
        if self.sending_unreachable.load(Ordering::SeqCst) {
            return Err(anyhow!(Offline).context("the mail server closed the connection"));
        }
        self.sealed(outgoing)?;
        locked(&self.sent).push(outgoing.clone());
        self.answered()
    }
    /// Files the kept copies, unless the server still cannot (offline, or
    /// `sent_copy_missing`).
    fn retry_sent_copies(&self) -> Option<crate::mail::SentCopy> {
        if self.kept_copies.load(Ordering::SeqCst) == 0 {
            return None;
        }
        if self.offline.load(Ordering::SeqCst) || self.sent_copy_missing.load(Ordering::SeqCst) {
            return Some(crate::mail::SentCopy::SavedLocally);
        }
        self.kept_copies.store(0, Ordering::SeqCst);
        Some(crate::mail::SentCopy::Confirmed)
    }
    /// A message row's id deletes that message alone. Of a thread partly in Trash (or
    /// Spam), what is there; one with nothing there goes whole, standing for another device.
    fn delete_thread(&self, id: &str) -> Result<()> {
        self.online()?;
        let thread = crate::mail::thread_of_row(id).to_string();
        let one = crate::mail::message_row(id).is_some();
        let of = self.messages_of(&thread);
        let bin = ["TRASH", "SPAM"]
            .into_iter()
            .find(|bin| of.iter().any(|m| m.labels.iter().any(|l| l == bin)));
        let partly = bin.filter(|bin| !of.iter().all(|m| m.labels.iter().any(|l| l == bin)));
        locked(&self.messages).retain(|m| {
            let asked = match partly {
                _ if one => m.id == id,
                Some(bin) => m.labels.iter().any(|l| l == bin),
                None => true,
            };
            crate::mail::thread_of_row(&m.id) != thread || !asked
        });
        if one || partly.is_some() {
            self.regroup(&thread);
        } else {
            locked(&self.threads).retain(|t| t.id != id);
        }
        Ok(())
    }
    fn labels(&self) -> Result<Vec<Label>> {
        self.online()?;
        Ok(locked(&self.labels).clone())
    }
    fn create_label(&self, name: &str) -> Result<Label> {
        self.online()?;
        let label = Label {
            id: format!("Label_{}", self.serial.fetch_add(1, Ordering::SeqCst)),
            name: name.to_string(),
            color: None,
            proton: None,
            shared: None,
            fixed: false,
            kind: crate::mail::LabelKind::Folder,
        };
        locked(&self.labels).push(label.clone());
        Ok(label)
    }
    fn keeps_tags(&self) -> bool {
        self.keeps_tags.load(Ordering::SeqCst)
    }
    fn tags_only_here(&self) -> bool {
        self.tags_only_here.load(Ordering::SeqCst)
    }
    /// Recorded (`tags_asked`), then made with the id an IMAP account gives it (`k` and its
    /// keyword in hex) and listed by `labels`; one already listed is returned as it is.
    fn create_tag(&self, name: &str) -> Result<Label> {
        locked(&self.tags_asked).push(name.to_string());
        if !self.keeps_tags() {
            anyhow::bail!("This mail server does not keep tags.");
        }
        self.online()?;
        let id = crate::imap_mail::tag_label_id(name)?;
        let mut labels = locked(&self.labels);
        if let Some(kept) = labels.iter().find(|l| l.id == id) {
            return Ok(kept.clone());
        }
        let label = Label::tag(id, name.trim());
        labels.push(label.clone());
        Ok(label)
    }
    fn rename_label(&self, id: &str, name: &str) -> Result<()> {
        self.online()?;
        for label in locked(&self.labels).iter_mut().filter(|l| l.id == id) {
            label.name = name.to_string();
        }
        Ok(())
    }
    fn delete_label(&self, id: &str) -> Result<()> {
        self.online()?;
        locked(&self.labels).retain(|l| l.id != id);
        Ok(())
    }
    fn add_label(&self, id: &str, label_id: &str) -> Result<()> {
        self.relabel(id, &[label_id], &[])
    }
    fn remove_label(&self, id: &str, label_id: &str) -> Result<()> {
        self.relabel(id, &[], &[label_id])
    }
    fn relabel(&self, id: &str, add: &[&str], remove: &[&str]) -> Result<()> {
        self.online()?;
        locked(&self.asked).push((id.to_string(), format!("relabel +{add:?} -{remove:?}")));
        self.edit(id, add, remove)
    }
    fn counts(&self, label_ids: &[String]) -> HashMap<String, (u32, u32)> {
        self.counts_asked.fetch_add(1, Ordering::SeqCst);
        let threads = locked(&self.threads);
        let counts: HashMap<String, (u32, u32)> = label_ids
            .iter()
            .map(|id| {
                let with: Vec<&Summary> =
                    threads.iter().filter(|t| t.labels.contains(id)).collect();
                let unread = with.iter().filter(|t| t.unread).count() as u32;
                (id.clone(), (unread, with.len() as u32))
            })
            .collect();
        self.clock.counted(counts.keys());
        counts
    }
    fn count_clock(&self) -> Option<&crate::listing::CountClock> {
        Some(&self.clock)
    }
    /// Unread threads with one of `labels` (the user's own) and none of the inbox, Spam,
    /// Trash, Sent, Drafts or Blocked.
    fn unread_elsewhere(&self) -> Result<u32> {
        self.online()?;
        let labels = locked(&self.labels);
        let (blocked, own): (Vec<&Label>, Vec<&Label>) = labels
            .iter()
            .partition(|l| crate::blocking::is_label(&l.name));
        let own: Vec<&str> = own.iter().map(|l| l.id.as_str()).collect();
        let mut away = vec!["INBOX", "SPAM", "TRASH", "SENT", "DRAFT"];
        away.extend(blocked.iter().map(|l| l.id.as_str()));
        let threads = locked(&self.threads);
        let count = threads
            .iter()
            .filter(|t| t.unread)
            .filter(|t| t.labels.iter().any(|l| own.contains(&l.as_str())))
            .filter(|t| !t.labels.iter().any(|l| away.contains(&l.as_str())))
            .count();
        Ok(count as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::{Carried, Provider};

    const RAW: &[u8] = b"Message-ID: <one@example.com>\r\nSubject: Hello\r\n\r\nText\r\n";

    /// Asked again (an answer was lost), the same message is not kept twice in a folder;
    /// another folder takes its own.
    #[test]
    fn a_message_imported_twice_is_there_once() {
        let fake = Fake::new("me@example.com");
        let state = Carried {
            unread: true,
            ..Carried::default()
        };
        let first = fake.import_message(RAW, "L1", &state).unwrap();
        let again = fake.import_message(RAW, "L1", &state).unwrap();
        assert_eq!(first, again);
        assert!(crate::mail::is_message_row(&first));
        let other = fake.import_message(RAW, "L2", &state).unwrap();
        assert_ne!(first, other);
        let kept = fake.imported.lock().unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!((kept[0].label.as_str(), &kept[0].state), ("L1", &state));
    }

    /// A message that could not be found again is not taken, and nothing is kept.
    #[test]
    fn a_message_without_a_message_id_is_not_imported() {
        let fake = Fake::new("me@example.com");
        let refused =
            fake.import_message(b"Subject: Hello\r\n\r\nText\r\n", "L1", &Carried::default());
        assert!(refused.is_err());
        assert!(fake.imported.lock().unwrap().is_empty());
    }
}
