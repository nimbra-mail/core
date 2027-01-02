//! The mailing lists the kept mail comes from, for a page of the user's subscriptions: an
//! index of the messages that say how to leave their list, and of the messages the user
//! opened. Filled as messages are kept (`put_lists`), and from what was kept before
//! it, once (`MailStore::settle_lists`), as the files' index is.
//!
//! Read is not opened: a newsletter marked read from the list, or by a filter, was not.
//! Openings are counted from the day this index was made (`MailStore::opens_since`), and of
//! mail from before it only one still unread is known (not to have been).

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension as _, Transaction, params};

use super::files::SETTLED_AT_ONCE;
use super::{Content, MailStore, get_value, now_ms, packed, set_value};
use crate::listing::Header;
use crate::mail::{self, Authenticity};
use crate::rich::Block;
use crate::scam;
use crate::sorting;

const LISTS_SETTLED: &str = "lists_settled";
const LISTS_SETTLED_TO: &str = "lists_settled_to";
/// How long an opening is kept: longer than subscriptions are looked for.
const OPENS_KEPT_MS: i64 = 400 * 24 * 3_600_000;
/// The state key of when openings began to be counted.
const OPENS_SINCE: &str = "opens_since";

/// Adds the `lists` and `opens` tables, which older versions do not name: the database
/// still opens in them. `opens` goes by the provider's thread id, as a message can be opened
/// before it is kept, and by `opened_id`, `lists.opened` too.
pub(super) fn keep_lists(connection: &mut Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS lists (
           thread INTEGER NOT NULL REFERENCES threads (rowid) ON DELETE CASCADE,
           message TEXT NOT NULL,
           sender TEXT NOT NULL,
           address TEXT NOT NULL,
           unsubscribe TEXT NOT NULL,
           one_click INTEGER NOT NULL,
           reply INTEGER NOT NULL,
           timestamp_ms INTEGER NOT NULL,
           opened TEXT NOT NULL,
           vouched INTEGER NOT NULL,
           receipt INTEGER NOT NULL,
           PRIMARY KEY (thread, message)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS lists_time ON lists (timestamp_ms);
         CREATE TABLE IF NOT EXISTS opens (
           thread TEXT NOT NULL,
           message TEXT NOT NULL,
           at_ms INTEGER NOT NULL,
           PRIMARY KEY (thread, message)
         ) WITHOUT ROWID;",
    )?;
    if get_value::<i64>(connection, OPENS_SINCE)?.is_none() {
        let tx = connection.transaction()?;
        set_value(&tx, OPENS_SINCE, &now_ms())?;
        tx.commit()?;
    }
    connection.execute(
        "DELETE FROM opens WHERE at_ms < ?1",
        [now_ms() - OPENS_KEPT_MS],
    )?;
    Ok(())
}

/// Forgets what was opened, with the mail it was (`MailStore::clear_soon`). Openings are
/// counted from now: the same mail downloaded again would look never opened.
pub(super) fn forget_opens(tx: &Transaction) -> Result<()> {
    tx.execute("DELETE FROM opens", [])?;
    set_value(tx, OPENS_SINCE, &now_ms())
}

/// A message of thread `id` was deleted, `left` stay: none of its links is offered until the
/// thread is read again.
pub(super) fn message_gone(tx: &Transaction, id: &str, left: usize) -> Result<()> {
    tx.prepare_cached(
        "DELETE FROM lists WHERE thread =
           (SELECT rowid FROM threads WHERE id = ?1 AND message_count > ?2)",
    )?
    .execute(params![id, left as i64])?;
    Ok(())
}

/// A thread's messages, each with what the index calls it: its key, or its place for one
/// kept before keys were.
fn messages(content: &Content) -> impl Iterator<Item = (String, &Header, &[Block], Option<&str>)> {
    std::iter::once((&content.header, &content.body[..], None))
        .chain(
            (content.earlier.iter().chain(&content.aside))
                .map(|m| (&m.header, &m.blocks[..], m.html.as_deref())),
        )
        .enumerate()
        .map(|(place, (header, blocks, html))| {
            let key = if header.key.is_empty() {
                format!("#{place}")
            } else {
                header.key.clone()
            };
            (key, header, blocks, html)
        })
}

/// What an opened message is known by: its Message-ID, as its key can change when it is
/// moved (IMAP's names its folder), or its key when it has none.
fn opened_id(header: &Header) -> &str {
    match header.message_id.trim() {
        "" => &header.key,
        id => id,
    }
}

