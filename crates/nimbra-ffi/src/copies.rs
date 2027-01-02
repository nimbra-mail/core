//! `Engine`: the same email in several accounts as one row (`Preferences::deduplicate_mail`),
//! as the Mac's All inboxes shows it, and what is done to that row done to each account's
//! copy, with one Undo.

use nimbra_core::listing::{self, Grouped, Listed, Row};
use nimbra_core::mail::{EmailKey, View};
use nimbra_core::snooze;

use crate::engine::{Engine, locked};
use crate::types::*;

/// One account's copy of an email that several accounts have (`ThreadRow::copies`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct RowCopy {
    pub account_id: String,
    pub thread_id: String,
    /// This copy's own state (the row's is that of all of them).
    pub unread: bool,
    pub starred: bool,
}

/// What became of one copy (`Engine::apply_to_copies`), to hand back to `undo_on_copies`.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct CopyOutcome {
    pub account_id: String,
    pub thread_id: String,
    /// What was asked of it.
    pub action: ThreadAction,
    pub outcome: ThreadOutcome,
}

impl RowCopy {
    fn of(row: &Row) -> Self {
        RowCopy {
            account_id: row.account.clone().unwrap_or_default(),
            thread_id: row.id.clone().unwrap_or_default(),
            unread: row.unread,
            starred: row.starred,
        }
    }

    /// Whether `action` changes it: a star or read state it has already is left alone.
    fn takes(&self, action: ThreadAction) -> bool {
        match action {
            ThreadAction::Star => !self.starred,
            ThreadAction::Unstar => self.starred,
            ThreadAction::MarkRead => self.unread,
            ThreadAction::MarkUnread => !self.unread,
            _ => true,
        }
    }
}

/// Rows with the same email in several accounts as one (`Engine::combine_rows`).
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct CombinedRows {
    /// Newest first.
    pub threads: Vec<ThreadRow>,
    /// How many unread copies are not shown, as `AllInboxesPage::duplicate_unread`.
    pub duplicate_unread: u32,
}

/// A row an app has, with what tells its email from another (`Engine::combine_rows`).
struct Shown {
    row: Row,
    shown: ThreadRow,
}

impl From<ThreadRow> for Shown {
    fn from(shown: ThreadRow) -> Self {
        let id = shown.latest_message_id.clone();
        let row = Row {
            id: Some(shown.id.clone()),
            account: shown.account_id.clone(),
            sender_address: shown.sender_address.clone().unwrap_or_default(),
            authenticity: shown.authenticity.into(),
            message_ids: id.iter().cloned().collect(),
            latest_message_id: id,
            message_count: shown.message_count as usize,
            snippet: shown.snippet.clone(),
            unread: shown.unread,
            starred: shown.starred,
            has_attachments: shown.has_attachments,
            has_invite: shown.has_invite,
            urgent: shown.urgent,
            timestamp_ms: shown.timestamp_ms,
            ..Row::default()
        };
        Shown { row, shown }
    }
}

impl From<Row> for Shown {
    fn from(row: Row) -> Self {
        let shown = ThreadRow::from(&row);
        Shown { row, shown }
    }
}

impl AsRef<Row> for Shown {
    fn as_ref(&self) -> &Row {
        &self.row
    }
}

impl AsMut<Row> for Shown {
    fn as_mut(&mut self) -> &mut Row {
        &mut self.row
    }
}

/// The row shown for a group: its first copy, with what they all add up to.
fn grouped(group: &Grouped<Shown>) -> ThreadRow {
    let mut row = group.primary.shown.clone();
    if group.duplicates.is_empty() {
        return row;
    }
    row.unread = group.unread;
    row.starred = group.starred;
    row.has_attachments = group.has_attachments;
    row.has_invite = group.has_invite;
    row.urgent = group.primary.shown.urgent || group.duplicates.iter().any(|d| d.shown.urgent);
    row.timestamp_ms = group.timestamp_ms;
    row.copies = std::iter::once(&group.primary)
        .chain(&group.duplicates)
        .map(|copy| RowCopy::of(&copy.row))
        .collect();
    row
}

