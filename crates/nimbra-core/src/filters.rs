//! Filters: what to do with new mail that matches a search, as Gmail's filters do, on
//! every kind of account. Each account keeps its own, in its store on this device.
//!
//! - A filter is a search (`query::Query`: the words the search field takes) and what to
//!   do: skip the inbox, mark read, star, add labels, move to one folder, or Trash.
//! - Only new mail is filtered: a message that reaches the inbox, from someone else, after
//!   the filter was made. Each message once (`Kept::handled`), so a conversation the user
//!   puts back in the inbox stays there. `screen` filters mail as it arrives (with the
//!   blocked senders' screen, which runs first); `sweep` catches up once a session on what
//!   arrived while Nimbra was closed.
//! - It judges each newly arrived message alone, and changes only that message, as Gmail
//!   does: never the older ones of its conversation, nor the user's own replies in it.
//! - Every filter that matches applies. Trash wins over the rest. A label is added by each
//!   filter that adds one; a message moves to one folder only, the first matching filter's
//!   (an account that keeps mail in folders has a message in one).
//! - A filter whose label or folder is gone (deleted or renamed) skips only that: nothing
//!   is made for it, and a move that cannot happen leaves the mail in the inbox. One whose
//!   search names a label that is gone (`in:Name`) does nothing, rather than guess.
//! - A change that fails leaves the mail told about as any new mail, and is tried again by
//!   the next sweep.
//! - Nothing is asked of the server while an account has no filters. With some, what the
//!   list of new mail already says (sender, subject, preview) settles most; only a filter
//!   it cannot settle (words that may be in the text, recipients) reads that one message.

use crate::listing;
use crate::mail::{self, Change, Message, Summary};
use crate::query::{self, Flag, Place, Query, What};
use crate::store::Store;
use anyhow::{Result, bail};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::cell::OnceCell;
use std::collections::{HashMap, VecDeque};

/// The most filters an account keeps.
pub const MAX: usize = 200;
/// How many messages filtered are remembered (`Kept::handled`): far more than a session's
/// new mail, so none is filtered twice.
const HANDLED: usize = 2000;
/// How many of the inbox's threads a sweep lists at a time, and the most pages it lists.
const SWEEP_PAGE: usize = 100;
const SWEEP_PAGES: usize = 10;
/// How far before the last whole sweep the next one looks (ms): mail is dated by its
/// sender, and can arrive long after its date.
const LOOK_BACK_MS: i64 = 2 * DAY_MS;
/// The furthest back a sweep looks (ms), when none was whole for long.
const FURTHEST_MS: i64 = 30 * DAY_MS;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// The most messages a sweep reads whole, for filters the list cannot settle.
const READ_AT_MOST: usize = 50;
/// The same for a screen, which new mail waits for before it is told about: few enough for
/// Gmail's limit to give them at once.
const SCREEN_READS: usize = 20;
/// How many conversations `apply_to` changes at a time.
const APPLY_CHUNK: usize = 200;

const KEY: &str = "filters";
/// How far a message's date and this computer's clock may differ (ms).
const CLOCKS_MS: i64 = 10 * 60 * 1000;

/// One filter.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    /// Its own id, to edit or delete it by.
    pub id: String,
    /// The search it matches, as typed (`Query::parse`).
    pub query: String,
    /// Skip the inbox (archive it).
    #[serde(default)]
    pub archive: bool,
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub star: bool,
    /// Labels to add (their ids), where a message can have several (Gmail, JMAP). Read
    /// from a single `label` too, as the first filters were kept.
    #[serde(default, alias = "label", deserialize_with = "one_or_more")]
    pub labels: Vec<String>,
    /// A folder to move to (its id), where a message is in one (IMAP). Out of the inbox.
    #[serde(default, rename = "move")]
    pub move_to: Option<String>,
    #[serde(default)]
    pub trash: bool,
    /// When it was made (ms since the epoch): mail that came before is left as it is.
    #[serde(default)]
    pub made_ms: i64,
}

impl Filter {
    /// Whether it does anything.
    pub fn acts(&self) -> bool {
        self.archive
            || self.read
            || self.star
            || !self.labels.is_empty()
            || self.move_to.is_some()
            || self.trash
    }

    /// Its search, read. An error when it is no search, has nothing that tells some new
    /// mail from the rest (only words to leave out, `in:inbox`, `is:unread`, a date: every
    /// message would match), or has a word only Gmail's own search knows, which cannot be
    /// judged here.
    pub fn search(&self) -> Result<Query> {
        let query = Query::parse(&self.query)?;
        if query.terms().any(|t| matches!(t.what, What::Gmail(_))) {
            bail!("A filter cannot use a search word only Gmail knows.");
        }
        let picks = |term: &query::Term| {
            !term.not
                && !matches!(
                    term.what,
                    What::In(Place::Inbox | Place::Anywhere)
                        | What::Is(_)
                        | What::Since(_)
                        | What::Before(_)
                )
        };
        if !query.groups.iter().any(|g| g.0.iter().all(picks)) {
            bail!("Add something mail must have to match.");
        }
        Ok(query)
    }

    /// Whether it applies to a message dated `since` (`None`: one that just arrived,
    /// whatever its date says, which a sender's clock may have wrong). A sweep's mail
    /// from before the filter was made is left as it was; a few minutes either way are
    /// the clocks'.
    fn applies_since(&self, since: Option<i64>) -> bool {
        since.is_none_or(|at| at + CLOCKS_MS >= self.made_ms)
    }

    /// The labels and folders it names (to tell when one is gone).
    pub fn places(&self) -> impl Iterator<Item = &str> {
        self.labels.iter().chain(&self.move_to).map(String::as_str)
    }
}

/// A label list, or one label alone (`null` for none).
fn one_or_more<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Labels {
        One(String),
        More(Vec<String>),
    }
    Ok(match Option::<Labels>::deserialize(d)? {
        Some(Labels::One(label)) => vec![label],
        Some(Labels::More(labels)) => labels,
        None => Vec::new(),
    })
}

/// An account's filters and what was filtered already.
#[derive(Default, Serialize, Deserialize)]
pub struct Kept {
    #[serde(default)]
    pub filters: Vec<Filter>,
    /// The messages filtered (or judged and left), newest last, at most `HANDLED`.
    #[serde(default)]
    handled: VecDeque<String>,
    /// When the last whole sweep began, or the oldest mail that waited in the Screener came
    /// (ms): the next looks at mail from then on, and a little before (`LOOK_BACK_MS`).
    #[serde(default)]
    swept_ms: i64,
}

/// The account's filters, in order. Blocking (disk).
pub fn list(store: &Store) -> Vec<Filter> {
    load(store).filters
}

fn load(store: &Store) -> Kept {
    store.load(KEY).unwrap_or_default()
}

/// Saves a filter: replaces the one with its id, or adds it at the end (made now, with a
/// new id, when it has none). Refused when it matches nothing sure or does nothing.
/// Gives back the filter as saved. Blocking (disk).
pub fn save(store: &Store, filter: Filter) -> Result<Filter> {
    let filter = checked(filter)?;
    let mut saved = filter.clone();
    let mut full = false;
    store.update(KEY, |kept: &mut Kept| {
        if let Some(old) = kept
            .filters
            .iter_mut()
            .find(|f| !saved.id.is_empty() && f.id == saved.id)
        {
            saved.made_ms = old.made_ms;
            *old = saved.clone();
            return;
        }
        if kept.filters.len() >= MAX {
            full = true;
            return;
        }
        saved = kept.add(filter);
    })?;
    if full {
        bail!("An account keeps at most {MAX} filters.");
    }
    Ok(saved)
}