/// Marks a store with nothing kept from before the index as all in it, as
/// `files::mark_settled` does.
pub(super) fn mark_settled(tx: &Transaction) -> Result<()> {
    set_value(tx, LISTS_SETTLED, &true)
}

/// Puts thread `rowid`'s messages that can be unsubscribed from in the index, in place of
/// what it had for it. Never a draft, the account's own, one in Trash or Spam (unless all
/// of them are, as for `files::put_files`: `subscriptions` hides those until the thread is
/// taken out), or one whose sender is known to be forged: its link would tell them the
/// address is read. One dated ahead counts as sent when it was first put in, not to stay
/// the latest, nor to look sent again each time its thread is kept.
pub(super) fn put_lists(tx: &Transaction, rowid: i64, content: &Content) -> Result<()> {
    let now = now_ms();
    let mut first_put: HashMap<String, i64> = HashMap::new();
    if messages(content).any(|(_, header, ..)| header.date_ms > now) {
        first_put = tx
            .prepare_cached("SELECT message, timestamp_ms FROM lists WHERE thread = ?1")?
            .query_map([rowid], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
    }
    tx.prepare_cached("DELETE FROM lists WHERE thread = ?1")?
        .execute([rowid])?;
    let listed = |h: &Header| h.unsubscribe.is_some() && !h.draft && !h.own_copy;
    if !messages(content).any(|(_, header, ..)| listed(header)) {
        return Ok(());
    }
    let subject: String = tx
        .prepare_cached("SELECT subject FROM threads WHERE rowid = ?1")?
        .query_row([rowid], |r| r.get(0))?;
    let receipt = sorting::about_own(&subject);
    let some_out = messages(content).any(|(_, h, ..)| !h.draft && h.bin.is_none());
    let mut insert = tx.prepare_cached(
        "INSERT OR IGNORE INTO lists (thread, message, sender, address, unsubscribe,
           one_click, reply, timestamp_ms, opened, vouched, receipt)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?;
    for (key, header, ..) in messages(content) {
        let address = header.from.address.trim().to_lowercase();
        let Some(link) = &header.unsubscribe else {
            continue;
        };
        if !listed(header)
            || (some_out && header.bin.is_some())
            || header.authenticity == Authenticity::Fail
            || address.is_empty()
        {
            continue;
        }
        let sent = if header.date_ms > now {
            first_put.get(&key).copied().unwrap_or(now)
        } else {
            header.date_ms
        };
        insert.execute(params![
            rowid,
            key,
            header.from.name,
            address,
            link,
            header.one_click,
            !header.references.is_empty(),
            sent,
            opened_id(header),
            header.authenticity == Authenticity::Pass,
            receipt,
        ])?;
    }
    Ok(())
}

/// A sender whose newsletters or offers the account gets (`MailStore::subscriptions`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Subscription {
    /// Its address, in lower case, and the name `message` came with.
    pub address: String,
    pub name: String,
    /// How many messages it sent in the time asked for.
    pub emails: usize,
    /// Those known to have been opened here or not, and those opened. One read on another
    /// device counts as not opened.
    pub counted: usize,
    pub opened: usize,
    pub latest_ms: i64,
    /// The way out (`mail::Message::unsubscribe`, `one_click`) of its latest message whose
    /// sender is vouched for, or of its latest when none is: anyone can write to the user
    /// in its name, with a link of their own.
    pub unsubscribe: String,
    pub one_click: bool,
    /// That message, and the conversation it is in (`MailStore::is_list_suspect`).
    pub message: String,
    pub thread: String,
    /// Its conversations still in the inbox, by the provider's id. Not one with someone
    /// else's messages too: putting it away would take those along.
    pub in_inbox: Vec<String>,
}

struct Listed {
    thread: String,
    subscription: Subscription,
    vouched: bool,
    receipt: bool,
    reply: bool,
    alone: bool,
    unread: bool,
    opened: bool,
    labels: String,
}

/// What a sender's messages say together.
#[derive(Default)]
struct Sender {
    subscription: Subscription,
    /// Whether its way out is a vouched message's.
    vouched: bool,
    /// Whether any of its messages can be left in one click.
    one_click: bool,
    replies: usize,
    offers: bool,
    discussion: bool,
}

