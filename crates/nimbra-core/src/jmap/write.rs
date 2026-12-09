//! Changes: labels, read, starred, archive, Trash and Spam, as `Email/set` patches of each
//! message's `mailboxIds` and `keywords` (RFC 8621 4.6), and labels themselves as
//! mailboxes (`Mailbox/set`, 2.5).
//!
//! - A message's mailboxes are a set, so a label is added and taken off as on Gmail.
//!   Taking the last one off files it in Archive (made if the account has none), which is
//!   what Done is.
//! - Into Trash or Spam, a message leaves every other mailbox, and the ones it was in are
//!   remembered (`sync::Index`) to put it back; out of them, it goes back there (the inbox
//!   when nothing was remembered). Spam also sets `$junk` (and back, `$notjunk`), which
//!   trains the server's filter where it has one.
//! - Back into the inbox, as Gmail does: what was archived leaves Archive, and the user's
//!   own messages (only in Sent or Drafts) stay where they are, unless they are all the
//!   thread has.
//! - Where the server keeps each message in one mailbox (`maxMailboxesPerEmail` 1), a label
//!   is a move, as on a one-folder IMAP server.

use std::collections::HashSet;

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};

use super::mapping::{self, Mailboxes};
use super::{Batch, Client, Email, MethodError, back, checked, emails_in, gone};
use crate::mail::{Change, Label};

/// What a change needs to know of each message.
const FLAGS: &[&str] = &["id", "threadId", "mailboxIds", "keywords"];
/// The most messages a label being deleted is looked through for, for those it alone holds.
const MOST_IN_LABEL: usize = 100_000;

/// The changes to make, worked out from the messages as they are (`plan`).
#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// Each message's patch.
    pub(crate) updates: Vec<(String, Map<String, Value>)>,
    /// Where messages going into Trash or Spam were, to remember.
    pub(crate) keep: Vec<(String, Vec<String>)>,
    /// Messages coming back out of Trash or Spam, whose remembered mailboxes were used.
    pub(crate) taken: Vec<String>,
    /// A message would be left in no mailbox, and the account has no Archive to file it in.
    pub(crate) needs_archive: bool,
}