impl Engine {
    /// Whether `view` shows the same email in several accounts as one row: every account's
    /// inbox and its categories, while the preference is on. Never Sent, Trash and the like,
    /// where each account's own copy is what is looked for.
    fn combines(&self, view: View) -> bool {
        view.is_every() && listing::inbox_like(view) && locked(&self.settings).deduplicate_mail
    }

    /// The emails snoozed now in `accounts`, each with the account it is snoozed in. Disk.
    fn snoozed_emails(&self, accounts: &[Account]) -> Vec<(EmailKey, String)> {
        let mut emails = Vec::new();
        for account in accounts {
            let Ok(open) = self.connect(&account.id) else {
                continue;
            };
            for item in snooze::list(&open.store) {
                if item.keep {
                    continue;
                }
                if let Some(email) = item.mail.email_key() {
                    let owner = item.mail.account.unwrap_or_else(|| account.id.clone());
                    emails.push((email, owner));
                }
            }
        }
        emails
    }

    /// `rows` of several accounts (each with its account, newest first) as `view` shows
    /// them, and how many unread copies it then does not show. Disk.
    pub(crate) fn combined(&self, view: View, rows: Vec<Row>) -> (Vec<ThreadRow>, u32) {
        if !self.combines(view) {
            return (rows.iter().map(ThreadRow::from).collect(), 0);
        }
        let rows = rows.into_iter().map(Shown::from).collect();
        let (groups, overlap) = self.groups(rows, &self.listed_accounts());
        (groups.iter().map(grouped).collect(), overlap)
    }

    fn groups<T: Listed>(&self, rows: Vec<T>, accounts: &[Account]) -> (Vec<Grouped<T>>, u32) {
        let snoozed = self.snoozed_emails(accounts);
        let ranks: std::collections::HashMap<String, usize> = {
            let settings = locked(&self.settings);
            let ids = settings.accounts.iter().map(|a| a.id.clone());
            ids.map(|id| {
                let rank = settings.account_rank(&id);
                (id, rank)
            })
            .collect()
        };
        listing::combine_copies(rows, &snoozed, |account| {
            account
                .and_then(|id| ranks.get(id).copied())
                .unwrap_or(usize::MAX)
        })
    }

    /// How many unread emails `accounts`' kept inboxes count more than once (0 while the
    /// preference is off). Disk.
    pub(crate) fn inbox_overlap(&self, accounts: &[Account]) -> u32 {
        if accounts.len() < 2 || !locked(&self.settings).deduplicate_mail {
            return 0;
        }
        let rows = self.kept_rows(View::Inbox, accounts);
        self.groups(rows, accounts).1
    }

    /// The rows of `accounts`' `view` as kept, each with its account. Disk.
    pub(crate) fn kept_rows(&self, view: View, accounts: &[Account]) -> Vec<Row> {
        let mut rows: Vec<Row> = Vec::new();
        for account in accounts {
            // One that cannot be opened (signed out, or removed meanwhile) is left out.
            let Ok(open) = self.connect(&account.id) else {
                continue;
            };
            // Each account keeps its own: every account's together is kept nowhere.
            let kept = listing::stored(&open.store, view, None).into_iter();
            rows.extend(kept.map(|mut row| {
                row.account = Some(account.id.clone());
                row
            }));
        }
        listing::sort_newest_first(&mut rows);
        rows
    }

    /// The emails read already in another account's inbox than `account`'s, as kept, for new
    /// mail that need not be told about again. Disk.
    pub(crate) fn read_elsewhere(&self, account: &str) -> std::collections::HashSet<EmailKey> {
        let mut others = self.accounts();
        others.retain(|a| a.id != account && !a.off);
        self.kept_rows(View::Inbox, &others)
            .iter()
            .filter(|row| !row.unread)
            .filter_map(Row::email_key)
            .collect()
    }

