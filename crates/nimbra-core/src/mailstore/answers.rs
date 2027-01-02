//! Whether a thread matches what a search asks beside its words. Its row says most of it;
//! who each message is to takes its messages, half a megabyte for a long conversation. So
//! those are gone through once, for what a search asks of them, which is kept beside them
//! (`met`): the same search again, or another, today or after a restart, reads only that.

use super::{COLUMNS, Content, NO_CONTENTS, Query, Result, locked, mail, packed, read_row};
use crate::listing::{Earlier, Header};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;

/// The table of what searches read of the messages kept, a row a thread, gone with the
/// thread and with its messages (`forget`). Not a schema change: a version that does not
/// know it opens the database, and what it keeps meanwhile is told by `state`.
pub(super) fn keep_met(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS met (
           thread INTEGER PRIMARY KEY REFERENCES threads (rowid) ON DELETE CASCADE,
           state INTEGER NOT NULL,
           people TEXT NOT NULL
         );",
    )?;
    Ok(())
}

/// The thread's messages are kept anew: what was read of them before is of no use.
pub(super) fn forget(tx: &Transaction, rowid: i64) -> Result<()> {
    tx.prepare_cached("DELETE FROM met WHERE thread = ?1")?
        .execute([rowid])?;
    Ok(())
}

/// What a search read of the messages of threads, to be kept.
#[derive(Default)]
pub(super) struct Learned(Vec<(i64, i64, String)>);

impl Learned {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Only of threads still there. One whose messages changed since is told by its state.
    pub(super) fn keep(&self, tx: &Transaction) -> Result<()> {
        let mut put = tx.prepare_cached(
            "INSERT OR REPLACE INTO met (thread, state, people)
             SELECT rowid, ?2, ?3 FROM threads WHERE rowid = ?1",
        )?;
        for (rowid, state, people) in &self.0 {
            put.execute(params![rowid, state, people])?;
        }
        Ok(())
    }
}

/// What a search asks beside its words, of one thread after the other.
pub(super) struct Asked<'a, L> {
    rest: &'a Query,
    /// It asks only what the row says (flags, folders, dates), which its messages never
    /// tell more of: a row that cannot settle it is not read further.
    row_only: bool,
    today: chrono::NaiveDate,
    label: L,
    learned: Mutex<Learned>,
}

impl<'a, L: Fn(&str) -> Option<String>> Asked<'a, L> {
    pub(super) fn new(rest: &'a Query, label: L) -> Self {
        use crate::query::What;
        let row_only = rest.terms().all(|term| {
            matches!(
                term.what,
                What::Is(_) | What::In(_) | What::Since(_) | What::Before(_)
            )
        });
        Asked {
            rest,
            row_only,
            today: crate::query::today(),
            label,
            learned: Default::default(),
        }
    }

    /// What it read of messages, to keep for the next search.
    pub(super) fn learned(&self) -> Learned {
        std::mem::take(&mut locked(&self.learned))
    }