/// A filter as `save` keeps it, or why it cannot be: to show one, or ask about it, before.
pub fn checked(mut filter: Filter) -> Result<Filter> {
    filter.query = filter
        .query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    filter.search()?;
    if !filter.acts() {
        bail!("Choose something for the filter to do.");
    }
    if filter.trash {
        // Trash takes it everywhere else out.
        filter.archive = false;
        filter.move_to = None;
    }
    if filter.move_to.is_some() {
        filter.archive = false;
    }
    Ok(filter)
}

/// What adding filters from elsewhere (a backup) comes to (`missing_from`).
#[derive(Debug, Default)]
pub(crate) struct Brought {
    /// Those to add, in order, as they are saved.
    pub add: Vec<Filter>,
    /// How many cannot be: not valid, or over `MAX`.
    pub skipped: usize,
}

/// Which of `brought` an account that keeps `kept` does not have: one with the same search
/// that does the same is there already.
pub(crate) fn missing_from(kept: &[Filter], brought: &[Filter]) -> Brought {
    let same = |filter: &Filter| {
        let mut same = filter.clone();
        same.id = String::new();
        same.made_ms = 0;
        same.labels.sort();
        same.labels.dedup();
        // As it is read, however it was typed.
        let query = filter.search().ok();
        if query.is_some() {
            same.query = String::new();
        }
        (query, same)
    };
    let mut there: Vec<_> = kept.iter().map(same).collect();
    let mut found = Brought::default();
    for filter in brought {
        let Ok(filter) = checked(filter.clone()) else {
            found.skipped += 1;
            continue;
        };
        let this = same(&filter);
        if there.contains(&this) {
            continue;
        }
        if kept.len() + found.add.len() >= MAX {
            found.skipped += 1;
            continue;
        }
        there.push(this);
        found.add.push(filter);
    }
    found
}

/// Adds the filters of `brought` the account does not have (`missing_from`) after its own,
/// made now: mail already there is left as it is. Gives back those added. Blocking (disk).
pub(crate) fn add_missing(store: &Store, brought: &[Filter]) -> Result<Brought> {
    // Most often nothing to write.
    let found = missing_from(&list(store), brought);
    if found.add.is_empty() {
        return Ok(found);
    }
    let mut found = Brought::default();
    store.update(KEY, |kept: &mut Kept| {
        found = missing_from(&kept.filters, brought);
        for filter in &mut found.add {
            *filter = kept.add(filter.clone());
        }
    })?;
    Ok(found)
}

impl Kept {
    /// Puts a filter at the end, made now, with an id of its own.
    fn add(&mut self, mut filter: Filter) -> Filter {
        let now = chrono::Utc::now().timestamp_millis();
        filter.made_ms = now;
        filter.id = new_id(now, &self.filters);
        self.filters.push(filter.clone());
        filter
    }
}

fn new_id(now: i64, filters: &[Filter]) -> String {
    let mut n = now;
    loop {
        let id = format!("f{n:x}");
        if !filters.iter().any(|f| f.id == id) {
            return id;
        }
        n += 1;
    }
}

/// Deletes a filter. Blocking (disk).
pub fn delete(store: &Store, id: &str) -> Result<()> {
    store.update(KEY, |kept: &mut Kept| kept.filters.retain(|f| f.id != id))?;
    Ok(())
}

/// Moves a filter to `to` in the list (which decides the folder a message moves to when
/// two would move it). Blocking (disk).
pub fn reorder(store: &Store, id: &str, to: usize) -> Result<()> {
    store.update(KEY, |kept: &mut Kept| {
        if let Some(at) = kept.filters.iter().position(|f| f.id == id) {
            let filter = kept.filters.remove(at);
            let to = to.min(kept.filters.len());
            kept.filters.insert(to, filter);
        }
    })?;
    Ok(())
}

/// What the filters that matched one message add up to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub trash: bool,
    pub archive: bool,
    pub read: bool,
    pub star: bool,
    pub labels: Vec<String>,
    pub folder: Option<String>,
}

impl Plan {
    /// The filters `matched` (in list order) add up to. `known`: the account's label and
    /// folder ids as last listed (`None`: not known, so each is taken to be there); a
    /// filter's label or folder not among them is skipped.
    pub fn of<'a>(matched: impl IntoIterator<Item = &'a Filter>, known: Option<&[String]>) -> Plan {
        let there = |id: &String| known.is_none_or(|known| known.contains(id));
        let mut plan = Plan::default();
        for filter in matched {
            plan.trash |= filter.trash;
            plan.archive |= filter.archive;
            plan.read |= filter.read;
            plan.star |= filter.star;
            for label in filter.labels.iter().filter(|l| there(l)) {
                if !plan.labels.contains(label) {
                    plan.labels.push(label.clone());
                }
            }
            if plan.folder.is_none() {
                plan.folder = filter.move_to.clone().filter(there);
            }
        }
        plan
    }

    /// Whether it does nothing.
    pub fn is_empty(&self) -> bool {
        *self == Plan::default()
    }

    /// Whether the mail it is done to is still new mail worth telling about: left in the
    /// inbox and unread.
    pub fn notifies(&self) -> bool {
        !(self.trash || self.archive || self.read || self.folder.is_some())
    }

    /// The changes it takes, in order.
    fn steps(&self) -> Vec<Step<'_>> {
        if self.trash {
            return vec![Step::Change(Change::Trash)];
        }
        let mut steps = Vec::new();
        // Before a move: over IMAP a move gives the message another key.
        if self.star {
            steps.push(Step::Change(Change::Star));
        }
        let mut add: Vec<&str> = self.labels.iter().map(String::as_str).collect();
        add.extend(self.folder.as_deref());
        if add.is_empty() {
            if self.read {
                steps.push(Step::Change(Change::MarkRead));
            }
            if self.archive {
                steps.push(Step::Change(Change::Archive));
            }
            return steps;
        }
        let mut remove = Vec::new();
        if self.archive || self.folder.is_some() {
            remove.push("INBOX");
        }
        if self.read {
            remove.push("UNREAD");
        }
        steps.push(Step::Relabel(add, remove));
        steps
    }

    /// Does it to a conversation, or to one message (`id` its row id,
    /// `mail::message_row_id`). Blocking (network: a change or two).
    pub fn apply(&self, client: &mail::Client, id: &str) -> Result<()> {
        for step in self.steps() {
            match step {
                Step::Change(change) => client.change(id, change)?,
                Step::Relabel(add, remove) => client.relabel(id, &add, &remove)?,
            }
        }
        Ok(())
    }

    /// `apply` to many conversations at once: how many it was done to. Blocking (network).
    fn apply_many(&self, client: &mail::Client, ids: &[String]) -> usize {
        let mut left = ids.to_vec();
        for step in self.steps() {
            let done = match step {
                Step::Change(change) => client.change_many(&left, change),
                Step::Relabel(add, remove) => client.relabel_many(&left, &add, &remove),
            };
            left = left
                .into_iter()
                .zip(done)
                .filter_map(|(id, done)| done.is_ok().then_some(id))
                .collect();
        }
        left.len()
    }
}

/// One change of a plan.
enum Step<'a> {
    Change(Change),
    /// The labels to add, and those to take off.
    Relabel(Vec<&'a str>, Vec<&'a str>),
}

/// What is known of one message to judge it by: all of it (`Probe::message`), or what a
/// list row says of the latest (`Probe::row`), where the rest is unknown (`None`).
struct Probe {
    /// Its sender's name and address.
    from: (String, String),
    to: Option<Vec<(String, String)>>,
    cc: Option<Vec<(String, String)>>,
    subject: String,
    /// Its words, lowercased: all of them (`whole`), or only some.
    text: String,
    whole: bool,
    attached: Option<bool>,
    files: Option<Vec<String>>,
    labels: Vec<String>,
    unread: bool,
    starred: bool,
    day: Option<NaiveDate>,
}

