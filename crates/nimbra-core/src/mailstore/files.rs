//! Every file attached to the mail kept here, for a list of them (the Files view): an index
//! of the files each kept thread's messages carry, so the list never reads those messages.
//! Filled as messages are kept (`put_files`), and from what was kept before it, once
//! (`MailStore::settle_files`).

use std::collections::HashSet;

use anyhow::Result;
use rusqlite::{Connection, Transaction, params};

use super::{Content, MailStore, get_value, packed, set_value};
use crate::mail::{self, FileKind, Person};

/// The state key set once every thread kept before the index was is in it.
const FILES_SETTLED: &str = "files_settled";
/// How far `settle_files` got: the last thread (rowid) it put in.
const FILES_SETTLED_TO: &str = "files_settled_to";
/// The kept messages `settle_files` reads in one write, in bytes, once past it: more would
/// hold up what waits for the database.
pub(super) const SETTLED_AT_ONCE: usize = 8 * 1024 * 1024;

/// Adds the `files` table. A table older versions do not name, so the database still opens
/// in them; its rows go with their thread's.
pub(super) fn keep_files(connection: &mut Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS files (
           thread INTEGER NOT NULL REFERENCES threads (rowid) ON DELETE CASCADE,
           message TEXT NOT NULL,
           attachment TEXT NOT NULL,
           name TEXT NOT NULL,
           name_folded TEXT NOT NULL,
           mime TEXT NOT NULL,
           kind INTEGER NOT NULL,
           size INTEGER NOT NULL,
           sender TEXT NOT NULL,
           sender_address TEXT NOT NULL,
           own INTEGER NOT NULL,
           message_id TEXT NOT NULL,
           rfc_message_id TEXT,
           timestamp_ms INTEGER NOT NULL,
           PRIMARY KEY (thread, message, attachment)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS files_time ON files (timestamp_ms DESC);
         CREATE INDEX IF NOT EXISTS files_name ON files (name_folded, thread);",
    )?;
    Ok(())
}

/// Marks a store with nothing kept from before the index as all in it (`FILES_SETTLED`): a
/// new one, or one just cleared. Never one with messages kept, whose files it would hide.
pub(super) fn mark_settled(tx: &Transaction) -> Result<()> {
    set_value(tx, FILES_SETTLED, &true)
}

/// Puts the files of thread `rowid`'s kept messages (`content`) in the index, in place of
/// what it had for it. Left out, as a list of files leaves them out: drafts, messages in
/// Trash or Spam (unless all of them are: `LISTED` hides those, and shows them once the
/// thread is taken out), and a file sent again later in the same thread (the same name and
/// size, as replies and forwards carry it): it shows once, at the message that first had
/// it. An invitation sent again is another one: a new time is often as long as the old.
/// Pictures the text shows and signatures are never attachments (`mime`).
pub(super) fn put_files(tx: &Transaction, rowid: i64, content: &Content) -> Result<()> {
    tx.prepare_cached("DELETE FROM files WHERE thread = ?1")?
        .execute([rowid])?;
    let mut headers: Vec<_> = std::iter::once(&content.header)
        .chain(content.earlier.iter().map(|m| &m.header))
        .chain(content.aside.iter().map(|m| &m.header))
        .filter(|h| !h.draft)
        .collect();
    if headers.iter().any(|h| h.bin.is_none()) {
        headers.retain(|h| h.bin.is_none());
    }
    headers.sort_by_key(|h| h.date_ms);
    let mut insert = tx.prepare_cached(
        "INSERT OR IGNORE INTO files (thread, message, attachment, name, name_folded, mime, kind,
           size, sender, sender_address, own, message_id, rfc_message_id, timestamp_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )?;
    let mut seen = HashSet::new();
    for header in headers {
        for file in &header.attachments {
            let name_folded = file.name.to_lowercase();
            let kind = FileKind::of(&file.name, &file.mime);
            let invited_by = (kind == FileKind::Invite).then_some(&header.key);
            if !seen.insert((name_folded.clone(), file.size, invited_by)) {
                continue;
            }
            let message = if file.message_id.is_empty() {
                &header.key
            } else {
                &file.message_id
            };
            insert.execute(params![
                rowid,
                message,
                file.attachment_id,
                file.name,
                name_folded,
                file.mime,
                kind.number(),
                file.size as i64,
                header.from.name,
                header.from.address,
                header.own_copy,
                header.message_id,
                file.rfc_message_id,
                header.date_ms,
            ])?;
        }
    }
    Ok(())
}

/// Which of the kept files to list: of these kinds (any, when empty), from whom (anyone,
/// when `None`), with this in its name (any, when empty; letters of any case).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileFilter {
    pub kinds: Vec<FileKind>,
    pub from: Option<FileFrom>,
    pub name: String,
}

