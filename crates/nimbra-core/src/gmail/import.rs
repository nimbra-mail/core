//! A message of another account put under a label (`Provider::import_message`):
//! `messages.insert`, which keeps it as IMAP's APPEND does, without the scanning and sorting
//! of mail that arrives, with the label, UNREAD and STARRED as it was, dated by its Date
//! header (`internalDateSource=dateHeader`: Gmail takes no other date).
//!
//! Gmail keeps a message once, under its labels. So the mailbox is searched for the
//! Message-ID first (`rfc822msgid:`, not Spam or Trash), and what is found is read and
//! compared (`imap_mail::same_mail`): the same message already there gets the label, when it
//! does not have it, and no second copy is made. Asking again after a lost answer so makes
//! none either.
//!
//! An inserted message joins a conversation only when its thread is named, so the thread
//! of the message it answers (`In-Reply-To`, then the last of `References`) is looked for
//! and given. Gmail refuses a thread whose subject is another, or that was deleted: it is
//! then inserted on its own. Gmail's search finds a message only a while after it was put
//! there, so the threads of those put here are remembered: a conversation's messages come
//! one after another.

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use super::{API, Client, UPLOAD, http, is_id, is_label_id};
use crate::imap_mail::{SAME_MOST, same_mail};
use crate::mail::{Carried, MayHaveArrived, NoMessageId, NotKept, message_row_id};

/// How many of the messages it answers are looked for, to find its conversation.
const PARENTS: usize = 2;

/// How many messages put here are remembered with their thread (`Client::thread_put`).
const REMEMBERED: usize = 2000;

/// A message as `messages.insert`, `get` and `modify` answer.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Kept {
    id: String,
    #[serde(default)]
    thread_id: String,
    #[serde(default)]
    label_ids: Vec<String>,
}

impl Kept {
    fn checked(self) -> Result<Kept> {
        if !is_id(&self.id) || !is_id(&self.thread_id) {
            bail!("Gmail did not say where the message is.");
        }
        Ok(self)
    }
}

impl Client {
    /// `Provider::import_message`. Blocking (network: the search, each one found read, the
    /// search for its conversation, and the upload).
    pub fn import_message(&self, raw: &[u8], label: &str, state: &Carried) -> Result<String> {
        // Without a Message-ID it could not be found again, here or after a lost answer.
        let head = crate::mime::headers(raw).context("This message could not be read.")?;
        let Some(id) = crate::mail::normal_message_id(&head.message_id) else {
            bail!(NoMessageId);
        };
        if label != "INBOX" && !(label.starts_with("Label_") && is_label_id(label)) {
            bail!("That folder is no longer there.");
        }
        if let Some(there) = self.same_kept(&id, raw, &head)? {
            self.thread_put(&id, &head, &there.thread_id);
            return self.labelled(there, label);
        }
        let mut labels = vec![label];
        if state.unread {
            labels.push("UNREAD");
        }
        if state.starred {
            labels.push("STARRED");
        }
        let thread = self.thread_answered(&id, &head);
        // Held until its id is kept, so the change feed never takes it for new mail
        // (`history`).
        let mut put = self.put.lock().unwrap();
        let inserted = match self.insert(raw, &labels, thread.as_deref()) {
            // Not a thread this message can join (another subject, or deleted since): on
            // its own, then.
            Err(error) if thread.is_some() && refused(&error) => {
                eprintln!(
                    "nimbra-core: Gmail did not take a message into its conversation: {error:#}"
                );
                self.insert(raw, &labels, None)
            }
            other => other,
        };
        let kept = match inserted {
            Ok(kept) => kept,
            // The answer never came: Gmail may have it all the same.
            Err(lost) if lost.is::<MayHaveArrived>() => {
                return match self.same_kept(&id, raw, &head) {
                    Ok(Some(there)) => {
                        put.insert(there.id.clone());
                        drop(put);
                        self.thread_put(&id, &head, &there.thread_id);
                        self.labelled(there, label)
                    }
                    _ => Err(lost),
                };
            }
            Err(error) => return Err(error),
        };
        put.insert(kept.id.clone());
        drop(put);
        self.thread_put(&id, &head, &kept.thread_id);
        // Said to be there only when it is: what is asked for next is to take the original
        // away.
        let kept = match kept.label_ids.is_empty() {
            true => self.kept(&kept.id)?,
            false => kept,
        };
        if !kept.label_ids.iter().any(|l| l == label) {
            bail!(NotKept);
        }
        Ok(message_row_id(&kept.thread_id, &kept.id))
    }