    /// `apply_many` for each account's part of `asked`, the accounts side by side, one
    /// outcome for each of `asked` in order. Network.
    fn apply_each(&self, asked: Vec<(String, String, ThreadAction)>) -> Vec<CopyOutcome> {
        // Each account's part: the action, and which of `asked` it is for.
        let mut parts: Vec<(&str, ThreadAction, Vec<usize>)> = Vec::new();
        for (at, (account, _, action)) in asked.iter().enumerate() {
            match parts
                .iter_mut()
                .find(|part| part.0 == account && part.1 == *action)
            {
                Some((_, _, places)) => places.push(at),
                None => parts.push((account, *action, vec![at])),
            }
        }
        let failed = |reason: String| ThreadOutcome::Failed { reason };
        let mut became = vec![failed("The change could not be made.".into()); asked.len()];
        std::thread::scope(|scope| {
            let running: Vec<_> = parts
                .iter()
                .map(|(account, action, places)| {
                    let threads: Vec<String> =
                        places.iter().map(|&at| asked[at].1.clone()).collect();
                    scope.spawn(move || {
                        self.apply_many(account.to_string(), threads, *action)
                            .unwrap_or_else(|error| vec![failed(error.to_string()); places.len()])
                    })
                })
                .collect();
            for ((_, _, places), part) in parts.iter().zip(running) {
                for (&at, outcome) in places.iter().zip(part.join().unwrap_or_default()) {
                    became[at] = outcome;
                }
            }
        });
        asked
            .into_iter()
            .zip(became)
            .map(|((account_id, thread_id, action), outcome)| CopyOutcome {
                account_id,
                thread_id,
                action,
                outcome,
            })
            .collect()
    }
}

#[uniffi::export]
impl Engine {
    /// `apply` on a row that stands for several accounts' copies of an email
    /// (`ThreadRow::copies`), or on several such rows at once (their copies together): done
    /// to each copy, in its own account, as the Mac does. A copy already starred, read and
    /// so on is left alone and is not in the answer, so Undo leaves it as it was. One
    /// outcome for each other copy, in order; an account that cannot be opened or that
    /// refuses never holds up the others. Offline, each waits in its account's queue.
    /// Keep the answer for Undo (`undo_on_copies`). Snooze and the labels are one account's:
    /// snooze the row's own thread, and the other copies leave the list until it wakes.
    /// Network.
    pub fn apply_to_copies(&self, copies: Vec<RowCopy>, action: ThreadAction) -> Vec<CopyOutcome> {
        let mut asked: Vec<(String, String, ThreadAction)> = Vec::new();
        for copy in copies.into_iter().filter(|copy| copy.takes(action)) {
            let one = (copy.account_id, copy.thread_id, action);
            if !asked.contains(&one) {
                asked.push(one);
            }
        }
        self.apply_each(asked)
    }

    /// Undoes what `apply_to_copies` did, on each copy it changed (not those that failed),
    /// with one tap. Nothing for an action without an Undo (`undo_action`). Network.
    pub fn undo_on_copies(&self, done: Vec<CopyOutcome>) -> Vec<CopyOutcome> {
        let asked = done
            .into_iter()
            .filter(|copy| !matches!(copy.outcome, ThreadOutcome::Failed { .. }))
            .filter_map(|copy| {
                let inverse = ThreadAction::from_change(copy.action.change().inverse()?);
                Some((copy.account_id, copy.thread_id, inverse))
            })
            .collect();
        self.apply_each(asked)
    }