fn pair(person: &mail::Person) -> (String, String) {
    (person.name.clone(), person.address.clone())
}

impl Probe {
    /// From the message's own row (`New::row`).
    fn row(thread: &Summary) -> Probe {
        Probe {
            from: (thread.sender.clone(), thread.sender_address.clone()),
            to: None,
            cc: None,
            subject: thread.subject.clone(),
            text: format!(
                "{} {} {} {}",
                thread.sender, thread.sender_address, thread.subject, thread.snippet
            )
            .to_lowercase(),
            whole: false,
            // Its files' names, and whether some are only an invitation, need the message.
            attached: (thread.has_attachments == Some(false) && thread.has_invite != Some(true))
                .then_some(false),
            files: None,
            labels: thread.labels.clone(),
            unread: thread.unread,
            starred: thread.starred,
            day: day_of(thread.received_ms.unwrap_or(thread.timestamp_ms)),
        }
    }

    /// From the message itself, and its own row (`New::row`: its subject and labels).
    fn message(message: &Message, thread: &Summary) -> Probe {
        let people = |list: &[mail::Person]| list.iter().map(pair).collect::<Vec<_>>();
        let mut to = people(&message.to);
        // Gmail's To: also the address it was delivered to, when that is in neither field.
        for address in &message.delivered_to {
            if !message
                .to
                .iter()
                .chain(&message.cc)
                .any(|p| p.address.eq_ignore_ascii_case(address))
            {
                to.push((String::new(), address.clone()));
            }
        }
        // Text cut short, or still encrypted, says nothing of a word that is not in it.
        let mut whole = !crate::rich::may_be_cut(&message.blocks)
            && message.security.encryption != crate::protection::Encryption::Locked;
        let mut text = format!(
            "{} {} {} {}",
            message.from.name, message.from.address, thread.subject, message.snippet
        );
        for person in message.to.iter().chain(&message.cc) {
            text.push(' ');
            text.push_str(&person.name);
            text.push(' ');
            text.push_str(&person.address);
        }
        for attachment in &message.attachments {
            text.push(' ');
            text.push_str(&attachment.name);
        }
        for block in &message.blocks {
            text.push('\n');
            text.push_str(&block.text);
        }
        if let Some(html) = message
            .html
            .as_deref()
            .filter(|_| message.blocks.is_empty())
        {
            whole &= html.len() < crate::signature::HTML_LIMIT;
            text.push('\n');
            text.push_str(&crate::signature::to_text(html));
        }
        Probe {
            from: pair(&message.from),
            to: Some(to),
            cc: Some(people(&message.cc)),
            subject: message
                .protected_subject
                .clone()
                .unwrap_or_else(|| thread.subject.clone()),
            text: text.to_lowercase(),
            whole,
            // An invitation is a file too, as the search finds it.
            attached: Some(!message.attachments.is_empty()),
            files: Some(message.attachments.iter().map(|a| a.name.clone()).collect()),
            labels: thread.labels.clone(),
            unread: thread.unread,
            starred: thread.starred,
            day: day_of(message.timestamp_ms),
        }
    }

    /// Whether the message matches `query`: `None` when what is known cannot tell.
    fn matches(&self, query: &Query, label: &impl Fn(&str) -> Option<String>) -> Option<bool> {
        let today = query::today();
        let has = |who: &str, people: &[(String, String)]| {
            let who = who.to_lowercase();
            people.iter().any(|(name, address)| {
                name.to_lowercase().contains(&who) || address.to_lowercase().contains(&who)
            })
        };
        let from = std::slice::from_ref(&self.from);
        // Unknown (`None`) until the message itself is read.
        let known = |people: &Option<Vec<(String, String)>>, who: &str| {
            people.as_ref().map(|people| has(who, people))
        };
        let has_label = |id: &str| self.labels.iter().any(|l| l == id);
        let one = |what: &What| -> Option<bool> {
            match what {
                What::Text(word) => {
                    let found = query::starts_a_word(&self.text, &word.to_lowercase());
                    if found || self.whole {
                        Some(found)
                    } else {
                        None
                    }
                }
                What::From(who) => Some(has(who, from)),
                What::To(who) => known(&self.to, who),
                What::Cc(who) => known(&self.cc, who),
                // Others' copies never show it.
                What::Bcc(_) => Some(false),
                What::With(who) => {
                    let whole = |people: &[(String, String)]| {
                        people.iter().any(|(_, a)| a.eq_ignore_ascii_case(who))
                    };
                    if whole(from) {
                        return Some(true);
                    }
                    match (&self.to, &self.cc) {
                        (Some(to), Some(cc)) => Some(whole(to) || whole(cc)),
                        _ => None,
                    }
                }
                What::Subject(words) => {
                    Some(self.subject.to_lowercase().contains(&words.to_lowercase()))
                }
                What::Is(Flag::Unread) => Some(self.unread),
                What::Is(Flag::Read) => Some(!self.unread),
                What::Is(Flag::Starred) => Some(self.starred),
                What::Attachment => self.attached,
                What::Filename(name) => {
                    let name = name.to_lowercase();
                    self.files
                        .as_ref()
                        .map(|files| files.iter().any(|f| f.to_lowercase().contains(&name)))
                }
                What::In(place) => match place {
                    // New mail is in the inbox.
                    Place::Inbox | Place::Anywhere => Some(true),
                    Place::Sent | Place::Drafts | Place::Trash | Place::Spam | Place::Done => {
                        Some(false)
                    }
                    Place::Named(name) => label(name).map(|id| has_label(&id)),
                },
                What::Since(when) => Some(self.day? >= when.day(today)?),
                What::Before(when) => Some(self.day? < when.day(today)?),
                // A word only Gmail's search knows: never settled here.
                What::Gmail(_) => None,
            }
        };
        let mut all = Some(true);
        for group in &query.groups {
            let mut any = Some(false);
            for term in &group.0 {
                let answer = one(&term.what).map(|yes| yes != term.not);
                any = match (any, answer) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                };
            }
            all = match (all, any) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            };
        }
        all
    }
}

fn day_of(ms: i64) -> Option<NaiveDate> {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.with_timezone(&chrono::Local).date_naive())
}

/// A message that came in: what it is judged by, and what is changed when a filter matches.
struct New {
    /// What it is remembered by once judged (`Kept::handled`).
    key: String,
    /// What a change is asked for: its row id (`mail::message_row_id`), or its
    /// conversation's id when it is alone there.
    id: String,
    /// The newest of its conversation's messages from others in the inbox: what just came,
    /// when the conversation just got mail.
    newest: bool,
    /// Its own row.
    row: Summary,
}

impl New {
    fn received(&self) -> i64 {
        self.row.received_ms.unwrap_or(self.row.timestamp_ms)
    }
}

/// What a message alone in its conversation is remembered by: its conversation, whose id
/// it shares once others join it, and its Message-ID when it has one.
fn alone_key(thread: &str, row: &Summary) -> String {
    let id = row.message_ids.first().map_or("", String::as_str);
    format!("{thread}#{id}")
}

/// Someone else's message, in the inbox.
fn came_to_inbox(row: &Summary) -> bool {
    let has = |label: &str| row.labels.iter().any(|l| l == label);
    has("INBOX") && !has("SENT") && !has("DRAFT")
}