    /// One `messages.insert` of `raw` with these labels, in `thread` when one is given.
    /// Not asked again by itself: sent twice, it would be there twice.
    fn insert(&self, raw: &[u8], labels: &[&str], thread: Option<&str>) -> Result<Kept> {
        let mut message = serde_json::json!({ "labelIds": labels });
        if let Some(thread) = thread {
            message["threadId"] = serde_json::json!(thread);
        }
        let request = http()
            .post(&format!("{UPLOAD}/messages"))
            .query("internalDateSource", "dateHeader")
            .query("fields", "id,threadId,labelIds");
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.upload::<Kept>(request, message, raw)?.checked()
    }

    /// The message with this id, with its thread and labels.
    fn kept(&self, id: &str) -> Result<Kept> {
        let request = http()
            .get(&format!("{API}/messages/{id}"))
            .query("format", "minimal")
            .query("fields", "id,threadId,labelIds");
        self.send::<Kept>(request, None)?.checked()
    }

    /// The messages with this Message-ID, not those in Spam or Trash: at most `most`.
    fn with_message_id(&self, id: &str, most: usize) -> Result<Vec<super::ListedMessage>> {
        // Gmail's search takes it without its angle brackets.
        let bare = &id[1..id.len() - 1];
        let request = http()
            .get(&format!("{API}/messages"))
            .query("maxResults", &most.to_string())
            .query("fields", "messages(id,threadId)")
            .query("q", &format!("rfc822msgid:{bare}"));
        let listed: super::ListedMessages = self.send(request, None)?;
        let valid = |m: &super::ListedMessage| is_id(&m.id) && is_id(&m.thread_id);
        Ok(listed.messages.into_iter().filter(valid).collect())
    }

    /// The message `raw` (its headers read as `head`, its Message-ID `id`) when the mailbox
    /// has it: not only one with its Message-ID, which the sender writes. Each is read
    /// whole.
    fn same_kept(&self, id: &str, raw: &[u8], head: &crate::mime::Headers) -> Result<Option<Kept>> {
        for found in self.with_message_id(id, SAME_MOST)? {
            let there = self.download(&found.id, crate::mail::ORIGINAL)?;
            if same_mail(&there, raw, head) {
                return Ok(Some(self.kept(&found.id)?));
            }
        }
        Ok(None)
    }

    /// Keeps the thread of the message with this Message-ID for those put after it
    /// (`put_threads`), and for the messages it answers when theirs is not known: put
    /// after it, or one more answer to them, they join it too, in whatever order they
    /// come. Not without end: started again when it has grown large.
    fn thread_put(&self, id: &str, head: &crate::mime::Headers, thread: &str) {
        let mut threads = self.put_threads.lock().unwrap();
        if threads.len() >= REMEMBERED {
            threads.clear();
        }
        threads.insert(id.to_string(), thread.to_string());
        let answered = head.in_reply_to.iter().chain(&head.references);
        for parent in answered.filter_map(|id| crate::mail::normal_message_id(id)) {
            threads.entry(parent).or_insert_with(|| thread.to_string());
        }
    }

    /// The row of a message the mailbox already has, given `label` when it lacks it.
    fn labelled(&self, there: Kept, label: &str) -> Result<String> {
        let row = message_row_id(&there.thread_id, &there.id);
        if !there.label_ids.iter().any(|l| l == label) {
            self.relabel(&row, &[label], &[])?;
        }
        Ok(row)
    }

    /// The thread of the message this one answers, when the mailbox has it. None when it
    /// answers none or the search fails: it is then a conversation of its own.
    fn thread_answered(&self, id: &str, head: &crate::mime::Headers) -> Option<String> {
        // An answer to it was put here before it.
        if let Some(thread) = self.put_threads.lock().unwrap().get(id) {
            return Some(thread.clone());
        }
        let parents = (head.in_reply_to.iter()).chain(head.references.iter().rev());
        let mut asked: Vec<String> = Vec::new();
        for parent in parents.filter_map(|id| crate::mail::normal_message_id(id)) {
            if asked.len() == PARENTS {
                break;
            }
            if asked.contains(&parent) {
                continue;
            }
            // One put here a moment ago: the search does not have it yet.
            if let Some(thread) = self.put_threads.lock().unwrap().get(&parent) {
                return Some(thread.clone());
            }
            let found = self.with_message_id(&parent, 1).ok()?;
            if let Some(found) = found.into_iter().next() {
                return Some(found.thread_id);
            }
            asked.push(parent);
        }
        None
    }
}

/// Whether Gmail refused the request as it was written (400), or did not find what it names
/// (404): with a thread, that is a thread the message can't join, or one deleted since it
/// was remembered. Nothing was kept either way.
fn refused(error: &anyhow::Error) -> bool {
    let said = error.to_string();
    ["Gmail error 400", "Gmail error 404"]
        .iter()
        .any(|code| said.starts_with(code))
}

#[cfg(test)]
mod tests;