/// Whose files: the account's own (sent from it), or someone's by address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileFrom {
    Me,
    Address(String),
}

/// A kept file, with what a list of them shows and what opens it.
#[derive(Clone, Debug, PartialEq)]
pub struct KeptFile {
    /// The thread it is in, and its subject.
    pub thread_id: String,
    pub subject: String,
    /// The file as `Provider::download` takes it.
    pub attachment: mail::Attachment,
    pub kind: FileKind,
    /// Who sent the message it came in, and whether that is the account itself.
    pub from: Person,
    pub own: bool,
    /// The message's Message-ID, which is the same in each account that has it.
    pub message_id: String,
    pub date_ms: i64,
}

/// Someone whose messages brought kept files, and how many (`MailStore::file_senders`).
#[derive(Clone, Debug, PartialEq)]
pub struct FileSender {
    /// `FileFrom::Me` for the account's own.
    pub from: FileFrom,
    pub person: Person,
    pub files: usize,
}

/// The files of a thread whose every message is in Trash or Spam are not listed: those of a
/// message moved there after its thread was kept would show otherwise. A thread whose
/// messages' labels are not known goes by its own. Its labels are looked at first: only a
/// thread with some of its mail there needs each message's.
const LISTED: &str = "NOT ((t.labels LIKE '%\"TRASH\"%' OR t.labels LIKE '%\"SPAM\"%')
       AND (json_array_length(t.message_labels) = 0
         OR NOT EXISTS (SELECT 1 FROM json_each(t.message_labels) m
           WHERE m.value NOT LIKE '%\"TRASH\"%' AND m.value NOT LIKE '%\"SPAM\"%')))";

/// The `WHERE` of `filter`, leaving out what `skip` names ("kinds" or "from"), and its
/// values from `?1`.
fn where_of(filter: &FileFilter, skip: &str) -> (String, Vec<rusqlite::types::Value>) {
    use rusqlite::types::Value;
    let mut sql = Vec::new();
    let mut values = Vec::new();
    if skip != "kinds" && !filter.kinds.is_empty() {
        let kinds: Vec<String> = filter
            .kinds
            .iter()
            .map(|k| k.number().to_string())
            .collect();
        sql.push(format!("f.kind IN ({})", kinds.join(", ")));
    }
    if skip != "from" {
        match &filter.from {
            Some(FileFrom::Me) => sql.push("f.own = 1".into()),
            Some(FileFrom::Address(address)) => {
                values.push(Value::Text(address.trim().to_lowercase()));
                sql.push(format!(
                    "f.own = 0 AND lower(f.sender_address) = ?{}",
                    values.len()
                ));
            }
            None => {}
        }
    }
    let name = filter.name.trim();
    if !name.is_empty() {
        values.push(Value::Text(name.to_lowercase()));
        sql.push(format!("instr(f.name_folded, ?{}) > 0", values.len()));
    }
    // Last: the filter's own tests are quicker.
    sql.push(LISTED.to_string());
    (sql.join(" AND "), values)
}

