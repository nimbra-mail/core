//! What the background fill (`backfill`) asks of the store: which threads still want their
//! messages, their rows, how far it is, and keeping what it read, in a lane behind every
//! other write (`lanes`).

use std::time::Instant;

use anyhow::Result;
use rusqlite::{Connection, Transaction, params};

use super::lanes::Lane;
use super::{
    Asked, Content, MailStore, Target, Words, all_mail_of, backfill, counts_sql, down_to_window,
    in_transaction, kept_row, mailboxes, put_data, target,
};
use crate::listing::{Row, Shared};

/// A thread's messages as the fill read them, ready to be written, and what its row said
/// then.
pub(super) struct Read {
    id: String,
    snippet: String,
    message_count: usize,
    /// Its latest message's time.
    newest_ms: Option<i64>,
    content: Content,
    /// `content`, as it is kept.
    data: Vec<u8>,
    html: Option<Shared<str>>,
    /// What its search entry has of them.
    words: Words,
}

impl Read {
    /// The messages of `row`, now that it has them (`Row::fill`), as listed in `listed`.
    pub(super) fn of(id: String, listed: &Row, row: Row) -> Result<Read> {
        let content = Content::of(&row);
        Ok(Read {
            id,
            snippet: listed.snippet.clone(),
            message_count: listed.message_count,
            newest_ms: listed.newest_ms,
            data: serde_json::to_vec(&content)?,
            words: Words::of(&content, row.html.as_deref()),
            content,
            html: row.html,
        })
    }

    pub(super) fn size(&self) -> usize {
        self.data.len() + self.html.as_ref().map_or(0, |html| html.len())
    }

    /// Whether its messages may still go beside `row`: the thread did not change since they
    /// were asked for (a draft saved again may change its time alone, `put_thread`), nor
    /// were its messages kept meanwhile. Asked in the write itself, as any write handed
    /// over since they were read may have landed before it.
    fn holds(&self, tx: &Transaction, row: &Target) -> Result<bool> {
        let as_listed = row.snippet == self.snippet
            && row.message_count == self.message_count as i64
            && self.newest_ms == Some(row.timestamp_ms);
        Ok(as_listed
            && !(row.kept && kept_row(tx, &self.id, None)?.is_some_and(|kept| kept.loaded)))
    }
}

/// Keeps what of `read` still holds (`Read::holds`), in the order of their rows, which is
/// the order the tables and the search index are written fastest in. How many it kept.
fn put_reads(tx: &Transaction, read: &[Read]) -> Result<usize> {
    let mut rows = Vec::with_capacity(read.len());
    for read in read {
        if let Some(row) = target(tx, &read.id)? {
            rows.push((row, read));
        }
    }
    rows.sort_by_key(|(row, _)| row.rowid);
    // Read twice, it is kept once.
    rows.dedup_by_key(|(row, _)| row.rowid);
    let mut kept = 0;
    for (row, read) in rows {
        if read.holds(tx, &row)? {
            put_data(
                tx,
                &read.id,
                row,
                &read.content,
                &read.data,
                read.html.as_deref(),
                &read.words,
            )?;
            kept += 1;
        }
    }
    Ok(kept)
}

/// `put_reads`, together: a write of its own for each thread writes several times as much
/// to the disk. One that cannot be kept does not take the ones before it along.
fn keep(connection: &mut Connection, read: &[Read]) -> Result<usize> {
    // One that panics fails as any other.
    let together = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        in_transaction(connection, |tx| put_reads(tx, read))
    }));
    if let Ok(Ok(kept)) = together {
        return Ok(kept);
    }
    let mut kept = 0;
    for read in read {
        kept += in_transaction(connection, |tx| put_reads(tx, std::slice::from_ref(read)))?;
    }
    Ok(kept)
}

/// Messages handed to the writer to be kept (`MailStore::keep_read_soon`). Dropped, they
/// are kept all the same, but nobody hears of a failure.
pub(super) struct Keeping(Option<Asked<usize>>);

impl Keeping {
    /// How many threads were kept with their messages, once written. Blocking (disk).
    pub(super) fn wait(self) -> Result<usize> {
        self.0.map_or(Ok(0), Asked::wait)
    }
}

/// What of All Mail the fill has listed (`Progress` says what each is): cheap to ask, and
/// asked before each step, as a relist can put a mailbox back to be checked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Listed {
    pub(super) listed: bool,
    pub(super) messages_listed: bool,
    pub(super) oldest_ms: Option<i64>,
}

impl Listed {
    /// Whether the fill is at the same as `other`: listing threads, or messages, or neither.
    pub(super) fn same_stage(&self, other: &Listed) -> bool {
        (self.listed, self.messages_listed) == (other.listed, other.messages_listed)
    }
}