/// The messages of `threads` a filter may still act on, by conversation, oldest first: in
/// the inbox, from someone else and not judged yet. `None` for a conversation whose
/// messages could not be told apart now. Blocking (network: the rows of the messages of
/// conversations with several, in one call).
fn new_messages<'a>(
    client: &mail::Client,
    kept: &Kept,
    threads: impl Iterator<Item = &'a Summary>,
) -> HashMap<String, Option<Vec<New>>> {
    let mut found = HashMap::new();
    let mut several = Vec::new();
    for thread in threads {
        if !thread.labels.iter().any(|l| l == "INBOX") {
            found.insert(thread.id.clone(), Some(Vec::new()));
        } else if thread.message_count > 1 {
            several.push(thread.id.clone());
        } else {
            let key = alone_key(&thread.id, thread);
            let new = came_to_inbox(thread) && !kept.handled.contains(&key);
            let new = new.then(|| New {
                key,
                id: thread.id.clone(),
                newest: true,
                row: thread.clone(),
            });
            found.insert(thread.id.clone(), Some(new.into_iter().collect()));
        }
    }
    if several.is_empty() {
        return found;
    }
    let mut rows = client.message_rows(&several, false).unwrap_or_default();
    rows.resize(several.len(), None);
    for (thread, rows) in several.into_iter().zip(rows) {
        let messages = rows.filter(|rows| !rows.is_empty()).map(|rows| {
            // One judged while it was alone here is only one of them: another that says
            // it has the same Message-ID is not it.
            let mut alone = false;
            let newest = (rows.iter().rev().find(|row| came_to_inbox(row))).map(|r| r.id.clone());
            rows.into_iter()
                .filter(|row| {
                    if !alone && kept.handled.contains(&alone_key(&thread, row)) {
                        alone = true;
                        return false;
                    }
                    came_to_inbox(row) && !kept.handled.contains(&row.id)
                })
                .map(|row| New {
                    key: row.id.clone(),
                    id: row.id.clone(),
                    newest: newest.as_ref() == Some(&row.id),
                    row,
                })
                .collect()
        });
        found.insert(thread, messages);
    }
    found
}

/// The account's label and folder ids as the server has them now. Blocking (network).
fn places_now(client: &mail::Client) -> Result<Vec<String>> {
    Ok(client.labels()?.into_iter().map(|l| l.id).collect())
}

/// The filters ready to judge with (each with its search read), and what the label names
/// a named `in:` gives are, from the account's labels.
struct Judge {
    filters: Vec<(Filter, Query)>,
    names: Vec<(String, String)>,
    /// The labels and folders there now, asked for once, when a filter first needs them
    /// (`None`: they could not be listed).
    places: OnceCell<Option<Vec<String>>>,
}

impl Judge {
    /// `None` when there is nothing to judge with: no filters, or none that can tell now.
    /// Blocking (disk; network when a search says `me`: the account's addresses).
    fn load(client: &mail::Client, store: &Store) -> Option<(Judge, Kept)> {
        let kept = load(store);
        if kept.filters.is_empty() {
            return None;
        }
        let names: Vec<(String, String)> = store
            .load::<listing::Meta>(listing::META)
            .map(|m| {
                m.labels
                    .into_iter()
                    .map(|l| (l.name.to_lowercase(), l.id))
                    .collect()
            })
            .unwrap_or_default();
        // One that names a label that is gone can tell nothing.
        let named = |query: &Query| {
            query.terms().all(|t| match &t.what {
                What::In(Place::Named(name)) => {
                    let name = name.to_lowercase();
                    names.iter().any(|(n, _)| *n == name)
                }
                _ => true,
            })
        };
        let mut filters: Vec<(Filter, Query)> = kept
            .filters
            .iter()
            .filter(|f| f.acts())
            .filter_map(|f| Some((f.clone(), f.search().ok()?)))
            .filter(|(_, query)| named(query))
            .collect();
        let says_me = |query: &Query| query.with_me(&["someone@example.com"]) != *query;
        if filters.iter().any(|(_, query)| says_me(query)) {
            let (email, _) = client.profile().ok()?;
            let aliases = client.send_as();
            // Without all of its addresses, "not to me" cannot be told.
            let sure = aliases.is_ok();
            let mut own = vec![email];
            own.extend(aliases.unwrap_or_default().into_iter().map(|a| a.address));
            let own: Vec<&str> = own.iter().map(String::as_str).collect();
            filters.retain(|(_, query)| {
                let left_out = Query {
                    groups: (query.terms().filter(|t| t.not))
                        .map(|t| query::Group(vec![t.clone()]))
                        .collect(),
                };
                sure || !says_me(&left_out)
            });
            for (_, query) in &mut filters {
                *query = query.with_me(&own);
            }
        }
        if filters.is_empty() {
            return None;
        }
        Some((
            Judge {
                filters,
                names,
                places: OnceCell::new(),
            },
            kept,
        ))
    }

    fn label(&self) -> impl Fn(&str) -> Option<String> + '_ {
        |name: &str| {
            let name = name.to_lowercase();
            self.names
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, id)| id.clone())
        }
    }

    /// When the oldest filter was made (ms), the clocks' slack before it: no filter looks at
    /// mail dated before.
    fn oldest(&self) -> i64 {
        let made = self.filters.iter().map(|(f, _)| f.made_ms).min();
        made.unwrap_or(0) - CLOCKS_MS
    }

    /// The filters a probe matches; `None` when one could match and the probe cannot tell.
    /// `since`: the time the message is dated (`None`: it just arrived), so mail that came
    /// before a filter was made is left as it was.
    fn matched(&self, probe: &Probe, since: Option<i64>) -> Option<Vec<&Filter>> {
        let label = self.label();
        let mut matched = Vec::new();
        for (filter, query) in &self.filters {
            if !filter.applies_since(since) {
                continue;
            }
            match probe.matches(query, &label) {
                Some(true) => matched.push(filter),
                Some(false) => {}
                None => return None,
            }
        }
        Some(matched)
    }

    /// The message itself. Blocking (network).
    fn read(client: &mail::Client, new: &New) -> Result<Option<Message>> {
        if mail::is_message_row(&new.id) {
            return client.message(&new.id).map(Some);
        }
        let messages = client.thread(&new.id)?;
        Ok(messages.into_iter().rev().find(|m| !m.own_copy && !m.draft))
    }

    /// Judges one message, reading it whole when its row cannot tell (while `reads`
    /// lasts), and applies what matched to it. `arrived`: it just came (`screen`),
    /// whatever date it says; else it is judged by its date.
    fn judge(&self, client: &mail::Client, new: &New, arrived: bool, reads: &mut usize) -> Judged {
        let unsettled = Judged {
            tell: true,
            settled: false,
            acted: false,
        };
        let left = Judged {
            tell: true,
            settled: true,
            acted: false,
        };
        let since = (!arrived).then_some(new.received());
        let matched = match self.matched(&Probe::row(&new.row), since) {
            Some(matched) => matched,
            None => {
                if *reads == 0 {
                    return unsettled;
                }
                *reads -= 1;
                let Ok(message) = Judge::read(client, new) else {
                    return unsettled;
                };
                let Some(message) = message else {
                    return left;
                };
                let probe = Probe::message(&message, &new.row);
                let label = self.label();
                self.filters
                    .iter()
                    .filter(|(f, _)| f.applies_since(since))
                    .filter(|(_, q)| probe.matches(q, &label) == Some(true))
                    .map(|(f, _)| f)
                    .collect()
            }
        };
        let places = if matched.iter().any(|f| f.places().next().is_some()) {
            let places = self.places.get_or_init(|| places_now(client).ok());
            if places.is_none() {
                return unsettled;
            }
            places.as_deref()
        } else {
            None
        };
        let plan = Plan::of(matched, places);
        if plan.is_empty() {
            return left;
        }
        let done = plan.apply(client, &new.id);
        if done.is_err() {
            eprintln!("nimbra: a filter could not change a message");
        }
        // What could not be done leaves it in the inbox: told about as any new mail.
        Judged {
            tell: done.is_err() || plan.notifies(),
            settled: done.is_ok(),
            acted: done.is_ok(),
        }
    }
}