    /// Whether the thread surely matches. Told by its row alone where that says it (its
    /// flags, its date, its labels), else with who its messages are from and to.
    pub(super) fn matches(&self, db: &Connection, rowid: i64) -> Result<bool> {
        let (_, mut row) = db
            .prepare_cached(&format!(
                "SELECT {COLUMNS} FROM threads t {NO_CONTENTS} WHERE t.rowid = ?1"
            ))?
            .query_row([rowid], |row| read_row(row, false, None))?;
        let text = crate::query::haystack(&row);
        match self.rest.matches(&row, &text, self.today, &self.label) {
            Some(matches) => return Ok(matches),
            None if self.row_only => return Ok(false),
            None => {}
        }
        // Asked on their own: the lengths are in the record's head, so the messages are not
        // read for them.
        let lengths = db
            .prepare_cached(
                "SELECT snippet, message_count, length(data), octet_length(html)
                 FROM contents WHERE thread = ?1",
            )?
            .query_row([rowid], |kept| {
                Ok((
                    kept.get::<_, String>(0)?,
                    kept.get::<_, i64>(1)?,
                    kept.get::<_, i64>(2)?,
                    kept.get::<_, Option<i64>>(3)?,
                ))
            })
            .optional()?;
        // Not kept, or not as it is now: only its row is known.
        let Some(lengths) = lengths.filter(|kept| {
            kept.0 == row.snippet && usize::try_from(kept.1) == Ok(row.message_count)
        }) else {
            return Ok(false);
        };
        let state = {
            let mut state = DefaultHasher::new();
            (&row.id, &row.message_ids, row.timestamp_ms, &lengths).hash(&mut state);
            state.finish().cast_signed()
        };
        let known = db
            .prepare_cached("SELECT people FROM met WHERE thread = ?1 AND state = ?2")?
            .query_row([rowid, state], |met| met.get::<_, String>(0))
            .optional()?
            .and_then(|people| serde_json::from_str::<Met>(&people).ok());
        let met = match known {
            Some(met) => met,
            None => {
                let kept = db
                    .prepare_cached("SELECT data FROM contents WHERE thread = ?1")?
                    .query_row([rowid], |kept| {
                        Ok(packed::messages::<Headers>(kept.get_ref(0)?.as_blob()?))
                    })?;
                let Ok(met) = kept.map(Met::from) else {
                    return Ok(false);
                };
                let people = serde_json::to_string(&met)?;
                locked(&self.learned).0.push((rowid, state, people));
                met
            }
        };
        let content = Content::from(met);
        if !content.filed_as(&row.message_labels) {
            return Ok(false);
        }
        content.fill(&mut row);
        let text = crate::query::haystack(&row);
        Ok(self.rest.matches(&row, &text, self.today, &self.label) == Some(true))
    }
}

/// `Content` without what its messages say, which is passed over as it is read.
#[derive(Deserialize)]
struct Headers {
    participants: String,
    earlier: Vec<Headed>,
    #[serde(default)]
    aside: Vec<Headed>,
    #[serde(default)]
    listed_in: Option<mail::Bin>,
    header: Header,
}

#[derive(Deserialize)]
struct Headed {
    #[serde(default)]
    header: Header,
}

/// What a search asks of a thread's messages, as `met` keeps it.
#[derive(Serialize, Deserialize)]
struct Met {
    participants: String,
    latest: Who,
    earlier: Vec<Who>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    aside: Vec<Who>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    listed_in: Option<mail::Bin>,
}

/// The same of one message.
#[derive(Serialize, Deserialize)]
struct Who {
    from: mail::Person,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    to: Vec<mail::Person>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cc: Vec<mail::Person>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bcc: Vec<mail::Person>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    draft: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bin: Option<mail::Bin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subject: Option<String>,
}

impl From<Header> for Who {
    fn from(header: Header) -> Self {
        Who {
            from: header.from,
            to: header.to,
            cc: header.cc,
            bcc: header.bcc,
            files: header.attachments.into_iter().map(|a| a.name).collect(),
            draft: header.draft,
            bin: header.bin,
            subject: header.protected_subject,
        }
    }
}

impl From<Who> for Header {
    fn from(who: Who) -> Self {
        let file = |name| mail::Attachment {
            message_id: String::new(),
            attachment_id: String::new(),
            name,
            mime: String::new(),
            size: 0,
            rfc_message_id: None,
        };
        Header {
            from: who.from,
            to: who.to,
            cc: who.cc,
            bcc: who.bcc,
            attachments: who.files.into_iter().map(file).collect(),
            draft: who.draft,
            bin: who.bin,
            protected_subject: who.subject,
            ..Default::default()
        }
    }
}

impl From<Headers> for Met {
    fn from(kept: Headers) -> Self {
        let each = |messages: Vec<Headed>| messages.into_iter().map(|m| m.header.into()).collect();
        Met {
            participants: kept.participants,
            latest: kept.header.into(),
            earlier: each(kept.earlier),
            aside: each(kept.aside),
            listed_in: kept.listed_in,
        }
    }
}

impl From<Met> for Content {
    fn from(met: Met) -> Self {
        let each = |messages: Vec<Who>| {
            (messages.into_iter())
                .map(|who| Earlier {
                    header: who.into(),
                    ..Default::default()
                })
                .collect()
        };
        Content {
            participants: met.participants,
            header: met.latest.into(),
            earlier: each(met.earlier),
            aside: each(met.aside),
            listed_in: met.listed_in,
            ..Default::default()
        }
    }
}