/// The patches that add and remove `labels` on a thread's messages. `origin` gives where a
/// message was before Trash or Spam (as remembered), `folders_only` says a label is a move.
/// UNREAD and STARRED are keywords; any other label not in `mailboxes` is left alone.
pub(crate) fn plan(
    emails: &[Email],
    add: &[&str],
    remove: &[&str],
    mailboxes: &Mailboxes,
    origin: &dyn Fn(&str) -> Option<Vec<String>>,
    folders_only: bool,
) -> Plan {
    let mut plan = Plan::default();
    let role = |role: &str| mailboxes.role_id(role).map(str::to_string);
    let (inbox, archive) = (role("inbox"), role("archive"));
    let bins: Vec<String> = [role("trash"), role("junk")]
        .into_iter()
        .flatten()
        .collect();
    let own_roles: Vec<String> = [role("sent"), role("drafts")]
        .into_iter()
        .flatten()
        .collect();
    let boxes = |labels: &[&str]| -> Vec<String> {
        labels
            .iter()
            .filter_map(|l| mailboxes.mailbox_of(l))
            .map(str::to_string)
            .collect()
    };
    let (add_ids, remove_ids) = (boxes(add), boxes(remove));
    let to_bin = add_ids.iter().find(|id| bins.contains(id)).cloned();
    let into_spam = add.contains(&"SPAM");
    let out_of_spam = remove.contains(&"SPAM");
    let to_inbox = inbox.as_ref().is_some_and(|inbox| add_ids.contains(inbox));
    // Only the user's own: in Sent or Drafts and nowhere else.
    let own = |email: &Email| {
        !email.mailbox_ids.is_empty() && email.mailbox_ids.iter().all(|id| own_roles.contains(id))
    };
    let others = emails.iter().any(|email| !own(email));
    for email in emails {
        let current: HashSet<&String> = email.mailbox_ids.iter().collect();
        let mut new: Vec<String> = email.mailbox_ids.clone();
        if let Some(bin) = &to_bin {
            if !(current.len() == 1 && current.contains(bin)) {
                let was: Vec<String> = email
                    .mailbox_ids
                    .iter()
                    .filter(|id| !bins.contains(id))
                    .cloned()
                    .collect();
                if !was.is_empty() {
                    plan.keep.push((email.id.clone(), was));
                }
                new = vec![bin.clone()];
            }
        } else {
            let leaving: Vec<&String> = remove_ids
                .iter()
                .filter(|id| bins.contains(id) && current.contains(id))
                .collect();
            if !leaving.is_empty() {
                new.retain(|id| !leaving.contains(&id));
                let back: Vec<String> = origin(&email.id)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|id| mailboxes.get(id).is_some() && !bins.contains(id))
                    .collect();
                if back.is_empty() {
                    new.extend(inbox.clone());
                } else {
                    plan.taken.push(email.id.clone());
                    new.extend(back);
                }
            }
            for id in &add_ids {
                let keep_own = to_inbox && Some(id) == inbox.as_ref() && others && own(email);
                if !keep_own {
                    new.push(id.clone());
                }
            }
            if to_inbox && !(others && own(email)) {
                new.retain(|id| Some(id) != archive.as_ref());
            }
            new.retain(|id| !remove_ids.contains(id));
            if folders_only && !own(email) {
                if let Some(first) = add_ids.first() {
                    new = vec![first.clone()];
                } else if new.is_empty() {
                    new.extend(inbox.clone());
                }
            }
            if new.is_empty() {
                match &archive {
                    Some(archive) => new.push(archive.clone()),
                    None => plan.needs_archive = true,
                }
            }
        }
        let new: HashSet<&String> = new.iter().collect();
        let mut patch = Map::new();
        for id in new.difference(&current) {
            patch.insert(format!("mailboxIds/{id}"), Value::Bool(true));
        }
        for id in current.difference(&new) {
            patch.insert(format!("mailboxIds/{id}"), Value::Null);
        }
        let mut keyword = |name: &str, on: bool| {
            if email.has(name) != on {
                patch.insert(
                    format!("keywords/{name}"),
                    if on { Value::Bool(true) } else { Value::Null },
                );
            }
        };
        if add.contains(&"UNREAD") {
            keyword(mapping::SEEN, false);
        } else if remove.contains(&"UNREAD") {
            keyword(mapping::SEEN, true);
        }
        if add.contains(&"STARRED") {
            keyword(mapping::FLAGGED, true);
        } else if remove.contains(&"STARRED") {
            keyword(mapping::FLAGGED, false);
        }
        if into_spam {
            keyword("$junk", true);
            keyword("$notjunk", false);
        } else if out_of_spam && current.iter().any(|id| bins.contains(id)) {
            keyword("$junk", false);
            keyword("$notjunk", true);
        }
        if !patch.is_empty() {
            plan.updates.push((email.id.clone(), patch));
        }
    }
    plan
}

/// The first refusal in a `*/set` answer's `notCreated`, `notUpdated` or `notDestroyed`.
pub(crate) fn refusal(answer: &Value, list: &str) -> Option<(String, MethodError)> {
    let (id, error) = answer.get(list)?.as_object()?.iter().next()?;
    let text = |name: &str| {
        error
            .get(name)
            .and_then(Value::as_str)
            .map(crate::mail::sanitize)
            .unwrap_or_default()
    };
    Some((
        id.clone(),
        MethodError {
            kind: text("type"),
            description: text("description"),
        },
    ))
}

/// The name of a label checked as it is typed: its path of names ("Work/Clients"), each
/// trimmed and not empty, without control characters, and not too long.
fn label_path(name: &str) -> Result<Vec<String>> {
    let name = name.trim();
    let parts: Vec<String> = name.split('/').map(|p| p.trim().to_string()).collect();
    if name.is_empty()
        || name.len() > 400
        || name.chars().any(char::is_control)
        || parts.iter().any(String::is_empty)
    {
        bail!("That name cannot be a label.");
    }
    Ok(parts)
}

impl Client {
    /// A thread's messages with their mailboxes and keywords. Blocking (network).
    fn thread_flags(&self, id: &str) -> Result<Vec<Email>> {
        self.thread_messages(id, FLAGS)
    }