impl MailStore {
    /// The newest `most` kept files `filter` lets through, newest first. Blocking (disk).
    pub fn files(&self, filter: &FileFilter, most: usize) -> Result<Vec<KeptFile>> {
        let (matching, values) = where_of(filter, "");
        // A number, not a parameter: `connect` has plans made without the values given, and
        // this one turns on it. Without it, the newest are looked for along the index, which
        // for a filter that finds few reads every file out of order.
        let most = i64::try_from(most).unwrap_or(i64::MAX);
        let sql = format!(
            "SELECT t.id, t.subject, f.message, f.attachment, f.name, f.mime, f.kind, f.size,
               f.sender, f.sender_address, f.own, f.message_id, f.timestamp_ms, f.rfc_message_id
             FROM files f JOIN threads t ON t.rowid = f.thread
             WHERE {matching}
             ORDER BY f.timestamp_ms DESC, f.thread DESC, f.message, f.attachment
             LIMIT {most}"
        );
        self.read(move |db| {
            let mut statement = db.prepare_cached(&sql)?;
            let found = statement
                .query_map(rusqlite::params_from_iter(values), |r| {
                    let message: String = r.get(2)?;
                    let message_id: String = r.get(11)?;
                    Ok(KeptFile {
                        thread_id: r.get(0)?,
                        subject: r.get(1)?,
                        attachment: mail::Attachment {
                            message_id: message,
                            attachment_id: r.get(3)?,
                            name: r.get(4)?,
                            mime: r.get(5)?,
                            size: r.get::<_, i64>(7)?.max(0) as u64,
                            rfc_message_id: r.get(13)?,
                        },
                        kind: FileKind::from_number(r.get(6)?),
                        from: Person {
                            name: r.get(8)?,
                            address: r.get(9)?,
                        },
                        own: r.get(10)?,
                        message_id,
                        date_ms: r.get(12)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(found)
        })
    }

    /// How many kept files of each kind `filter` lets through, its kinds aside: the kinds
    /// there are none of are left out. Blocking (disk).
    pub fn file_kinds(&self, filter: &FileFilter) -> Result<Vec<(FileKind, usize)>> {
        let (matching, values) = where_of(filter, "kinds");
        let sql = format!(
            "SELECT f.kind, count(*) FROM files f JOIN threads t ON t.rowid = f.thread
             WHERE {matching} GROUP BY f.kind"
        );
        self.read(move |db| {
            let mut statement = db.prepare_cached(&sql)?;
            let mut kinds: Vec<(FileKind, usize)> = statement
                .query_map(rusqlite::params_from_iter(values), |r| {
                    Ok((
                        FileKind::from_number(r.get(0)?),
                        r.get::<_, i64>(1)?.max(0) as usize,
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?;
            kinds.sort_by_key(|(kind, _)| FileKind::ALL.iter().position(|k| k == kind));
            Ok(kinds)
        })
    }

    /// Whose messages brought the kept files `filter` lets through, its sender aside: the
    /// account itself, then everyone else, most files first (up to `most`), each by the
    /// name their latest file came with. Blocking (disk).
    pub fn file_senders(&self, filter: &FileFilter, most: usize) -> Result<Vec<FileSender>> {
        let (matching, mut values) = where_of(filter, "from");
        values.push((most as i64).into());
        let sql = format!(
            // With max(), SQLite gives the other columns from the row that has it: the
            // name of the latest file.
            "SELECT f.own, lower(f.sender_address) AS address, count(*) AS n, f.sender,
               max(f.timestamp_ms)
             FROM files f JOIN threads t ON t.rowid = f.thread
             WHERE {matching}
             GROUP BY f.own, CASE WHEN f.own THEN '' ELSE lower(f.sender_address) END
             ORDER BY f.own DESC, n DESC, address
             LIMIT ?{}",
            values.len()
        );
        self.read(move |db| {
            let mut statement = db.prepare_cached(&sql)?;
            let found = statement
                .query_map(rusqlite::params_from_iter(values), |r| {
                    let own: bool = r.get(0)?;
                    let address: String = r.get(1)?;
                    Ok(FileSender {
                        from: if own {
                            FileFrom::Me
                        } else {
                            FileFrom::Address(address.clone())
                        },
                        person: Person {
                            name: r.get(3)?,
                            address,
                        },
                        files: r.get::<_, i64>(2)?.max(0) as usize,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            // The account's own with no address of its own: the files it sent are its.
            Ok(found
                .into_iter()
                .filter(|s| s.from == FileFrom::Me || !s.person.address.is_empty())
                .collect())
        })
    }

    /// Puts up to `most` threads kept before the index was in it, fewer when their messages
    /// are large (`SETTLED_AT_ONCE`); how many it read (none once all are). Blocking (disk).
    pub fn settle_files(&self, most: usize) -> Result<usize> {
        self.write(move |tx| {
            if get_value::<bool>(tx, FILES_SETTLED)?.is_some() {
                return Ok(0);
            }
            let from: i64 = get_value(tx, FILES_SETTLED_TO)?.unwrap_or(0);
            let mut statement = tx.prepare_cached(
                "SELECT c.thread, c.data, t.id FROM contents c
                 JOIN threads t ON t.rowid = c.thread
                 WHERE c.thread > ?1 ORDER BY c.thread",
            )?;
            let mut kept = statement.query([from])?;
            let (mut read, mut bytes, mut last) = (0, 0, from);
            // One at a time: with the pictures in them, a few hundred can be a lot of memory.
            while read < most && bytes < SETTLED_AT_ONCE {
                let Some(row) = kept.next()? else {
                    set_value(tx, FILES_SETTLED, &true)?;
                    return Ok(read);
                };
                last = row.get(0)?;
                let data: Vec<u8> = row.get(1)?;
                read += 1;
                bytes += data.len();
                if mail::is_message_row(&row.get::<_, String>(2)?) {
                    continue;
                }
                // One that no longer reads has none, rather than being read again each time.
                if let Ok(content) = packed::messages::<Content>(&data) {
                    put_files(tx, last, &content)?;
                }
            }
            set_value(tx, FILES_SETTLED_TO, &last)?;
            Ok(read)
        })
    }

    /// Whether every thread kept before the index was is in it (`settle_files`). Blocking
    /// (disk).
    pub fn files_settled(&self) -> Result<bool> {
        self.read(|db| Ok(get_value::<bool>(db, FILES_SETTLED)?.is_some()))
    }
}