impl MailStore {
    /// The senders of the newsletters and offers kept since `from_ms`, those with the most
    /// messages first. An unsubscribe link alone is not enough, as receipts and alerts
    /// carry one: the mail is in the newsletters' category, or can be left in one click as
    /// mail sent in bulk must. What the same sender writes about an order, a payment or a
    /// code is neither counted nor to be put away. Notifications that answer one another
    /// (an issue's, a discussion's) are not newsletters, nor is what is filed as a
    /// discussion, unless its sender offers one click: a `List-Id` alone files newsletters
    /// there too (`sorting::shape`). Mail kept before `Header::one_click` was read has none
    /// until its thread is read again. A conversation with any message in Trash or Spam is
    /// left out: which one it is, the thread's row does not say for sure. Blocking (disk).
    pub fn subscriptions(&self, from_ms: i64) -> Result<Vec<Subscription>> {
        self.read(move |db| {
            let since = get_value::<i64>(db, OPENS_SINCE)?.unwrap_or(i64::MAX);
            let mut statement = db.prepare_cached(
                "SELECT t.id, l.sender, l.address, l.unsubscribe, l.one_click, l.reply,
                   l.timestamp_ms, t.unread, t.labels, o.at_ms IS NOT NULL, l.message,
                   t.message_count = (SELECT count(*) FROM lists s
                     WHERE s.thread = l.thread AND s.address = l.address)
                   AND EXISTS (SELECT 1 FROM contents c WHERE c.thread = l.thread),
                   l.vouched, l.receipt
                 FROM lists l JOIN threads t ON t.rowid = l.thread
                 LEFT JOIN opens o ON o.thread = t.id AND o.message = l.opened
                 WHERE l.timestamp_ms >= ?1
                   AND t.labels NOT LIKE '%\"TRASH\"%' AND t.labels NOT LIKE '%\"SPAM\"%'
                 ORDER BY l.timestamp_ms DESC, l.thread DESC, l.message",
            )?;
            let rows = statement.query_map([from_ms], |r| {
                Ok(Listed {
                    thread: r.get(0)?,
                    subscription: Subscription {
                        name: r.get(1)?,
                        address: r.get(2)?,
                        unsubscribe: r.get(3)?,
                        one_click: r.get(4)?,
                        latest_ms: r.get(6)?,
                        message: r.get(10)?,
                        thread: r.get(0)?,
                        ..Default::default()
                    },
                    reply: r.get(5)?,
                    unread: r.get(7)?,
                    labels: r.get(8)?,
                    opened: r.get(9)?,
                    alone: r.get(11)?,
                    vouched: r.get(12)?,
                    receipt: r.get(13)?,
                })
            })?;
            let mut senders: HashMap<String, Sender> = HashMap::new();
            let mut threads = HashSet::new();
            for row in rows {
                let row = row?;
                let is = |label: &str| row.labels.contains(&format!("\"{label}\""));
                let sent = row.subscription.latest_ms;
                // Its thread is unread for its latest message.
                let latest = threads.insert(row.thread.clone());
                let known = row.opened || sent >= since || (latest && row.unread);
                let one_click = row.subscription.one_click;
                if row.receipt || (is("CATEGORY_UPDATES") && !one_click) {
                    continue;
                }
                let sender = senders
                    .entry(row.subscription.address.clone())
                    .or_insert_with(|| Sender {
                        subscription: row.subscription.clone(),
                        vouched: row.vouched,
                        ..Default::default()
                    });
                if row.vouched && !sender.vouched {
                    sender.vouched = true;
                    let all = &mut sender.subscription;
                    all.name = row.subscription.name;
                    all.unsubscribe = row.subscription.unsubscribe;
                    all.one_click = one_click;
                    all.message = row.subscription.message;
                    all.thread = row.subscription.thread;
                }
                sender.one_click |= one_click;
                sender.offers |= one_click || is("CATEGORY_PROMOTIONS");
                sender.discussion |= is("CATEGORY_FORUMS");
                sender.replies += usize::from(row.reply);
                let all = &mut sender.subscription;
                all.emails += 1;
                all.counted += usize::from(known);
                all.opened += usize::from(row.opened);
                if row.alone && is("INBOX") && !all.in_inbox.contains(&row.thread) {
                    all.in_inbox.push(row.thread);
                }
            }
            let mut found: Vec<_> = senders
                .into_values()
                .filter(|s| s.offers && (s.one_click || !s.discussion))
                .filter(|s| s.replies * 2 <= s.subscription.emails)
                .map(|s| s.subscription)
                .collect();
            found.sort_by(|a, b| (b.emails.cmp(&a.emails)).then_with(|| a.address.cmp(&b.address)));
            Ok(found)
        })
    }