    /// Which copy of an email a reply to it goes from (`start_answer` with its account and
    /// thread): the account the email was sent to, by its To, else the one it was delivered
    /// to, else the copy shown (the first). `None` only for no copies. The first copy's
    /// messages must have been read (`cached_thread`), else it is that one. Disk.
    pub fn copy_to_answer(&self, copies: Vec<RowCopy>) -> Option<RowCopy> {
        let first = copies.first()?;
        let header = self
            .connect(&first.account_id)
            .ok()
            .and_then(|open| listing::kept_thread(&open.store, &first.thread_id))
            .map(|row| row.header);
        let emails: Vec<(String, String)> = {
            let settings = locked(&self.settings);
            let of = |id: &str| settings.accounts.iter().find(|a| a.id == id);
            copies
                .iter()
                .filter_map(|copy| Some((copy.account_id.clone(), of(&copy.account_id)?)))
                .map(|(id, account)| (id, account.email.clone()))
                .collect()
        };
        let emails: Vec<(&str, &str)> = emails
            .iter()
            .map(|(id, email)| (id.as_str(), email.as_str()))
            .collect();
        let account = header.and_then(|header| listing::reply_account(&header, &emails));
        copies
            .iter()
            .find(|copy| Some(copy.account_id.as_str()) == account)
            .or(Some(first))
            .cloned()
    }

    /// The same for rows the app put together itself: every account's messages one row each
    /// (`messages_page` of each account's `mailbox`, with conversations off), each with its
    /// `account_id`. `rows` come back as they are, newest first, while
    /// `Preferences::deduplicate_mail` is off or for a mailbox that is not an inbox. Conversations'
    /// rows are combined where they are listed already (`every_mailbox`). Disk.
    pub fn combine_rows(&self, mailbox: Mailbox, rows: Vec<ThreadRow>) -> CombinedRows {
        let mut rows = rows;
        rows.sort_by_key(|row| std::cmp::Reverse(row.timestamp_ms));
        if !self.combines(View::every(mailbox.view().0)) {
            return CombinedRows {
                threads: rows,
                duplicate_unread: 0,
            };
        }
        let rows = rows.into_iter().map(Shown::from).collect();
        let (groups, duplicate_unread) = self.groups(rows, &self.listed_accounts());
        CombinedRows {
            threads: groups.iter().map(grouped).collect(),
            duplicate_unread,
        }
    }