/// What judging a message came to.
struct Judged {
    /// Still worth telling about: left in the inbox, unread.
    tell: bool,
    /// Judged for good (`false`: unknown or not done, tried again later).
    settled: bool,
    /// A filter changed it.
    acted: bool,
}

/// Filters new mail (conversations that just got some, as `rows`, with their ids): gives
/// back the ids of those still worth telling about. Blocking (network: the changes, the
/// messages' rows of conversations with several, and reading a message a filter's words or
/// recipients need).
pub fn screen(client: &mail::Client, store: &Store, rows: Vec<(String, Summary)>) -> Vec<String> {
    let Some((judge, kept)) = Judge::load(client, store) else {
        return rows.into_iter().map(|(id, _)| id).collect();
    };
    let new = new_messages(client, &kept, rows.iter().map(|(_, thread)| thread));
    let mut reads = SCREEN_READS;
    let mut handled = Vec::new();
    let told = rows
        .into_iter()
        .filter(|(_, thread)| {
            let Some(Some(messages)) = new.get(&thread.id) else {
                return true;
            };
            let mut judged_any = false;
            let mut tell = false;
            for message in messages {
                // The newest is what just came, whatever its date says. One before it came
                // with it, or was there before the filters were.
                let arrived = message.newest;
                if !arrived && message.received() < judge.oldest() {
                    continue;
                }
                let judged = judge.judge(client, message, arrived, &mut reads);
                if judged.settled {
                    handled.push(message.key.clone());
                }
                judged_any = true;
                // One read before is no news.
                tell |= judged.tell && (arrived || message.row.unread);
            }
            tell || !judged_any
        })
        .map(|(id, _)| id)
        .collect();
    remember(store, handled, None);
    told
}

/// Once a session for each account: filters the inbox's mail that arrived since the last
/// whole sweep (while Nimbra was closed). Mail the inbox leaves out (`blocking::Screen`) is
/// left alone; what waits in the Screener is filtered by the first sweep after its sender
/// is let in, so an app calls this then too. Gives back how many conversations a filter changed. Blocking (network, in
/// the background: the inbox's pages back to then, then as `screen`).
pub fn sweep(client: &mail::Client, store: &Store) -> usize {
    crate::quota::background(|| sweep_inbox(client, store))
}

fn sweep_inbox(client: &mail::Client, store: &Store) -> usize {
    let Some((judge, kept)) = Judge::load(client, store) else {
        return 0;
    };
    let now = chrono::Utc::now().timestamp_millis();
    let since = (kept.swept_ms - LOOK_BACK_MS)
        .max(judge.oldest())
        .max(if kept.swept_ms > 0 {
            now - FURTHEST_MS
        } else {
            0
        });
    let screen = crate::blocking::Screen::load(store);
    let received = |thread: &Summary| thread.received_ms.unwrap_or(thread.timestamp_ms);
    let mut threads = Vec::new();
    let mut page: Option<String> = None;
    // Whether all of it was seen and settled.
    let mut whole = false;
    for _ in 0..SWEEP_PAGES {
        let Ok((listed, next)) =
            client.threads_page(mail::View::Inbox, None, SWEEP_PAGE, page.as_deref())
        else {
            break;
        };
        let past = listed.last().is_some_and(|t| received(t) < since);
        threads.extend(listed);
        page = next;
        if past || page.is_none() {
            whole = true;
            break;
        }
    }
    threads.retain(|t| received(t) >= since);
    // The next looks as far back as the oldest that waits: it may be let in by then.
    let held = threads.iter().filter(|t| screen.gate.holds(t));
    let covered = held.map(received).fold(now, i64::min);
    threads.retain(|t| !screen.hides(t));
    let new = new_messages(client, &kept, threads.iter());
    let mut reads = READ_AT_MOST;
    let mut handled = Vec::new();
    let mut changed = 0;
    for thread in &threads {
        let Some(Some(messages)) = new.get(&thread.id) else {
            whole = false;
            continue;
        };
        let mut acted = false;
        for message in messages.iter().filter(|m| m.received() >= since) {
            let judged = judge.judge(client, message, false, &mut reads);
            if judged.settled {
                handled.push(message.key.clone());
            } else {
                whole = false;
            }
            acted |= judged.acted;
        }
        changed += usize::from(acted);
    }
    // Only when all of it was settled: else the next looks as far back as this one.
    remember(store, handled, whole.then_some(covered));
    changed
}

fn remember(store: &Store, handled: Vec<String>, swept_ms: Option<i64>) {
    if handled.is_empty() && swept_ms.is_none() {
        return;
    }
    let saved = store.update(KEY, |kept: &mut Kept| {
        for key in &handled {
            if !kept.handled.contains(key) {
                kept.handled.push_back(key.clone());
            }
        }
        while kept.handled.len() > HANDLED {
            kept.handled.pop_front();
        }
        if let Some(ms) = swept_ms {
            kept.swept_ms = ms;
        }
    });
    if saved.is_err() {
        eprintln!("nimbra: could not save what the filters did");
    }
}