    /// Patches messages, as many requests as the server's limits need. Messages the server
    /// no longer has are passed over; when it has none of them, the thread is gone.
    fn update(&self, updates: Vec<(String, Map<String, Value>)>) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let session = self.session()?;
        let total = updates.len();
        let mut missing = 0;
        for part in updates.chunks(session.limits.set.max(1)) {
            let update: Map<String, Value> = part
                .iter()
                .map(|(id, patch)| (id.clone(), Value::Object(patch.clone())))
                .collect();
            let answer = self.call_one(
                "Email/set",
                json!({ "accountId": session.account_id, "update": update }),
            )?;
            if let Some(failed) = answer.get("notUpdated").and_then(Value::as_object) {
                for error in failed.values() {
                    if error.get("type").and_then(Value::as_str) == Some("notFound") {
                        missing += 1;
                    } else if let Some((_, refused)) = refusal(&answer, "notUpdated") {
                        return Err(refused.into());
                    }
                }
            }
        }
        if missing == total {
            return Err(gone("conversation"));
        }
        Ok(())
    }

    /// Makes an Archive mailbox, for an account that has none. Blocking (network).
    fn make_archive(&self) -> Result<()> {
        let answer = self.call_one(
            "Mailbox/set",
            json!({ "accountId": self.account_id()?,
                "create": { "a": { "name": "Archive", "role": "archive" } } }),
        )?;
        if let Some((_, refused)) = refusal(&answer, "notCreated") {
            return Err(anyhow!(refused).context("This account has no Archive mailbox."));
        }
        *self.mailboxes.lock().unwrap() = None;
        Ok(())
    }

    /// Adds and removes labels on every message of a thread (`plan`): one request to read
    /// it, one to change it (more past the server's limits). Blocking (network).
    pub(super) fn relabel_thread(&self, thread: &str, add: &[&str], remove: &[&str]) -> Result<()> {
        let emails = self.thread_flags(thread)?;
        let mut mailboxes = self.mailboxes()?;
        let known = |m: &Mailboxes, label: &str| {
            matches!(label, "UNREAD" | "STARRED") || m.mailbox_of(label).is_some()
        };
        if add.iter().chain(remove).any(|l| !known(&mailboxes, l)) {
            // Made or renamed since they were fetched.
            mailboxes = self.fresh_mailboxes()?;
        }
        if add.iter().any(|l| !known(&mailboxes, l) && *l != "ARCHIVE") {
            return Err(gone("label"));
        }
        let folders_only = crate::mail::Provider::folders_only(self);
        let make = |mailboxes: &Mailboxes| {
            let index = self.index.lock().unwrap();
            let origin = |id: &str| index.origin_of(id);
            plan(&emails, add, remove, mailboxes, &origin, folders_only)
        };
        let mut planned = make(&mailboxes);
        if planned.needs_archive
            || (add.contains(&"ARCHIVE") && mailboxes.role_id("archive").is_none())
        {
            self.make_archive()?;
            mailboxes = self.fresh_mailboxes()?;
            planned = make(&mailboxes);
        }
        self.wrote();
        self.update(planned.updates)?;
        {
            let mut index = self.index.lock().unwrap();
            for (id, was) in planned.keep {
                index.keep_origin(&id, was);
            }
            for id in planned.taken {
                index.take_origin(&id);
            }
        }
        self.save_index();
        Ok(())
    }

    /// Archives, trashes, stars, marks read... a thread (`Provider::change`), as labels
    /// added and removed (`relabel_thread`). Blocking (network).
    pub(super) fn change_thread(&self, id: &str, change: Change) -> Result<()> {
        let (add, remove): (&[&str], &[&str]) = match change {
            Change::Archive => (&[], &["INBOX"]),
            Change::Unarchive => (&["INBOX"], &["ARCHIVE"]),
            Change::Star => (&["STARRED"], &[]),
            Change::Unstar => (&[], &["STARRED"]),
            Change::MarkRead => (&[], &["UNREAD"]),
            Change::MarkUnread => (&["UNREAD"], &[]),
            Change::Trash => (&["TRASH"], &[]),
            Change::Untrash => (&[], &["TRASH"]),
            Change::Spam => (&["SPAM"], &[]),
            Change::NotSpam => (&[], &["SPAM"]),
        };
        self.relabel_thread(id, add, remove)
    }

    /// Deletes every message of a thread for good (`Provider::delete_thread`). Blocking
    /// (network).
    pub(super) fn destroy_thread(&self, id: &str) -> Result<()> {
        let emails = self.thread_flags(id)?;
        let ids: Vec<String> = emails.into_iter().map(|e| e.id).collect();
        self.destroy(&ids)
    }

    /// Destroys every message in Trash or Spam (`Provider::empty_bin`): the mailbox's
    /// messages found a read's worth at a time and destroyed, until none is left. How many
    /// it destroyed. Blocking (network).
    pub(super) fn destroy_bin(&self, bin: crate::mail::Bin) -> Result<usize> {
        let session = self.session()?;
        let role = match bin {
            crate::mail::Bin::Trash => "trash",
            crate::mail::Bin::Spam => "junk",
        };
        let Some(mailbox) = self.fresh_mailboxes()?.role_id(role).map(str::to_string) else {
            return Ok(0);
        };
        let mut destroyed = 0;
        // Each round finds the first ones again: what was destroyed is gone from the list.
        while destroyed < crate::mail::MOST_EMPTIED {
            let answer = self.call_one(
                "Email/query",
                json!({ "accountId": session.account_id, "filter": { "inMailbox": mailbox },
                    "position": 0, "limit": session.limits.get.max(1) }),
            )?;
            let ids = super::ids_in(&answer, "ids");
            if ids.is_empty() {
                break;
            }
            self.destroy(&ids)?;
            destroyed += ids.len();
        }
        Ok(destroyed)
    }

    /// Destroys messages, as many requests as the server's limits need. Blocking (network).
    pub(super) fn destroy(&self, ids: &[String]) -> Result<()> {
        let session = self.session()?;
        self.wrote();
        for part in ids.chunks(session.limits.set.max(1)) {
            let answer = self.call_one(
                "Email/set",
                json!({ "accountId": session.account_id, "destroy": part }),
            )?;
            if let Some((_, refused)) = refusal(&answer, "notDestroyed")
                && refused.kind != "notFound"
            {
                return Err(refused.into());
            }
        }
        // The index keeps their threads: the feed names each destroyed message by its id
        // alone, and takes its thread from there (then forgets it, `changes_since`).
        Ok(())
    }

    /// Deletes a draft (`Provider::delete_draft`): only a message that is one. Blocking
    /// (network).
    pub(super) fn destroy_draft(&self, id: &str) -> Result<()> {
        checked(id, "draft")?;
        let email = self
            .emails(&[id.to_string()], FLAGS)?
            .pop()
            .ok_or_else(|| gone("draft"))?;
        if !self.is_draft(&email)? {
            bail!("unexpected draft id");
        }
        self.destroy(&[email.id])
    }

    /// The mailboxes to create for `parts` (a label's path), under the ones there are:
    /// `create` gets each one missing, by creation id ("m0"...); the parent the last one
    /// goes under (an id, or a creation id as "#m1"), or `None` for the top.
    fn missing_path(
        mailboxes: &Mailboxes,
        parts: &[String],
        create: &mut Map<String, Value>,
    ) -> Option<String> {
        let mut parent: Option<String> = None;
        for (at, name) in parts.iter().enumerate() {
            let path = parts[..=at].join("/");
            if create.is_empty()
                && let Some(found) = mailboxes.by_path(&path)
            {
                parent = Some(found.id.clone());
                continue;
            }
            let id = format!("m{}", create.len());
            create.insert(
                id.clone(),
                json!({ "name": name, "parentId": parent.clone() }),
            );
            parent = Some(format!("#{id}"));
        }
        parent
    }

    /// Makes a label (`Provider::create_label`): a mailbox, nested under the ones its path
    /// names ("Work/Clients"), made as needed. One already there by that path is it.
    /// Blocking (network: the mailboxes, then one `Mailbox/set`).
    pub(super) fn make_label(&self, name: &str) -> Result<Label> {
        let parts = label_path(name)?;
        let mailboxes = self.fresh_mailboxes()?;
        if let Some(found) = mailboxes.by_path(&parts.join("/")) {
            return Ok(Label {
                id: mailboxes.label_of(&found.id).unwrap_or_default(),
                name: mailboxes.path(&found.id),
                color: None,
            });
        }
        let mut create = Map::new();
        Self::missing_path(&mailboxes, &parts, &mut create);
        let last = format!("m{}", create.len() - 1);
        self.wrote();
        let answer = self.call_one(
            "Mailbox/set",
            json!({ "accountId": self.account_id()?, "create": create }),
        )?;
        if let Some((_, refused)) = refusal(&answer, "notCreated") {
            return Err(refused.into());
        }
        let id = answer
            .pointer(&format!("/created/{last}/id"))
            .and_then(Value::as_str)
            .filter(|id| super::is_id(id))
            .ok_or_else(|| anyhow!("The mail server did not make the label."))?;
        *self.mailboxes.lock().unwrap() = None;
        Ok(Label {
            id: format!("jmap-{id}"),
            name: parts.join("/"),
            color: None,
        })
    }

    /// The label's mailbox, which must be one without a role.
    fn label_mailbox(&self, id: &str) -> Result<(std::sync::Arc<Mailboxes>, String)> {
        let mailboxes = self.fresh_mailboxes()?;
        let mailbox = id
            .strip_prefix("jmap-")
            .filter(|m| super::is_id(m))
            .ok_or_else(|| anyhow!("unexpected label id"))?;
        match mailboxes.get(mailbox) {
            Some(found) if found.role.is_none() => {}
            Some(_) => bail!("That mailbox is one the account needs."),
            None => return Err(gone("label")),
        }
        let mailbox = mailbox.to_string();
        Ok((mailboxes, mailbox))
    }

    /// Renames a label (`Provider::rename_label`); a new path moves it under the labels it
    /// names, made as needed. Blocking (network).
    pub(super) fn rename_mailbox(&self, id: &str, name: &str) -> Result<()> {
        let parts = label_path(name)?;
        let (mailboxes, mailbox) = self.label_mailbox(id)?;
        let mut create = Map::new();
        let parent = Self::missing_path(&mailboxes, &parts[..parts.len() - 1], &mut create);
        let last = parts.last().cloned().unwrap_or_default();
        let mut args = json!({
            "accountId": self.account_id()?,
            "update": { mailbox.clone(): { "name": last, "parentId": parent } },
        });
        if !create.is_empty() {
            args["create"] = Value::Object(create);
        }
        self.wrote();
        let answer = self.call_one("Mailbox/set", args)?;
        for list in ["notCreated", "notUpdated"] {
            if let Some((_, refused)) = refusal(&answer, list) {
                return Err(refused.into());
            }
        }
        *self.mailboxes.lock().unwrap() = None;
        Ok(())
    }

    /// Deletes a label (`Provider::delete_label`). Its messages stay: those it alone held
    /// are filed in Archive first, as Gmail keeps them in All Mail. A label with labels
    /// inside is refused. Blocking (network: the label's messages, a page at a time, then
    /// the changes).
    pub(super) fn destroy_label(&self, id: &str) -> Result<()> {
        let (mailboxes, mailbox) = self.label_mailbox(id)?;
        if mailboxes
            .all
            .iter()
            .any(|m| m.parent_id.as_deref() == Some(mailbox.as_str()))
        {
            bail!("That label has labels inside it. Delete those first.");
        }
        let session = self.session()?;
        let mut alone: Vec<String> = Vec::new();
        let mut position = 0;
        loop {
            let mut batch = Batch::new();
            let query = batch.add(
                "Email/query",
                json!({ "accountId": session.account_id, "filter": { "inMailbox": mailbox },
                    "position": position, "limit": session.limits.get }),
            );
            let got = batch.add(
                "Email/get",
                json!({ "accountId": session.account_id,
                    "#ids": back(&query, "Email/query", "/ids"),
                    "properties": ["id", "mailboxIds"] }),
            );
            let answers = self.call(&batch)?;
            let found = super::ids_in(answers.of(&query, "Email/query")?, "ids").len();
            for email in emails_in(answers.of(&got, "Email/get")?) {
                if email.mailbox_ids.iter().all(|m| *m == mailbox) {
                    alone.push(email.id);
                }
            }
            position += found;
            if found < session.limits.get || found == 0 || position >= MOST_IN_LABEL {
                break;
            }
        }
        self.wrote();
        if !alone.is_empty() {
            let mut archive = mailboxes.role_id("archive").map(str::to_string);
            if archive.is_none() {
                self.make_archive()?;
                archive = self
                    .fresh_mailboxes()?
                    .role_id("archive")
                    .map(str::to_string);
            }
            let archive = archive.ok_or_else(|| anyhow!("This account has no Archive mailbox."))?;
            let updates = alone
                .into_iter()
                .map(|id| {
                    let mut patch = Map::new();
                    patch.insert(format!("mailboxIds/{archive}"), Value::Bool(true));
                    (id, patch)
                })
                .collect();
            match self.update(updates) {
                Err(error) if crate::mail::is_gone(&error) => {}
                other => other?,
            }
        }
        let answer = self.call_one(
            "Mailbox/set",
            json!({ "accountId": session.account_id, "destroy": [mailbox],
                "onDestroyRemoveEmails": true }),
        )?;
        if let Some((_, refused)) = refusal(&answer, "notDestroyed") {
            if refused.kind == "notFound" {
                return Err(gone("label"));
            }
            return Err(refused.into());
        }
        *self.mailboxes.lock().unwrap() = None;
        Ok(())
    }
}