    /// Whether a list's message (`Subscription::message`) is one the app warns about, as its
    /// reader does (`scam::Level::Strong`): leaving would tell a scammer the address reads
    /// its mail. Also when it is no longer kept to be checked. Blocking (disk).
    pub fn is_list_suspect(
        &self,
        thread: &str,
        message: &str,
        senders: &scam::Senders,
    ) -> Result<bool> {
        let kept: Option<(Vec<u8>, Option<String>, String)> = self.read(|db| {
            Ok(db
                .prepare_cached(
                    "SELECT c.data, c.html, t.subject FROM contents c
                     JOIN threads t ON t.rowid = c.thread WHERE t.id = ?1",
                )?
                .query_row([thread], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?)
        })?;
        let Some((data, latest_html, subject)) = kept else {
            return Ok(true);
        };
        let Ok((content, latest_html)) = packed::with_html::<Content>(&data, latest_html) else {
            return Ok(true);
        };
        // As the reader has it: an answer since put in Trash is none.
        let mine = std::iter::once(&content.header)
            .chain(content.earlier.iter().map(|m| &m.header))
            .filter(|h| h.own_copy || h.draft);
        let mut all = messages(&content).enumerate();
        let Some((place, (_, header, blocks, html))) = all.find(|(_, (key, ..))| key == message)
        else {
            return Ok(true);
        };
        let input = scam::Input {
            answered: scam::answered(&header.from.address, mine),
            subject: &subject,
            // The latest one's is kept beside the others.
            html: if place == 0 {
                latest_html.as_deref()
            } else {
                html
            },
            ..scam::Input::of_header(header, blocks)
        };
        let verdict = scam::check(&input, senders);
        Ok(verdict.is_some_and(|v| v.level == scam::Level::Strong))
    }

    /// Notes that the user opened `shown`, messages of a conversation (a row's id,
    /// `mail::thread_of_row`), now: those shown in full, not the ones folded to a line.
    pub fn note_opened_soon<'a>(&self, row: &str, shown: impl IntoIterator<Item = &'a Header>) {
        let (thread, at) = (mail::thread_of_row(row).to_string(), now_ms());
        let shown: Vec<String> = (shown.into_iter().map(opened_id))
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect();
        if shown.is_empty() {
            return;
        }
        self.write_soon(move |tx| {
            let mut note = tx.prepare_cached(
                "INSERT INTO opens (thread, message, at_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT (thread, message) DO UPDATE SET at_ms = excluded.at_ms",
            )?;
            for message in &shown {
                note.execute(params![thread, message, at])?;
            }
            Ok(())
        });
    }

    /// When openings began to be counted, in milliseconds since the epoch. Blocking (disk).
    pub fn opens_since(&self) -> Result<Option<i64>> {
        self.read(|db| get_value(db, OPENS_SINCE))
    }

    /// Puts up to `most` threads kept before the index was in it, as `settle_files` does;
    /// how many it read (none once all are). Blocking (disk).
    pub fn settle_lists(&self, most: usize) -> Result<usize> {
        self.write(move |tx| {
            if get_value::<bool>(tx, LISTS_SETTLED)?.is_some() {
                return Ok(0);
            }
            let from: i64 = get_value(tx, LISTS_SETTLED_TO)?.unwrap_or(0);
            let mut statement = tx.prepare_cached(
                "SELECT c.thread, c.data, t.id FROM contents c
                 JOIN threads t ON t.rowid = c.thread
                 WHERE c.thread > ?1 ORDER BY c.thread",
            )?;
            let mut kept = statement.query([from])?;
            let (mut read, mut bytes, mut last) = (0, 0, from);
            while read < most && bytes < SETTLED_AT_ONCE {
                let Some(row) = kept.next()? else {
                    set_value(tx, LISTS_SETTLED, &true)?;
                    return Ok(read);
                };
                last = row.get(0)?;
                let data: Vec<u8> = row.get(1)?;
                read += 1;
                bytes += data.len();
                if mail::is_message_row(&row.get::<_, String>(2)?) {
                    continue;
                }
                if let Ok(content) = packed::messages::<Content>(&data) {
                    put_lists(tx, last, &content)?;
                }
            }
            set_value(tx, LISTS_SETTLED_TO, &last)?;
            Ok(read)
        })
    }

    /// Whether every thread kept before the index was is in it (`settle_lists`). Blocking
    /// (disk).
    pub fn lists_settled(&self) -> Result<bool> {
        self.read(|db| Ok(get_value::<bool>(db, LISTS_SETTLED)?.is_some()))
    }
}