    /// How many unread emails All inboxes counts more than once when the accounts' unread
    /// is added up, as kept: take it off that sum (`AllInboxesPage::duplicate_unread` says
    /// it for a page just listed). 0 while `Preferences::deduplicate_mail` is off. Disk.
    pub fn duplicate_unread(&self) -> u32 {
        self.inbox_overlap(&self.listed_accounts())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::{PREFERENCES, engine, fake_account};
    use nimbra_core::mail;
    use nimbra_core::testing::Fake;

    /// The email `<id@x>` as `thread` of an account's inbox.
    fn copy(thread: &str, id: &str, labels: &[&str], at: i64) -> mail::Summary {
        let mut row = Fake::thread(thread, labels, at);
        row.sender_address = "ana@example.com".into();
        row.authenticity = mail::Authenticity::Pass;
        row.message_ids = vec![format!("<{id}@example.org>")];
        row
    }

    fn shown_once(engine: &Engine, on: bool) {
        engine
            .change_settings(|settings| {
                settings.deduplicate_mail = on;
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn an_email_in_two_accounts_is_one_row_and_done_is_done_and_undone_in_both() {
        let _held = locked(&PREFERENCES);
        let engine = engine();
        let (first, one) = fake_account(&engine, "copies-one@example.com");
        let (second, two) = fake_account(&engine, "copies-two@example.com");
        let unread = &["INBOX", "UNREAD"];
        one.add(copy("c1", "copies", unread, 5));
        two.add(copy("c2", "copies", &["INBOX", "UNREAD", "STARRED"], 6));
        let mine = |rows: &[ThreadRow]| -> Vec<ThreadRow> {
            let ours = |row: &&ThreadRow| row.id == "c1" || row.id == "c2";
            rows.iter().filter(ours).cloned().collect()
        };
        assert_eq!(mine(&engine.all_inboxes(0).unwrap().threads).len(), 2);

        shown_once(&engine, true);
        let page = engine.all_inboxes(0).unwrap();
        let rows = mine(&page.threads);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].unread && rows[0].starred);
        assert_eq!(rows[0].timestamp_ms, 6);
        assert_eq!(rows[0].copies.len(), 2);
        assert!(page.duplicate_unread >= 1);
        // As kept, too, and off the badge.
        for id in [&first, &second] {
            engine.refresh_mailbox(id.clone(), Mailbox::Inbox).unwrap();
        }
        let kept = mine(&engine.cached_all_inboxes().unwrap());
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].copies, rows[0].copies);
        let accounts: Vec<Account> = engine
            .accounts()
            .into_iter()
            .filter(|a| a.id == first || a.id == second)
            .collect();
        assert_eq!(engine.inbox_overlap(&accounts), 1);

        // The app's own rows of each account's messages, the same way.
        let apart = vec![
            ThreadRow {
                account_id: Some(first.clone()),
                copies: Vec::new(),
                ..engine.thread_summary(first.clone(), "c1".into()).unwrap()
            },
            ThreadRow {
                account_id: Some(second.clone()),
                ..engine.thread_summary(second.clone(), "c2".into()).unwrap()
            },
        ];
        let together = engine.combine_rows(Mailbox::Inbox, apart.clone());
        assert_eq!(together.threads.len(), 1);
        assert_eq!(together.threads[0].copies, rows[0].copies);
        assert_eq!(together.duplicate_unread, 1);
        assert_eq!(engine.combine_rows(Mailbox::Sent, apart).threads.len(), 2);

        // The star is one copy's already: only the other gets it, and loses it on Undo.
        let starred = engine.apply_to_copies(rows[0].copies.clone(), ThreadAction::Star);
        assert_eq!(starred.len(), 1);
        assert_eq!(starred[0].account_id, first);
        engine.undo_on_copies(starred);
        assert!(!one.labels_of("c1").contains(&"STARRED".to_string()));
        assert!(two.labels_of("c2").contains(&"STARRED".to_string()));

        // Done in both; offline, one waits, and Undo still reaches both.
        two.offline.store(true, std::sync::atomic::Ordering::SeqCst);
        let done = engine.apply_to_copies(rows[0].copies.clone(), ThreadAction::Done);
        let of = |id: &str| done.iter().find(|c| c.account_id == id).unwrap();
        assert_eq!(of(&first).outcome, ThreadOutcome::Done);
        assert_eq!(of(&second).outcome, ThreadOutcome::Queued);
        assert!(!one.labels_of("c1").contains(&"INBOX".to_string()));
        two.offline
            .store(false, std::sync::atomic::Ordering::SeqCst);
        engine.catch_up(second.clone()).unwrap();
        assert!(!two.labels_of("c2").contains(&"INBOX".to_string()));
        assert_eq!(engine.undo_on_copies(done).len(), 2);
        assert!(one.labels_of("c1").contains(&"INBOX".to_string()));
        assert!(two.labels_of("c2").contains(&"INBOX".to_string()));

        shown_once(&engine, false);
        engine.remove_account(first).unwrap();
        engine.remove_account(second).unwrap();
    }

