//! `Engine`: the Screener (`nimbra_core::screener`; the apps call it Gatekeeper). Mail from
//! someone the user does not know waits here for an answer instead of showing in an inbox,
//! counting or notifying. The inbox lists, their counts and `check_for_changes` leave it out
//! by themselves; this is what turns it on, lists who waits, and answers them.

use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError, RwLock};

use nimbra_core::listing::Row;
use nimbra_core::mail::{self, View};
use nimbra_core::system_contacts::SystemBook;
use nimbra_core::{blocking, listing, screener};

use crate::engine::{Engine, Open, locked, now_ms};
use crate::error::{NimbraError, Result};
use crate::types::*;

/// An answer given here, for `Engine::undo_sender_answer`.
#[derive(Clone)]
pub(crate) struct SenderAnswer {
    account: String,
    address: String,
    let_in: bool,
    /// Their threads that waited.
    rows: Vec<Row>,
    /// Every thread of theirs that blocking took from the inbox, and whether it was unread.
    taken: Vec<(String, bool)>,
}

/// How many answers can be undone at most: the apps offer the last one or two.
const ANSWERS_MOST: usize = 20;

/// Who is known on this device whatever the server says: the user's own addresses, and the
/// contacts handed over. As of the last `Engine::judged`.
struct Known {
    own: Vec<String>,
    book: Option<Arc<SystemBook>>,
}

static KNOWN: RwLock<Known> = RwLock::new(Known {
    own: Vec::new(),
    book: None,
});

fn is_known(address: &str) -> bool {
    let known = KNOWN.read().unwrap_or_else(PoisonError::into_inner);
    known.own.iter().any(|own| own == address)
        || (known.book.as_ref()).is_some_and(|book| book.name_of(address).is_some())
}

fn bare(address: &str) -> Result<String> {
    let address = mail::address_of(address).trim().to_lowercase();
    if !mail::is_address(&address) {
        return Err(NimbraError::invalid("That is not an email address."));
    }
    Ok(address)
}

/// Unread and total of what waits among the threads `label` counts: only the inbox and its
/// categories leave waiting mail out. Memory only.
fn held_in(gate: &screener::Gate, label: &str) -> (u32, u32) {
    if !gate.on || !(label == "INBOX" || label.starts_with("CATEGORY_")) {
        return (0, 0);
    }
    let held = gate
        .waiting
        .iter()
        .filter(|row| row.labels.iter().any(|l| l == label));
    held.fold((0, 0), |(unread, total), row| {
        (unread + u32::from(row.unread), total + 1)
    })
}

impl Open {
    /// The number the server gives for a label, without the mail that waits. Disk.
    pub(crate) fn without_waiting(
        &self,
        counts: impl IntoIterator<Item = LabelCount>,
    ) -> Vec<LabelCount> {
        let gate = screener::load(&self.store);
        counts
            .into_iter()
            .map(|count| {
                let (unread, total) = held_in(&gate, &count.label_id);
                LabelCount {
                    unread: count.unread.saturating_sub(unread),
                    total: count.total.saturating_sub(total),
                    ..count
                }
            })
            .collect()
    }