/// How far the fill is, all as the store was at one moment. Counting reads every row's
/// index entry: not for every step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Counted {
    pub(super) listed: Listed,
    pub(super) threads: u64,
    pub(super) messages: u64,
    pub(super) with_messages: u64,
    pub(super) without_messages: u64,
}

impl Counted {
    /// Whether nothing is left to list or read. What the fill handed over and is not written
    /// yet counts as left (`MailStore::fill_written`).
    pub(super) fn done(&self) -> bool {
        self.listed.listed && self.listed.messages_listed && self.without_messages == 0
    }
}

fn listed_in(db: &Connection) -> Result<Option<Listed>> {
    let all = mailboxes(db)?;
    let of = |messages: bool| {
        let name = all_mail_of(messages);
        all.iter().find(move |kept| kept.name == name)
    };
    let Some(kept) = of(false) else {
        return Ok(None);
    };
    Ok(Some(Listed {
        listed: down_to_window(db, kept)?,
        messages_listed: match of(true) {
            Some(messages) => down_to_window(db, messages)?,
            None => true,
        },
        oldest_ms: kept.edge.map(|edge| edge.timestamp_ms),
    }))
}

fn counted_in(db: &Connection) -> Result<Counted> {
    let Some(listed) = listed_in(db)? else {
        return Ok(Counted::default());
    };
    let members = |messages: bool| -> Result<u64> {
        let count: i64 = db
            .prepare_cached("SELECT count(*) FROM members WHERE mailbox = ?1")?
            .query_row(params![all_mail_of(messages)], |r| r.get(0))?;
        Ok(count.max(0) as u64)
    };
    let (kept, with): (i64, i64) = db
        .prepare_cached(&counts_sql())?
        .query_row([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(Counted {
        listed,
        threads: members(false)?,
        messages: members(true)?,
        with_messages: with as u64,
        without_messages: kept.saturating_sub(with).max(0) as u64,
    })
}

impl MailStore {
    /// Keeps the messages the fill read, behind every other write, and waits until they
    /// are. A thread whose row changed since is left, and so is one that has its messages
    /// by now. How many were kept. Blocking (disk).
    #[track_caller]
    pub(super) fn keep_read(&self, read: Vec<Read>) -> Result<usize> {
        self.keep_read_soon(read)?.wait()
    }

    /// `keep_read`, without waiting: `Keeping::wait` does. Neither reads nor other writes
    /// wait for it, so `fill_written` is what says that a count has it.
    #[track_caller]
    pub(super) fn keep_read_soon(&self, read: Vec<Read>) -> Result<Keeping> {
        if read.is_empty() {
            return Ok(Keeping(None));
        }
        let asked = self.ask(Lane::Fill, move |connection| keep(connection, &read))?;
        Ok(Keeping(Some(asked)))
    }
}

/// For the fill's steps.
impl MailStore {
    /// Waits until everything the fill handed over so far (`keep_read_soon`) is written, or
    /// `deadline`: whether it is. Blocking.
    pub(super) fn fill_written(&self, deadline: Instant) -> bool {
        let asked = self.lanes.handed(Lane::Fill);
        let patience = deadline.saturating_duration_since(Instant::now());
        self.lanes.wait_for(Lane::Fill, asked, patience)
    }

    /// The newest threads kept without their messages, up to `most`. Those on their way
    /// (fetched, or handed over and not written) are among them. Blocking (disk).
    pub(super) fn wanted(&self, most: usize) -> Result<Vec<String>> {
        let most = i64::try_from(most).unwrap_or(i64::MAX);
        self.read(|db| {
            let ids = db
                .prepare_cached(&backfill::wanted_sql())?
                .query_map(params![most], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(ids)
        })
    }

    /// `thread` of each of `ids`, in their order, all as the store was at one moment.
    /// Blocking (disk).
    pub(super) fn threads(&self, ids: &[String]) -> Result<Vec<Option<Row>>> {
        self.read(|db| {
            let db = db.unchecked_transaction()?;
            ids.iter().map(|id| kept_row(&db, id, None)).collect()
        })
    }

    /// What of All Mail is listed. Blocking (disk).
    pub(super) fn fill_listed(&self) -> Result<Listed> {
        self.read(|db| {
            let db = db.unchecked_transaction()?;
            Ok(listed_in(&db)?.unwrap_or_default())
        })
    }

    /// How far the fill is: what `backfill::progress` tells, from one look at the store.
    /// Blocking (disk).
    pub(super) fn fill_counted(&self) -> Result<Counted> {
        self.read(|db| counted_in(&*db.unchecked_transaction()?))
    }
}