    #[test]
    fn undo_before_the_queue_is_made_is_not_undone_by_it() {
        let engine = engine();
        let (id, fake) = fake_account(&engine, "undo-queued@example.com");
        for thread in ["q1", "q2", "q3"] {
            fake.add(Fake::thread(thread, &["INBOX"], 5));
        }
        let row = |thread: &str| RowCopy {
            account_id: id.clone(),
            thread_id: thread.into(),
            unread: false,
            starred: false,
        };
        let offline = |on| fake.offline.store(on, std::sync::atomic::Ordering::SeqCst);
        offline(true);
        let done = engine.apply_to_copies(vec![row("q1")], ThreadAction::Done);
        assert_eq!(done[0].outcome, ThreadOutcome::Queued);
        engine
            .apply(id.clone(), "q2".into(), ThreadAction::Done)
            .unwrap();
        offline(false);
        // Online again, what waited not made yet: each Undo waits its turn after it.
        let undone = engine.undo_on_copies(done);
        assert_eq!(undone[0].outcome, ThreadOutcome::Queued);
        let undone = engine.apply(id.clone(), "q2".into(), ThreadAction::MoveToInbox);
        assert_eq!(undone.unwrap(), ActionOutcome::Queued);
        // One nothing waits for goes at once, also among others that wait.
        let many = vec!["q1".to_string(), "q3".to_string()];
        assert_eq!(
            engine
                .apply_many(id.clone(), many, ThreadAction::Star)
                .unwrap(),
            [ThreadOutcome::Queued, ThreadOutcome::Done]
        );
        assert_eq!(engine.catch_up(id.clone()).unwrap().changes, 5);
        for thread in ["q1", "q2"] {
            assert!(fake.labels_of(thread).contains(&"INBOX".to_string()));
        }
        assert!(fake.labels_of("q1").contains(&"STARRED".to_string()));
        let now = engine.apply(id.clone(), "q1".into(), ThreadAction::Unstar);
        assert_eq!(now.unwrap(), ActionOutcome::Done);
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn a_reply_goes_from_the_account_the_email_was_sent_to() {
        let engine = engine();
        let (first, one) = fake_account(&engine, "reply-one@example.com");
        let (second, _two) = fake_account(&engine, "reply-two@example.com");
        one.add(copy("r1", "reply", &["INBOX"], 5));
        engine
            .refresh_mailbox(first.clone(), Mailbox::Inbox)
            .unwrap();
        engine.read_thread(first.clone(), "r1".into()).unwrap();
        let copy = |account: &str, thread: &str| RowCopy {
            account_id: account.into(),
            thread_id: thread.into(),
            unread: false,
            starred: false,
        };
        let named = |first_address: &str, second_address: &str| {
            engine
                .change_settings(|settings| {
                    for account in &mut settings.accounts {
                        if account.id == first {
                            account.email = first_address.into();
                        } else if account.id == second {
                            account.email = second_address.into();
                        }
                    }
                    Ok(())
                })
                .unwrap();
        };
        let copies = vec![copy(&first, "r1"), copy(&second, "r2")];
        // The mail's To is reply-one@: the second account's address, whose copy is not the
        // one shown, then the first's.
        named("list@example.com", "reply-one@example.com");
        assert_eq!(
            engine.copy_to_answer(copies.clone()),
            Some(copies[1].clone())
        );
        named("reply-one@example.com", "reply-two@example.com");
        assert_eq!(
            engine.copy_to_answer(copies.clone()),
            Some(copies[0].clone())
        );
        // Not read here: the copy shown.
        let copies = vec![copy(&second, "r2"), copy(&first, "r1")];
        assert_eq!(
            engine.copy_to_answer(copies.clone()),
            Some(copies[0].clone())
        );
        assert_eq!(engine.copy_to_answer(Vec::new()), None);
        engine.remove_account(first).unwrap();
        engine.remove_account(second).unwrap();
    }

    #[test]
    fn grouped_rows_keep_urgent_from_any_copy() {
        let mut primary = ThreadRow::from(&Row {
            id: Some("p".into()),
            account: Some("a1".into()),
            ..Default::default()
        });
        primary.urgent = false;
        let mut duplicate = ThreadRow::from(&Row {
            id: Some("d".into()),
            account: Some("a2".into()),
            ..Default::default()
        });
        duplicate.urgent = true;

        let shown_dup = Shown::from(duplicate);
        assert!(shown_dup.row.urgent);

        let group = Grouped {
            primary: Shown::from(primary),
            duplicates: vec![shown_dup],
            unread: false,
            starred: false,
            has_attachments: None,
            has_invite: None,
            timestamp_ms: 10,
        };
        assert!(grouped(&group).urgent);

        let calm = Grouped {
            primary: Shown::from(ThreadRow::from(&Row::default())),
            duplicates: vec![Shown::from(ThreadRow::from(&Row::default()))],
            unread: false,
            starred: false,
            has_attachments: None,
            has_invite: None,
            timestamp_ms: 10,
        };
        assert!(!grouped(&calm).urgent);
    }
}