    /// Threads that waited are in the inbox again: in the kept lists at once, and listed
    /// afresh next time, as the change feed says nothing of them. Disk.
    fn show_again(&self, rows: &[Row]) -> Result<()> {
        listing::show_again(&self.store, rows)?;
        self.shown_again.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl Engine {
    /// Runs `look`, which lists or checks an account's mail and so may judge it
    /// (`screener::judge`), and puts back in the inbox who was found to be known meanwhile.
    pub(crate) fn judged<T>(&self, open: &Open, look: impl FnOnce() -> T) -> T {
        let before = screener::load(&open.store);
        if !before.on {
            return look();
        }
        let own: Vec<String> = locked(&self.settings)
            .accounts
            .iter()
            .flat_map(|a| a.addresses())
            .map(|address| address.trim().to_lowercase())
            .collect();
        // Without the contacts, the servers are asked about everyone.
        let book = self.system_book().ok();
        *KNOWN.write().unwrap_or_else(PoisonError::into_inner) = Known { own, book };
        screener::set_saved_contacts(is_known);
        let done = look();
        let gate = screener::load(&open.store);
        let known: Vec<Row> = before
            .waiting
            .into_iter()
            .filter(|row| gate.on && !gate.holds_row(row))
            .filter(|row| !gate.waiting.iter().any(|w| w.id == row.id))
            // Read, moved or deleted elsewhere, it is not in the inbox to be shown.
            .filter(|row| gate.lets_through(row))
            .collect();
        if !known.is_empty() && open.show_again(&known).is_err() {
            eprintln!("nimbra: could not list a conversation let in");
        }
        done
    }

    /// The accounts asked about: one, or those of the Space shown.
    fn screened_accounts(&self, account_id: Option<String>) -> Result<Vec<(String, Arc<Open>)>> {
        match account_id {
            Some(id) => Ok(vec![(id.clone(), self.connect(&id)?)]),
            None => Ok(self
                .listed_accounts()
                .into_iter()
                // One that cannot be opened (signed out) is left out.
                .filter_map(|a| Some((a.id.clone(), self.connect(&a.id).ok()?)))
                .collect()),
        }
    }

    fn waiting_rows(&self, accounts: &[(String, Arc<Open>)], every: bool) -> Vec<ThreadRow> {
        let mut rows: Vec<Row> = Vec::new();
        for (id, open) in accounts {
            let gate = screener::load(&open.store);
            if gate.on {
                rows.extend(gate.waiting.into_iter().map(|mut row| {
                    row.account = every.then(|| id.clone());
                    row
                }));
            }
        }
        listing::sort_newest_first(&mut rows);
        let account = accounts.first().filter(|_| !every).map(|(id, _)| &**id);
        self.shown_rows(
            account,
            View::Screener,
            rows.iter().map(ThreadRow::from).collect(),
        )
    }

    fn remember_answer(&self, answer: SenderAnswer) {
        let mut answers = locked(&self.answers);
        answers.retain(|a| (&a.account, &a.address) != (&answer.account, &answer.address));
        answers.push(answer);
        let over = answers.len().saturating_sub(ANSWERS_MOST);
        answers.drain(..over);
    }
}

/// A sender's threads among those waiting. Disk.
fn waiting_from(open: &Open, address: &str) -> Vec<Row> {
    screener::load(&open.store)
        .waiting
        .into_iter()
        .filter(|row| {
            mail::address_of(&row.sender_address)
                .trim()
                .eq_ignore_ascii_case(address)
        })
        .collect()
}

#[uniffi::export]
impl Engine {
    /// Whether the account holds back mail from people the user does not know. Off until
    /// `set_screener`. Each device has its own, with its own answers: no server keeps them,
    /// and a settings backup does not carry them. Disk.
    pub fn screener_on(&self, account_id: String) -> Result<bool> {
        Ok(screener::load(&self.connect(&account_id)?.store).on)
    }

    /// Turns the account's Screener on, for mail that comes from now on, or off: then what
    /// waited is in the inbox again, as unread as it was. The senders let in are kept for
    /// the next time. List the inbox again after. Disk.
    pub fn set_screener(&self, account_id: String, on: bool) -> Result<()> {
        let open = self.connect(&account_id)?;
        let before = screener::load(&open.store);
        screener::set_on(&open.store, on, now_ms())?;
        locked(&self.answers).retain(|a| a.account != account_id);
        if before.on && !on {
            open.show_again(&before.waiting)?;
        }
        Ok(())
    }

    /// The conversations that wait for an answer, newest first: an account's, or with `nil`
    /// those of every account of the Space shown (`space_accounts`), each with its account.
    /// As last looked up: listing an inbox, `check_for_changes` and `check_screener` bring
    /// it up to date. They open and take actions as any other. Disk.
    pub fn screener_waiting(&self, account_id: Option<String>) -> Result<Vec<ThreadRow>> {
        let every = account_id.is_none();
        let accounts = self.screened_accounts(account_id)?;
        Ok(self.waiting_rows(&accounts, every))
    }

    /// `screener_waiting`, once the inboxes were looked through again for who waits: for
    /// when the user opens the list. Offline, it is as it was. Network (nothing for an
    /// account whose Screener is off).
    pub fn check_screener(&self, account_id: Option<String>) -> Result<Vec<ThreadRow>> {
        let every = account_id.is_none();
        let accounts = self.screened_accounts(account_id)?;
        std::thread::scope(|scope| {
            for (_, open) in &accounts {
                scope.spawn(|| self.judged(open, || screener::check(&*open.client, &open.store)));
            }
        });
        Ok(self.waiting_rows(&accounts, every))
    }

    /// Accept: the sender's mail reaches the inbox, what waited and from now on. It is in
    /// `cached_threads` at once, also offline. Disk.
    pub fn let_sender_in(&self, account_id: String, address: String) -> Result<()> {
        let address = bare(&address)?;
        let open = self.connect(&account_id)?;
        let rows = waiting_from(&open, &address);
        screener::allow(&open.store, &address)?;
        open.show_again(&rows)?;
        self.remember_answer(SenderAnswer {
            account: account_id,
            address,
            let_in: true,
            rows,
            taken: Vec::new(),
        });
        Ok(())
    }

    /// Block, for a sender who waits: as `block_sender`, all of their threads that wait put
    /// away in the Blocked label. When it fails (offline, say) nobody is blocked and they
    /// wait for an answer again. Network.
    pub fn block_waiting_sender(&self, account_id: String, address: String) -> Result<()> {
        let address = bare(&address)?;
        let open = self.connect(&account_id)?;
        let rows = waiting_from(&open, &address);
        let moved = match blocking::block_and_tell(&*open.client, &open.store, &address) {
            Ok((_, moved)) => moved,
            Err(error) => {
                blocking::set(&open.store, &address, false)?;
                screener::ask_again(&open.store, &address, &rows)?;
                return Err(error.into());
            }
        };
        // Those that waited, and any that came since or was let through for someone else in it.
        let mut taken: Vec<(String, bool)> = rows
            .iter()
            .filter_map(|row| Some((row.id.clone()?, row.unread)))
            .collect();
        for thread in moved.iter().filter(|t| blocking::is_from(t, &address)) {
            if !taken.iter().any(|(id, _)| *id == thread.id) {
                taken.push((thread.id.clone(), thread.unread));
            }
        }
        self.unstar_blocked(&account_id, &address)?;
        self.recount_inbox(&account_id, &open);
        self.remember_answer(SenderAnswer {
            account: account_id,
            address,
            let_in: false,
            rows,
            taken,
        });
        Ok(())
    }

    /// Undoes `let_sender_in` or `block_waiting_sender`: the sender waits for an answer
    /// again, and blocked mail is back in the inbox on the server, as unread as it was. For
    /// the Undo offered right after an answer: once the app was closed, `invalid`. Network
    /// (after Accept it works offline too).
    pub fn undo_sender_answer(&self, account_id: String, address: String) -> Result<()> {
        let address = bare(&address)?;
        let open = self.connect(&account_id)?;
        let answer = locked(&self.answers)
            .iter()
            .find(|a| a.account == account_id && a.address == address)
            .cloned()
            .ok_or_else(|| NimbraError::invalid("There is no such answer to undo."))?;
        if !answer.let_in {
            let taken = answer.taken.iter().map(|(id, unread)| (&**id, *unread));
            blocking::put_back(&*open.client, &open.store, taken)?;
            blocking::set(&open.store, &address, false)?;
            self.restar_unblocked(&account_id, &address)?;
        }
        screener::ask_again(&open.store, &address, &answer.rows)?;
        // Undone: a failure above leaves it to be tried again.
        locked(&self.answers).retain(|a| a.account != account_id || a.address != address);
        if !answer.let_in {
            self.recount_inbox(&account_id, &open);
        }
        self.judged(&open, || screener::check(&*open.client, &open.store));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering::SeqCst;

    use nimbra_core::testing::Fake;
    use nimbra_core::{blocking, screener};

    use crate::engine::tests::{PREFERENCES, engine, fake_account};
    use crate::engine::{Engine, locked, now_ms};
    use crate::types::*;

    /// Mail from `id`@example.com that comes in after the Screener was turned on.
    fn new_mail(id: &str) -> nimbra_core::mail::Summary {
        Fake::thread(id, &["INBOX", "UNREAD"], now_ms() + 60_000)
    }

    /// An account with old mail, its Screener on, and then mail from a stranger ("new").
    fn screened(engine: &Engine, email: &str) -> (String, Arc<Fake>) {
        let (id, fake) = fake_account(engine, email);
        fake.add(Fake::thread("old", &["INBOX", "UNREAD"], 1));
        assert!(!engine.screener_on(id.clone()).unwrap(), "off at first");
        engine.set_screener(id.clone(), true).unwrap();
        fake.add(new_mail("new"));
        (id, fake)
    }

    fn ids(rows: Vec<ThreadRow>) -> Vec<String> {
        rows.into_iter().map(|row| row.id).collect()
    }

    fn listed(engine: &Engine, id: &str) -> Vec<String> {
        let page = engine.refresh_mailbox(id.into(), Mailbox::Inbox).unwrap();
        ids(page.threads)
    }

    fn kept(engine: &Engine, id: &str) -> Vec<String> {
        ids(engine.cached_threads(id.into(), Mailbox::Inbox).unwrap())
    }

    fn waiting(engine: &Engine, id: &str) -> Vec<String> {
        ids(engine.screener_waiting(Some(id.into())).unwrap())
    }

    /// Unread and total of the inbox, as the server is asked and as kept.
    fn inbox_counts(engine: &Engine, id: &str) -> [(u32, u32); 2] {
        let asked = engine.counts(id.into(), vec!["INBOX".into()]).unwrap();
        let kept = engine.cached_counts(id.into()).unwrap();
        [asked, kept].map(|counts| {
            let inbox = counts.iter().find(|c| c.label_id == "INBOX").unwrap();
            (inbox.unread, inbox.total)
        })
    }

    #[test]
    fn a_strangers_mail_waits_and_is_neither_listed_nor_counted() {
        let engine = engine();
        let (id, fake) = screened(&engine, "waits@example.org");
        assert_eq!(listed(&engine, &id), ["old"]);
        assert_eq!(kept(&engine, &id), ["old"]);
        assert_eq!(waiting(&engine, &id), ["new"]);
        assert_eq!(inbox_counts(&engine, &id), [(1, 1); 2]);
        assert_eq!(fake.labels_of("new"), ["INBOX", "UNREAD"], "not moved");

        // Nor one message at a time, nor among every account's.
        let messages = engine
            .messages_page(id.clone(), Mailbox::Inbox, None, 50)
            .unwrap();
        assert!(ids(messages.threads).iter().all(|row| !row.contains("new")));
        let every = engine.all_inboxes(30).unwrap();
        let theirs = |rows: Vec<ThreadRow>| {
            let mut rows = rows;
            rows.retain(|row| row.account_id.as_deref() == Some(&id));
            ids(rows)
        };
        assert_eq!(theirs(every.threads), ["old"]);
        let unread = every.unread.iter().find(|c| c.label_id == id).unwrap();
        assert_eq!(unread.unread, 1);
        assert_eq!(theirs(engine.screener_waiting(None).unwrap()), ["new"]);
    }

    #[test]
    fn mail_that_waits_does_not_notify() {
        let engine = engine();
        let (id, fake) = screened(&engine, "silent@example.org");
        let first = engine.check_for_changes(id.clone(), None).unwrap();
        fake.add(new_mail("other"));
        *fake.changes.lock().unwrap() = nimbra_core::mail::Changes {
            latest: "9".into(),
            threads: vec!["other".into(), "old".into()],
            new_unread_inbox: vec!["other".into(), "old".into()],
            ..Default::default()
        };
        let news = engine
            .check_for_changes(id.clone(), Some(first.cursor))
            .unwrap();
        assert_eq!(news.new_unread_inbox, ["old"]);
        let mut held = waiting(&engine, &id);
        held.sort();
        assert_eq!(held, ["new", "other"]);
    }

    #[test]
    fn accepted_their_mail_is_in_the_inbox_at_once_and_undo_takes_it_back() {
        let engine = engine();
        let (id, fake) = screened(&engine, "accepts@example.org");
        assert_eq!(listed(&engine, &id), ["old"]);
        fake.offline.store(true, SeqCst);
        engine
            .let_sender_in(id.clone(), "New <NEW@example.com>".into())
            .unwrap();
        assert_eq!(kept(&engine, &id), ["new", "old"], "also offline");
        assert!(waiting(&engine, &id).is_empty());
        engine
            .undo_sender_answer(id.clone(), "new@example.com".into())
            .unwrap();
        assert_eq!(kept(&engine, &id), ["old"]);
        assert_eq!(waiting(&engine, &id), ["new"]);
        assert!(
            engine
                .undo_sender_answer(id.clone(), "new@example.com".into())
                .is_err(),
            "undone once"
        );

        fake.offline.store(false, SeqCst);
        engine
            .let_sender_in(id.clone(), "new@example.com".into())
            .unwrap();
        // The change feed says nothing of it: the inbox is listed afresh.
        assert_eq!(listed(&engine, &id), ["new", "old"]);
        assert_eq!(inbox_counts(&engine, &id), [(2, 2); 2]);
        fake.add(Fake::thread("new", &["INBOX"], now_ms() + 120_000));
        assert!(waiting(&engine, &id).is_empty(), "from now on");
    }

    #[test]
    fn someone_found_to_be_known_while_the_inbox_is_listed_is_in_that_listing() {
        let engine = engine();
        let (id, fake) = screened(&engine, "meanwhile@example.org");
        fake.searches_fail.store(true, SeqCst);
        assert_eq!(listed(&engine, &id), ["old"]);
        assert_eq!(waiting(&engine, &id), ["new"], "not looked up yet");
        fake.searches_fail.store(false, SeqCst);
        let mut before = Fake::thread("before", &[], 1);
        before.sender_address = "new@example.com".into();
        before.senders = vec!["new@example.com".into()];
        fake.add(before);
        // The change feed says nothing of the mail that waited.
        assert_eq!(listed(&engine, &id), ["new", "old"]);
        assert!(waiting(&engine, &id).is_empty());
    }

    #[test]
    fn blocked_their_mail_is_put_away_and_undo_brings_it_back_unread() {
        let engine = engine();
        let (id, fake) = screened(&engine, "blocks@example.org");
        listed(&engine, &id);
        // Another of theirs, come since the list was looked at: blocked with it.
        let mut since = new_mail("since");
        since.sender_address = "new@example.com".into();
        since.senders = vec!["new@example.com".into()];
        fake.add(since);
        engine
            .block_waiting_sender(id.clone(), "new@example.com".into())
            .unwrap();
        for theirs in ["new", "since"] {
            assert!(!fake.labels_of(theirs).contains(&"INBOX".to_string()));
        }
        assert!(waiting(&engine, &id).is_empty());
        assert_eq!(listed(&engine, &id), ["old"]);
        assert_eq!(inbox_counts(&engine, &id), [(1, 1); 2]);
        assert_eq!(
            engine.blocked_senders(id.clone()).unwrap(),
            ["new@example.com"]
        );

        engine
            .undo_sender_answer(id.clone(), "new@example.com".into())
            .unwrap();
        for theirs in ["new", "since"] {
            let labels = fake.labels_of(theirs);
            assert!(labels.iter().any(|l| l == "INBOX") && labels.iter().any(|l| l == "UNREAD"));
        }
        assert!(engine.blocked_senders(id.clone()).unwrap().is_empty());
        let mut again = waiting(&engine, &id);
        again.sort();
        assert_eq!(again, ["new", "since"]);
        assert_eq!(listed(&engine, &id), ["old"]);
    }

    #[test]
    fn a_block_that_fails_leaves_them_waiting() {
        let engine = engine();
        let (id, fake) = screened(&engine, "refused@example.org");
        listed(&engine, &id);
        fake.offline.store(true, SeqCst);
        assert!(
            engine
                .block_waiting_sender(id.clone(), "new@example.com".into())
                .is_err()
        );
        assert_eq!(waiting(&engine, &id), ["new"]);
        assert!(engine.blocked_senders(id.clone()).unwrap().is_empty());
        let store = &engine.connect(&id).unwrap().store;
        assert!(!screener::load(store).known.contains("new@example.com"));
        assert!(blocking::load(store).senders.is_empty());
    }

    #[test]
    fn what_is_done_to_mail_that_waits_is_seen_there() {
        let engine = engine();
        let (id, fake) = screened(&engine, "acts@example.org");
        fake.add(new_mail("other"));
        listed(&engine, &id);
        assert_eq!(inbox_counts(&engine, &id)[0], (1, 1));
        engine
            .apply(id.clone(), "new".into(), ThreadAction::MarkRead)
            .unwrap();
        let rows = engine.screener_waiting(Some(id.clone())).unwrap();
        assert!(!rows.iter().find(|row| row.id == "new").unwrap().unread);
        assert_eq!(inbox_counts(&engine, &id)[0], (1, 1), "only what is unread");
        engine
            .apply_many(id.clone(), vec!["new".into()], ThreadAction::Done)
            .unwrap();
        assert_eq!(waiting(&engine, &id), ["other"]);
        engine
            .apply(id.clone(), "new".into(), ThreadAction::MoveToInbox)
            .unwrap();
        let checked = engine.check_screener(Some(id.clone())).unwrap();
        assert_eq!(checked.len(), 2, "back, it waits again");
        engine
            .snooze(id.clone(), "other".into(), now_ms() + 3_600_000, false)
            .unwrap();
        assert_eq!(waiting(&engine, &id), ["new"]);
    }

    #[test]
    fn turned_off_what_waited_is_back() {
        let engine = engine();
        let (id, _) = screened(&engine, "off@example.org");
        listed(&engine, &id);
        engine.set_screener(id.clone(), false).unwrap();
        assert!(!engine.screener_on(id.clone()).unwrap());
        assert_eq!(kept(&engine, &id), ["new", "old"], "at once");
        assert_eq!(listed(&engine, &id), ["new", "old"]);
        assert!(waiting(&engine, &id).is_empty());
        assert_eq!(inbox_counts(&engine, &id), [(2, 2); 2]);
    }

    #[test]
    fn the_answers_stay_when_the_kept_mail_is_cleared() {
        let engine = engine();
        let (id, fake) = screened(&engine, "clears@example.org");
        listed(&engine, &id);
        engine
            .let_sender_in(id.clone(), "new@example.com".into())
            .unwrap();
        fake.add(new_mail("other"));
        let open = engine.connect(&id).unwrap();
        nimbra_core::accounts::clear_kept_mail(&open.store, &*open.client);
        assert!(engine.screener_on(id.clone()).unwrap());
        assert_eq!(listed(&engine, &id), ["new", "old"]);
        assert_eq!(waiting(&engine, &id), ["other"]);
    }

    #[test]
    fn the_users_own_addresses_and_contacts_are_known() {
        let engine = engine();
        let _held = locked(&PREFERENCES);
        let (id, fake) = screened(&engine, "own@example.org");
        // Another account of the user's writes to this one.
        fake_account(&engine, "mine@example.com");
        fake.add(new_mail("mine"));
        assert_eq!(listed(&engine, &id), ["mine", "old"]);
        let contact = |emails: &[&str]| crate::system_contacts::SystemContact {
            identifier: "ana".into(),
            name: "Ana".into(),
            given: String::new(),
            family: String::new(),
            nickname: String::new(),
            organization: String::new(),
            emails: emails
                .iter()
                .map(|address| crate::system_contacts::ContactEmail {
                    address: address.to_string(),
                    label: String::new(),
                })
                .collect(),
            thumbnail: None,
            is_me: false,
        };
        fake.add(new_mail("friend"));
        engine.check_screener(Some(id.clone())).unwrap();
        assert_eq!(kept(&engine, &id), ["mine", "old"]);
        assert_eq!(waiting(&engine, &id), ["friend", "new"]);
        // Saved as a contact after: found at the next look, and in the inbox then.
        let book = Arc::new(nimbra_core::system_contacts::SystemBook::open(Arc::new(
            nimbra_core::store::Store::temp(),
        )));
        *locked(&engine.system) = Some(book);
        engine
            .set_system_contacts(vec![contact(&["friend@example.com"])])
            .unwrap();
        fake.add(Fake::thread("friend", &["INBOX"], now_ms() + 90_000));
        engine.check_screener(Some(id.clone())).unwrap();
        assert_eq!(waiting(&engine, &id), ["new"]);
        assert!(kept(&engine, &id).contains(&"friend".to_string()));
        *locked(&engine.system) = None;
    }
}