/// Does a filter to mail already there ("also to the ones that match now"): what it
/// does, to each row given, as the app's own actions do, with its label or folder skipped
/// when gone. A message's row (`mail::message_row`, as `messages_page` lists them) is that
/// message alone; a thread's is its whole conversation, the user's own mail in it too.
/// Gives back how many it changed. Blocking (network, in the background: the labels, then
/// a change or two for every few hundred where the server takes them together, else for
/// each).
pub fn apply_to(client: &mail::Client, _store: &Store, filter: &Filter, rows: &[String]) -> usize {
    crate::quota::background(|| {
        let places = if filter.places().next().is_some() {
            let Ok(places) = places_now(client) else {
                return 0;
            };
            Some(places)
        } else {
            None
        };
        let plan = Plan::of([filter], places.as_deref());
        if plan.is_empty() {
            return 0;
        }
        rows.chunks(APPLY_CHUNK)
            .map(|ids| plan.apply_many(client, ids))
            .sum()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::Provider;
    use crate::testing::Fake;
    use std::sync::Arc;

    fn account() -> (Arc<Fake>, Arc<mail::Client>, Store) {
        let fake = Fake::new("me@example.com");
        let client: Arc<mail::Client> = fake.clone();
        (fake, client, Store::temp())
    }

    /// Saves a filter made long ago, so the fake's old mail is new to it.
    fn add(store: &Store, query: &str, set: impl FnOnce(&mut Filter)) -> Filter {
        let mut filter = Filter {
            query: query.into(),
            ..Filter::default()
        };
        set(&mut filter);
        let saved = save(store, filter).unwrap();
        store
            .update(KEY, |kept: &mut Kept| {
                for f in &mut kept.filters {
                    f.made_ms = 0;
                }
            })
            .unwrap();
        saved
    }

    fn fresh(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn new_mail_that_matches_is_filed_and_never_notifies() {
        let (fake, client, store) = account();
        let label = fake.create_label("Deliveries").unwrap().id;
        add(&store, "from:parcel", |f| {
            f.archive = true;
            f.read = true;
            f.labels = vec![label.clone()];
        });
        fake.add(Fake::thread("parcel", &["INBOX", "UNREAD"], 5));
        fake.add(Fake::thread("ana", &["INBOX", "UNREAD"], 6));
        let told = crate::blocking::screen(&*client, &store, fresh(&["parcel", "ana"]));
        assert_eq!(told, ["ana"]);
        assert_eq!(fake.labels_of("parcel"), [label]);
        assert_eq!(fake.labels_of("ana"), ["INBOX", "UNREAD"]);
    }

    #[test]
    fn a_label_or_a_star_alone_leaves_it_new_mail_worth_telling_about() {
        let (fake, client, store) = account();
        let label = fake.create_label("Family").unwrap().id;
        add(&store, "from:mum", |f| {
            f.labels = vec![label.clone()];
            f.star = true;
        });
        fake.add(Fake::thread("mum", &["INBOX", "UNREAD"], 5));
        assert_eq!(
            crate::blocking::screen(&*client, &store, fresh(&["mum"])),
            ["mum"]
        );
        let labels = fake.labels_of("mum");
        assert!(labels.contains(&label) && labels.contains(&"STARRED".into()));
        assert!(labels.contains(&"INBOX".into()));
    }

    #[test]
    fn each_message_is_filtered_once_so_one_put_back_stays() {
        let (fake, client, store) = account();
        add(&store, "from:news", |f| f.archive = true);
        let mut news = Fake::thread("news", &["INBOX", "UNREAD"], 5);
        news.message_ids = vec!["a@news".into()];
        fake.add(news.clone());
        crate::blocking::screen(&*client, &store, fresh(&["news"]));
        assert_eq!(fake.labels_of("news"), ["UNREAD"]);
        // The user moves it back: the same message arriving again is left.
        fake.add(news.clone());
        assert_eq!(
            crate::blocking::screen(&*client, &store, fresh(&["news"])),
            ["news"]
        );
        assert_eq!(fake.labels_of("news"), ["INBOX", "UNREAD"]);
        assert_eq!(sweep(&*client, &store), 0);
    }

    /// The labels of one message of a conversation made with `add_message`.
    fn message_labels(fake: &Fake, thread: &str, message: &str) -> Vec<String> {
        let id = mail::message_row_id(thread, message);
        let found = fake.messages_of(thread).into_iter().find(|m| m.id == id);
        found.expect("the message").labels
    }

    #[test]
    fn a_filter_changes_the_message_it_matches_never_its_conversation() {
        let (fake, client, store) = account();
        add(&store, "from:bot", |f| f.trash = true);
        fake.add_message("t", "boss", &["INBOX"], 5);
        fake.add_message("t", "mine", &["SENT"], 6);
        fake.add_message("t", "bot", &["INBOX", "UNREAD"], 7);
        assert!(crate::blocking::screen(&*client, &store, fresh(&["t"])).is_empty());
        assert_eq!(message_labels(&fake, "t", "boss"), ["INBOX"]);
        assert_eq!(message_labels(&fake, "t", "mine"), ["SENT"]);
        assert!(message_labels(&fake, "t", "bot").contains(&"TRASH".into()));
    }

    #[test]
    fn every_new_message_of_a_conversation_is_judged_and_none_twice() {
        let (fake, client, store) = account();
        add(&store, "from:boss", |f| f.star = true);
        // Two came together, and the user answered from elsewhere.
        fake.add_message("t", "boss", &["INBOX", "UNREAD"], 5);
        fake.add_message("t", "ana", &["INBOX", "UNREAD"], 6);
        fake.add_message("t", "mine", &["SENT"], 7);
        assert_eq!(
            crate::blocking::screen(&*client, &store, fresh(&["t"])),
            ["t"]
        );
        assert!(message_labels(&fake, "t", "boss").contains(&"STARRED".into()));
        assert!(!message_labels(&fake, "t", "ana").contains(&"STARRED".into()));
        // Its star taken off, it stays off when the conversation gets another.
        let boss = mail::message_row_id("t", "boss");
        client.change(&boss, Change::Unstar).unwrap();
        fake.add_message("t", "bo", &["INBOX", "UNREAD"], 8);
        crate::blocking::screen(&*client, &store, fresh(&["t"]));
        assert!(!message_labels(&fake, "t", "boss").contains(&"STARRED".into()));
    }

    #[test]
    fn a_message_filtered_alone_is_not_filtered_again_once_others_join_it() {
        let (fake, client, store) = account();
        add(&store, "from:first", |f| f.star = true);
        fake.add_message("t", "first", &["INBOX", "UNREAD"], 5);
        crate::blocking::screen(&*client, &store, fresh(&["t"]));
        client.change("t", Change::Unstar).unwrap();
        fake.add_message("t", "second", &["INBOX", "UNREAD"], 6);
        crate::blocking::screen(&*client, &store, fresh(&["t"]));
        assert!(!message_labels(&fake, "t", "first").contains(&"STARRED".into()));
    }

    #[test]
    fn an_older_message_is_not_taken_for_new_once_the_newest_was_judged() {
        let (fake, client, store) = account();
        // Made now, long after the first message.
        let filter = Filter {
            query: "from:first".into(),
            trash: true,
            ..Filter::default()
        };
        save(&store, filter).unwrap();
        fake.add_message("t", "first", &["INBOX", "UNREAD"], 5);
        fake.add_message("t", "second", &["INBOX", "UNREAD"], 6);
        // Told of twice, as when it is marked unread again.
        for _ in 0..2 {
            assert_eq!(
                crate::blocking::screen(&*client, &store, fresh(&["t"])),
                ["t"]
            );
        }
        assert!(fake.asked().is_empty());
    }

    #[test]
    fn a_message_filed_elsewhere_is_left_though_its_conversation_is_in_the_inbox() {
        let (fake, client, store) = account();
        add(&store, "from:list", |f| f.trash = true);
        fake.add_message("t", "ana", &["INBOX"], 5);
        fake.add_message("t", "list", &["Label_1", "UNREAD"], 6);
        crate::blocking::screen(&*client, &store, fresh(&["t"]));
        assert_eq!(message_labels(&fake, "t", "list"), ["Label_1", "UNREAD"]);
    }

    #[test]
    fn a_conversation_whose_messages_cannot_be_told_apart_is_left_for_later() {
        let (fake, client, store) = account();
        add(&store, "from:bot", |f| f.trash = true);
        fake.add_message("t", "ana", &["INBOX"], 5);
        fake.add_message("t", "bot", &["INBOX", "UNREAD"], 6);
        let fail = &fake.message_rows_fail;
        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            crate::blocking::screen(&*client, &store, fresh(&["t"])),
            ["t"]
        );
        assert!(fake.asked().is_empty());
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(sweep(&*client, &store), 1);
        assert!(message_labels(&fake, "t", "bot").contains(&"TRASH".into()));
        assert_eq!(message_labels(&fake, "t", "ana"), ["INBOX"]);
    }

    #[test]
    fn me_is_the_accounts_address_not_a_word() {
        let (fake, client, store) = account();
        // The fake's mail is to me@example.com, and "james" has "me" in it.
        add(&store, "from:example.com -to:me", |f| f.trash = true);
        add(&store, "from:me", |f| f.star = true);
        fake.add(Fake::thread("james", &["INBOX", "UNREAD"], 5));
        crate::blocking::screen(&*client, &store, fresh(&["james"]));
        assert!(fake.asked().is_empty(), "{:?}", fake.asked());
    }

    #[test]
    fn what_a_filter_leaves_out_is_never_trashed() {
        let (fake, client, store) = account();
        add(
            &store,
            "from:example.com -subject:keep -\"body of held\"",
            |f| f.trash = true,
        );
        for id in ["keep", "held", "junk"] {
            fake.add(Fake::thread(id, &["INBOX", "UNREAD"], 5));
        }
        crate::blocking::screen(&*client, &store, fresh(&["keep", "held", "junk"]));
        assert_eq!(fake.labels_of("keep"), ["INBOX", "UNREAD"]);
        assert_eq!(fake.labels_of("held"), ["INBOX", "UNREAD"]);
        assert!(fake.labels_of("junk").contains(&"TRASH".into()));
    }

    #[test]
    fn a_label_that_is_gone_from_a_search_never_counts_as_not_in_it() {
        let (fake, client, store) = account();
        add(&store, "from:shop -in:Keep", |f| f.trash = true);
        fake.add(Fake::thread("shop", &["INBOX", "UNREAD"], 5));
        crate::blocking::screen(&*client, &store, fresh(&["shop"]));
        assert!(fake.asked().is_empty());
    }

    #[test]
    fn a_text_that_cannot_be_read_changes_nothing_and_is_tried_again() {
        let (fake, client, store) = account();
        add(&store, "body", |f| f.trash = true);
        fake.add(Fake::thread("a", &["INBOX", "UNREAD"], 5));
        let row = client.summary("a", false).unwrap();
        let offline = &fake.offline;
        offline.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(screen(&*client, &store, vec![("a".into(), row)]), ["a"]);
        assert!(fake.asked().is_empty() && load(&store).handled.is_empty());
        offline.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(sweep(&*client, &store), 1);
    }

    #[test]
    fn what_a_sweep_had_no_reads_left_for_is_done_by_the_next() {
        let (fake, client, store) = account();
        add(&store, "body", |f| f.trash = true);
        for i in 0..60 {
            fake.add(Fake::thread(&format!("t{i}"), &["INBOX", "UNREAD"], i + 1));
        }
        assert_eq!(sweep(&*client, &store), READ_AT_MOST);
        assert_eq!(load(&store).swept_ms, 0);
        assert_eq!(sweep(&*client, &store), 10);
        assert!(load(&store).swept_ms > 0);
    }

    #[test]
    fn a_sweep_looks_past_the_first_page_and_at_mail_dated_before_the_last() {
        let (fake, client, store) = account();
        add(&store, "from:example.com", |f| f.read = true);
        let now = chrono::Utc::now().timestamp_millis();
        for i in 0..250 {
            fake.add(Fake::thread(
                &format!("t{i}"),
                &["INBOX", "UNREAD"],
                now - i,
            ));
        }
        assert_eq!(sweep(&*client, &store), 250);
        // Delivered after that sweep, dated an hour before it.
        fake.add(Fake::thread(
            "late",
            &["INBOX", "UNREAD"],
            now - 60 * 60 * 1000,
        ));
        assert_eq!(sweep(&*client, &store), 1);
    }

    #[test]
    fn a_newer_filter_leaves_mail_an_older_one_still_looks_at() {
        let (fake, client, store) = account();
        add(&store, "zebra", |f| f.star = true); // old, and needs the text read
        for query in ["body", "from:a@example.com"] {
            let filter = Filter {
                query: query.into(),
                trash: true,
                ..Filter::default()
            };
            save(&store, filter).unwrap();
        }
        fake.add(Fake::thread("a", &["INBOX", "UNREAD"], 5));
        assert_eq!(sweep(&*client, &store), 0);
        assert_eq!(fake.labels_of("a"), ["INBOX", "UNREAD"]);
    }

    #[test]
    fn a_sweep_leaves_what_the_inbox_leaves_out() {
        let (fake, client, store) = account();
        add(&store, "from:bad", |f| f.archive = true);
        crate::blocking::set(&store, "bad@example.com", true).unwrap();
        fake.add(Fake::thread("bad", &["INBOX", "UNREAD"], 5));
        assert_eq!(sweep(&*client, &store), 0);
        assert!(fake.asked().is_empty());
    }

    #[test]
    fn mail_waiting_in_the_screener_is_filtered_once_its_sender_is_let_in() {
        let (fake, client, store) = account();
        add(&store, "from:example.com", |f| f.archive = true);
        let day = DAY_MS;
        let now = chrono::Utc::now().timestamp_millis();
        crate::screener::set_on(&store, true, now - 10 * day).unwrap();
        // Held for days, longer than a sweep looks back by itself.
        fake.add(Fake::thread("new", &["INBOX", "UNREAD"], now - 5 * day));
        assert!(crate::blocking::screen(&*client, &store, fresh(&["new"])).is_empty());
        for _ in 0..3 {
            assert_eq!(sweep(&*client, &store), 0);
        }
        assert!(fake.asked().is_empty(), "{:?}", fake.asked());
        crate::screener::allow(&store, "new@example.com").unwrap();
        assert_eq!(sweep(&*client, &store), 1);
        assert_eq!(fake.labels_of("new"), ["UNREAD"]);
        assert!(load(&store).swept_ms >= now);
    }

    #[test]
    fn text_cut_short_does_not_say_a_word_is_missing() {
        let row = Fake::thread("a", &["INBOX"], 5);
        let (fake, client, _) = account();
        fake.add(row.clone());
        let mut message = client.thread("a").unwrap().remove(0);
        let query = Query::parse("from:a -receipt").unwrap();
        let none = |_: &str| None;
        assert_eq!(
            Probe::message(&message, &row).matches(&query, &none),
            Some(true)
        );
        let blocks = message.blocks.clone();
        message.blocks = crate::rich::from_html(&"<p>word</p>".repeat(700));
        assert_eq!(Probe::message(&message, &row).matches(&query, &none), None);
        // Nor does mail this device cannot decrypt.
        message.blocks = blocks;
        message.security.encryption = crate::protection::Encryption::Locked;
        assert_eq!(Probe::message(&message, &row).matches(&query, &none), None);
    }

    #[test]
    fn the_users_own_reply_and_mail_outside_the_inbox_are_left() {
        let (fake, client, store) = account();
        add(&store, "subject:Subject", |f| f.archive = true);
        let mut mine = Fake::thread("mine", &["INBOX", "SENT"], 5);
        mine.message_labels = vec![vec!["INBOX".into()], vec!["SENT".into()]];
        fake.add(mine);
        fake.add(Fake::thread("filed", &["Label_9", "UNREAD"], 5));
        crate::blocking::screen(&*client, &store, fresh(&["mine", "filed"]));
        assert!(fake.asked().is_empty(), "{:?}", fake.asked());
    }

    #[test]
    fn a_sweep_leaves_mail_from_before_the_filter_but_new_mail_is_new_whatever_its_date() {
        let (fake, client, store) = account();
        save(
            &store,
            Filter {
                query: "from:old".into(),
                archive: true,
                ..Filter::default()
            },
        )
        .unwrap();
        fake.add(Fake::thread("old", &["INBOX", "UNREAD"], 5));
        assert_eq!(sweep(&*client, &store), 0);
        assert!(fake.asked().is_empty());
        // Arriving now, though its sender's clock dated it long ago.
        fake.add(Fake::thread("old2", &["INBOX", "UNREAD"], 5));
        assert!(crate::blocking::screen(&*client, &store, fresh(&["old2"])).is_empty());
    }

    #[test]
    fn words_in_the_text_and_recipients_read_the_message_only_when_needed() {
        let (fake, client, store) = account();
        add(&store, "\"body of words\"", |f| f.star = true);
        fake.add(Fake::thread("words", &["INBOX", "UNREAD"], 5));
        fake.add(Fake::thread("other", &["INBOX", "UNREAD"], 5));
        crate::blocking::screen(&*client, &store, fresh(&["words", "other"]));
        assert!(fake.labels_of("words").contains(&"STARRED".into()));
        assert!(!fake.labels_of("other").contains(&"STARRED".into()));

        // A word the subject already has settles it without reading.
        let (fake, client, store) = account();
        add(&store, "subject", |f| f.star = true);
        fake.add(Fake::thread("s", &["INBOX", "UNREAD"], 5));
        crate::blocking::screen(&*client, &store, fresh(&["s"]));
        assert_eq!(fake.downloaded.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(fake.labels_of("s").contains(&"STARRED".into()));

        // To: the fake's mail is to me.
        let (fake, client, store) = account();
        add(&store, "to:me@example.com", |f| f.read = true);
        add(&store, "to:someone@else.example", |f| f.star = true);
        fake.add(Fake::thread("to", &["INBOX", "UNREAD"], 5));
        crate::blocking::screen(&*client, &store, fresh(&["to"]));
        assert_eq!(fake.labels_of("to"), ["INBOX"]);
    }

    #[test]
    fn several_filters_add_up_trash_wins_and_one_folder_moves() {
        let a = Filter {
            labels: vec!["A".into()],
            archive: true,
            ..Filter::default()
        };
        let b = Filter {
            labels: vec!["B".into()],
            read: true,
            ..Filter::default()
        };
        let plan = Plan::of([&a, &b], None);
        assert_eq!(plan.labels, ["A", "B"]);
        assert!(plan.archive && plan.read && !plan.notifies());

        let one = Filter {
            move_to: Some("Work".into()),
            ..Filter::default()
        };
        let two = Filter {
            move_to: Some("Later".into()),
            ..Filter::default()
        };
        assert_eq!(Plan::of([&one, &two], None).folder.as_deref(), Some("Work"));

        let trash = Filter {
            trash: true,
            ..Filter::default()
        };
        let (fake, client, _) = account();
        fake.add(Fake::thread("t", &["INBOX", "UNREAD"], 1));
        Plan::of([&a, &trash], None).apply(&*client, "t").unwrap();
        assert_eq!(fake.asked(), [("t".to_string(), "Trash".to_string())]);
    }

    #[test]
    fn a_folder_move_leaves_the_inbox_in_one_change_after_the_star() {
        let (fake, client, _) = account();
        fake.add(Fake::thread("t", &["INBOX", "UNREAD"], 1));
        let filter = Filter {
            move_to: Some("Work".into()),
            star: true,
            read: true,
            ..Filter::default()
        };
        Plan::of([&filter], None).apply(&*client, "t").unwrap();
        let asked: Vec<String> = fake.asked().into_iter().map(|(_, a)| a).collect();
        assert_eq!(
            asked,
            ["Star", "relabel +[\"Work\"] -[\"INBOX\", \"UNREAD\"]"]
        );
    }

    #[test]
    fn a_filter_kept_with_one_label_reads_as_a_list() {
        let old: Filter =
            serde_json::from_str(r#"{"id":"f1","query":"from:a","label":"L"}"#).unwrap();
        assert_eq!(old.labels, ["L"]);
        let none: Filter = serde_json::from_str(r#"{"id":"f1","query":"a","label":null}"#).unwrap();
        assert!(none.labels.is_empty());
        let back: Filter = serde_json::from_str(&serde_json::to_string(&old).unwrap()).unwrap();
        assert_eq!(back, old);
    }

    #[test]
    fn a_label_that_is_gone_is_skipped_and_a_move_to_it_stays_in_the_inbox() {
        let gone = Filter {
            move_to: Some("Old".into()),
            labels: vec!["Gone".into()],
            ..Filter::default()
        };
        let known = vec!["Work".to_string()];
        assert!(Plan::of([&gone], Some(&known)).is_empty());
        let mixed = Filter {
            move_to: Some("Old".into()),
            read: true,
            ..Filter::default()
        };
        let plan = Plan::of([&mixed], Some(&known));
        assert!(plan.folder.is_none() && plan.read && !plan.archive);
    }

    #[test]
    fn a_filter_must_match_something_and_do_something() {
        let store = Store::temp();
        let refused = |query: &str, act: bool| {
            save(
                &store,
                Filter {
                    query: query.into(),
                    star: act,
                    ..Filter::default()
                },
            )
            .is_err()
        };
        assert!(refused("", true));
        assert!(refused("-from:a", true));
        assert!(refused("from:a", false));
        assert!(!refused("from:a -subject:b", true));
        // What all new mail matches, or could never be judged here.
        for query in [
            "in:inbox",
            "in:anywhere",
            "is:unread",
            "x OR -x",
            "after:2020-01-01",
        ] {
            assert!(refused(query, true), "{query}");
        }
        assert!(refused("from:a larger:5M", true));
        let within = Filter {
            query: "from:a in:inbox".into(),
            ..Filter::default()
        };
        assert!(within.search().is_ok());
        // Trash leaves nothing else to move.
        let saved = save(
            &store,
            Filter {
                query: "x".into(),
                trash: true,
                archive: true,
                move_to: Some("W".into()),
                ..Filter::default()
            },
        )
        .unwrap();
        assert!(!saved.archive && saved.move_to.is_none());
        // Edits keep their place, id and time; deletes and reorders by id.
        let mut edited = saved.clone();
        edited.query = "y".into();
        save(&store, edited).unwrap();
        let kept = list(&store);
        assert_eq!(
            (kept.len(), kept[1].query.as_str(), kept[1].made_ms),
            (2, "y", saved.made_ms)
        );
        reorder(&store, &saved.id, 0).unwrap();
        assert_eq!(list(&store)[0].id, saved.id);
        delete(&store, &saved.id).unwrap();
        assert_eq!(list(&store).len(), 1);
    }

    #[test]
    fn nothing_is_asked_while_the_account_has_no_filters() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("ana", &["INBOX", "UNREAD"], 1));
        fake.offline
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            crate::blocking::screen(&*client, &store, fresh(&["ana"])),
            ["ana"]
        );
        assert_eq!(sweep(&*client, &store), 0);
    }

    #[test]
    fn a_change_that_fails_is_told_about_and_tried_again() {
        let (fake, client, store) = account();
        add(&store, "from:parcel", |f| f.archive = true);
        fake.add(Fake::thread("parcel", &["INBOX", "UNREAD"], 5));
        fake.refused_threads.lock().unwrap().push("parcel".into());
        assert_eq!(
            crate::blocking::screen(&*client, &store, fresh(&["parcel"])),
            ["parcel"]
        );
        assert_eq!(fake.labels_of("parcel"), ["INBOX", "UNREAD"]);
        fake.refused_threads.lock().unwrap().clear();
        assert_eq!(sweep(&*client, &store), 1);
        assert_eq!(fake.labels_of("parcel"), ["UNREAD"]);
    }

    #[test]
    fn a_sweep_catches_up_on_mail_that_came_while_closed_once() {
        let (fake, client, store) = account();
        add(&store, "from:a@example.com", |f| f.read = true);
        fake.add(Fake::thread("a", &["INBOX", "UNREAD"], 5));
        fake.add(Fake::thread("b", &["INBOX", "UNREAD"], 6));
        assert_eq!(sweep(&*client, &store), 1);
        assert_eq!(fake.labels_of("a"), ["INBOX"]);
        fake.add(Fake::thread("a", &["INBOX", "UNREAD"], 5));
        assert_eq!(sweep(&*client, &store), 0, "looked at once");
    }

    #[test]
    fn apply_to_does_a_filter_to_conversations_already_there() {
        let (fake, client, store) = account();
        fake.add(Fake::thread("x", &["INBOX", "UNREAD"], 5));
        fake.add(Fake::thread("y", &["INBOX", "UNREAD"], 5));
        let filter = Filter {
            query: "q".into(),
            archive: true,
            ..Filter::default()
        };
        assert_eq!(apply_to(&*client, &store, &filter, &fresh(&["x", "y"])), 2);
        assert_eq!(fake.labels_of("y"), ["UNREAD"]);
    }
}
