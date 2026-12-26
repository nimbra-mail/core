//! A message from Send until Gmail has it. It is kept in its account's store meanwhile, so
//! that quitting or switching accounts cannot lose it, and one that may already have gone
//! out is never sent again by itself. What was being written at quit is kept the same way,
//! for Drafts only.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::mail;
use crate::store::Store;

const RECORD: &str = "sending-";

#[derive(Clone, Serialize, Deserialize)]
pub struct QueuedMail {
    pub draft_id: Option<String>,
    pub outgoing: mail::Outgoing,
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub enum Stage {
    /// Has not left this Mac: safe to send.
    Held,
    /// A request is out. Found like this at launch, it may or may not have been sent.
    Out,
    /// A request was out and its answer never came: it may or may not have been sent.
    Unsure,
    /// Gmail said no.
    Refused,
    /// Was still being written at quit: for Drafts, never to be sent.
    Writing,
    /// The same, with a time to send it that was not saved yet.
    Unscheduled,
    /// Discarded at quit: its draft is to be deleted, and nothing sent or saved.
    Discarded,
    /// Sent, taken back, or handed on.
    Over,
}

#[derive(Serialize, Deserialize)]
struct Record {
    stage: Stage,
    mail: QueuedMail,
}

/// A `Record` as it is written, from what a job holds.
#[derive(Serialize)]
struct Written<'a> {
    stage: Stage,
    mail: WrittenMail<'a>,
}

#[derive(Serialize)]
struct WrittenMail<'a> {
    draft_id: &'a Option<String>,
    outgoing: &'a mail::Outgoing,
}

struct State {
    stage: Stage,
    /// Its server took it, whatever became of the job since.
    sent: bool,
    draft_id: Option<String>,
    /// Shared with a write under way, so that taking a copy to write is no work.
    outgoing: Arc<mail::Outgoing>,
    store: Option<Arc<Store>>,
    /// Held for as long as this copy of Nimbra looks after the message, so that another
    /// does not send it as left behind. The system lets go of it however the app ends.
    claim: Option<std::fs::File>,
}

impl State {
    fn new(stage: Stage, mail: QueuedMail, store: Option<Arc<Store>>) -> Self {
        State {
            stage,
            sent: false,
            draft_id: mail.draft_id,
            outgoing: Arc::new(mail.outgoing),
            store,
            claim: None,
        }
    }
}

pub struct Job {
    pub account: String,
    /// The composer it came from; none for one found at launch.
    pub composer: Option<u64>,
    client: Arc<mail::Client>,
    name: String,
    /// It is on disk.
    kept: AtomicBool,
    /// Held only for moments, never while writing or asking the keychain: the main thread
    /// takes it (Undo, the subject for a notice).
    state: Mutex<State>,
    changed: Condvar,
    /// One write at a time, in order, outside `state`.
    writing: Mutex<()>,
}

/// Jobs ready for the usual recovery decisions, and whether any could not be checked.
/// An incomplete scan says nothing about whether a particular message was delivered.
#[derive(Default)]
pub struct Recovery {
    pub jobs: Vec<Arc<Job>>,
    pub incomplete: bool,
}

impl Job {
    /// `store` is the account's when that is open; otherwise `keep` opens it.
    pub fn new(
        account: String,
        composer: u64,
        client: Arc<mail::Client>,
        store: Option<Arc<Store>>,
        mail: QueuedMail,
    ) -> anyhow::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            account,
            composer: Some(composer),
            client,
            name: format!("{RECORD}{}", mail::random_hex(8)?),
            kept: AtomicBool::new(false),
            state: Mutex::new(State::new(Stage::Held, mail, store)),
            changed: Condvar::new(),
            writing: Mutex::new(()),
        }))
    }

    /// One that was still open at quit: `stage` is `Writing`, `Unscheduled` or `Discarded`.
    pub fn unfinished(
        account: String,
        composer: u64,
        client: Arc<mail::Client>,
        store: Option<Arc<Store>>,
        mail: QueuedMail,
        stage: Stage,
    ) -> anyhow::Result<Arc<Self>> {
        let job = Job::new(account, composer, client, store, mail)?;
        job.state().stage = stage;
        Ok(job)
    }

    /// One from the offline queue of earlier versions.
    pub fn queued(
        account: &str,
        client: &Arc<mail::Client>,
        store: &Arc<Store>,
        mail: QueuedMail,
    ) -> anyhow::Result<Arc<Self>> {
        Job::new(
            account.to_string(),
            0,
            client.clone(),
            Some(store.clone()),
            mail,
        )
    }

    /// What an earlier run, or a switch of accounts, left in this account's store.
    /// Blocking.
    pub fn left_behind(
        account: &str,
        client: &Arc<mail::Client>,
        store: &Arc<Store>,
    ) -> Vec<Arc<Self>> {
        let recovery = Self::recover(account, client, store);
        if recovery.incomplete {
            eprintln!("nimbra: could not check all pending messages");
        }
        recovery.jobs
    }

    /// Like `left_behind`, reporting an incomplete scan to the caller. Blocking.
    /// No message is sent or removed by the scan.
    pub fn recover(account: &str, client: &Arc<mail::Client>, store: &Arc<Store>) -> Recovery {
        let (names, mut incomplete) = store.scan_names(RECORD);
        let mut jobs = Vec::new();
        for name in names {
            let claim = match store.try_claim(&name) {
                Ok(Some(claim)) => claim,
                Ok(None) => continue, // being looked after
                Err(_) => {
                    incomplete = true;
                    continue;
                }
            };
            let Some(record) = store.load::<Record>(&name) else {
                // A sender may have finished between the listing and the claim.
                incomplete |= store.has_record(&name).unwrap_or(true);
                continue;
            };
            let mut state = State::new(record.stage, record.mail, Some(store.clone()));
            state.claim = Some(claim);
            jobs.push(Arc::new(Self {
                account: account.to_string(),
                composer: None,
                client: client.clone(),
                name,
                kept: AtomicBool::new(true),
                state: Mutex::new(state),
                changed: Condvar::new(),
                writing: Mutex::new(()),
            }));
        }
        Recovery { jobs, incomplete }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn stage(&self) -> Stage {
        self.state().stage
    }

    /// Whether it has gone, for sure: `Stage::Over` is also one taken back.
    pub fn was_sent(&self) -> bool {
        self.state().sent
    }

    pub fn subject(&self) -> String {
        self.state().outgoing.subject.clone()
    }

    /// Its draft (when saved) and the message, as it is now.
    pub fn mail(&self) -> (Option<String>, Arc<mail::Outgoing>) {
        let state = self.state();
        (state.draft_id.clone(), state.outgoing.clone())
    }

    /// Writes it down; whether that worked. Blocking.
    pub fn keep(&self) -> bool {
        self.write()
    }

    /// The same on Send, which is worth asking the keychain again for. Blocking.
    pub fn keep_asking(&self) -> bool {
        if Store::unreadable(&self.account)
            && let Ok(store) = Store::open(&self.account)
        {
            self.state().store.get_or_insert(Arc::new(store));
        }
        self.keep()
    }

    /// Whether it is on disk.
    pub fn kept(&self) -> bool {
        self.kept.load(Ordering::Relaxed)
    }

    fn write(&self) -> bool {
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let store = self.state().store.clone();
        let store = match store {
            Some(store) => store,
            None => match Store::open_quietly(&self.account) {
                Ok(store) => self.state().store.get_or_insert(Arc::new(store)).clone(),
                Err(_) => return false,
            },
        };
        let (stage, draft_id, outgoing) = {
            let mut state = self.state();
            if state.stage == Stage::Over {
                return false;
            }
            if state.claim.is_none() {
                state.claim = store.claim(&self.name);
            }
            (state.stage, state.draft_id.clone(), state.outgoing.clone())
        };
        let written = Written {
            stage,
            mail: WrittenMail {
                draft_id: &draft_id,
                outgoing: &outgoing,
            },
        };
        // Whatever it says must outlive a power cut: that it is kept, that it may have gone,
        // or that it is not to go.
        let saved = store.checkpoint(&self.name, &written).is_ok();
        // Taken back while it was written: what was just written goes too. Here or in
        // `forget`, whichever is last, as both look under the lock.
        let state = self.state();
        if state.stage == Stage::Over {
            store.remove(&self.name);
            return false;
        }
        self.kept.store(saved, Ordering::Relaxed);
        if !saved {
            eprintln!("nimbra: could not save the message being sent");
        }
        saved
    }

    /// `keep` for one called back (`call_back`). When it cannot be written (a full disk), what
    /// was there from before goes, so that the next launch never sends it: it is then in
    /// memory alone, and `kept` says so. Blocking.
    pub fn keep_called_back(&self) -> bool {
        if self.write() {
            return true;
        }
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        let mut state = self.state();
        if let Some(store) = state.store.clone() {
            store.remove(&self.name);
            if store.has_record(&self.name).unwrap_or(true) {
                eprintln!("nimbra: could not take a cancelled message off the disk");
            }
            // Its claim's file went too: the next write takes another.
            state.claim = None;
        }
        false
    }

    /// Taken back or handed on: nothing is left of it on disk. This does not wait for a
    /// write under way (that removes what it wrote itself), nor for a background thread,
    /// as quitting straight after Undo must not send it.
    pub fn forget(&self) {
        self.end(|_| true);
    }

    /// `forget`, unless it is on its way or over: whether it was taken back. One look and one
    /// change, so it is never sent and taken back both.
    pub fn take_back(&self) -> bool {
        self.end(|stage| matches!(stage, Stage::Held | Stage::Refused))
    }

    fn end(&self, may: impl Fn(Stage) -> bool) -> bool {
        let store = {
            let mut state = self.state();
            if !may(state.stage) {
                return false;
            }
            state.stage = Stage::Over;
            state.store.clone()
        };
        if let Some(store) = store {
            store.remove(&self.name);
        }
        self.changed.notify_all();
        true
    }

    /// The draft saved since Send, which sending then uses up.
    pub fn set_draft(&self, draft_id: Option<String>) {
        if draft_id.is_some() {
            self.state().draft_id = draft_id;
        }
    }

    /// Sends it, once however often it is called: `None` if it was not waiting. Blocking.
    pub fn send(&self) -> Option<anyhow::Result<()>> {
        self.send_then(|| {})
    }

    /// The same, with `delivered` called as soon as the server has taken it, which can be
    /// seconds before this returns (an IMAP account files it in Sent after). Once that is
    /// called, the result is `Ok`.
    pub fn send_then(&self, delivered: impl FnMut() + 'static) -> Option<anyhow::Result<()>> {
        self.send_with_copy(delivered)
            .map(|result| result.map(|_| ()))
    }

    /// Like send_then, retaining the filing outcome. An unconfirmed copy is still a
    /// successful submission: it must leave the retry queue. Bcc recipients S/MIME would
    /// show to the others are sent theirs first (`send_apart`): when this fails, `mail` has
    /// only the recipients still to be sent to.
    pub fn send_with_copy(
        &self,
        delivered: impl FnMut() + 'static,
    ) -> Option<anyhow::Result<mail::SentCopy>> {
        {
            let mut state = self.state();
            if state.stage != Stage::Held {
                return None;
            }
            state.stage = Stage::Out;
        }
        // On disk as possibly sent before the request leaves.
        self.write();
        let result = self.send_apart().and_then(|apart| {
            let (draft_id, outgoing) = self.mail();
            mail::when_delivered(delivered, || {
                self.client.send_with_copy(draft_id.as_deref(), &outgoing)
            })
            .map(|copy| least_filed(apart, copy))
        });
        let mut state = self.state();
        state.sent = result.is_ok();
        if state.stage == Stage::Out {
            state.stage = match &result {
                Ok(_) => Stage::Over,
                Err(error) if error.is::<mail::MayHaveArrived>() => Stage::Unsure,
                // `mail::Busy` is raised before the request leaves (a JMAP request that
                // waited too long for a slot, and the request that submits is the last one
                // made), so nothing was sent: it waits and is sent again, as offline.
                Err(error) if error.is::<mail::Offline>() || error.is::<mail::Busy>() => {
                    Stage::Held
                }
                Err(_) => Stage::Refused,
            };
            if state.stage == Stage::Over {
                if let Some(store) = &state.store {
                    store.remove(&self.name);
                }
            } else {
                drop(state);
                self.write();
                state = self.state();
            }
        }
        drop(state);
        self.changed.notify_all();
        Some(result)
    }

    /// Sends the Bcc recipients S/MIME would show theirs (`apart`), taking each off this one
    /// as it goes, on disk too, so that sending the rest again never sends them another.
    fn send_apart(&self) -> anyhow::Result<mail::SentCopy> {
        apart(&*self.client, &self.mail().1, |_, rest| {
            self.state().outgoing = Arc::new(rest.clone());
            self.write();
        })
    }

    /// Calls it back while it waits to be sent: from here on it is for Drafts (`save_draft`),
    /// as `Stage::Writing`, and is never sent. False when it does not wait: a request is
    /// out, or it is over. It does not block, so the caller writes it down after (`keep`).
    pub fn call_back(&self) -> bool {
        let mut state = self.state();
        let waits = state.stage == Stage::Held;
        if waits {
            state.stage = Stage::Writing;
        }
        waits
    }

    /// Puts it in Gmail's Drafts. Until that works it stays on disk. Blocking.
    pub fn to_drafts(&self) -> bool {
        self.saved_as_draft().is_some()
    }

    /// The same, for who needs the draft's id.
    pub fn saved_as_draft(&self) -> Option<String> {
        self.save_draft().ok()
    }

    /// The same, for who needs to know why it did not work.
    pub fn save_draft(&self) -> anyhow::Result<String> {
        let (draft_id, outgoing) = self.mail();
        let draft = self.client.keep_as_draft(draft_id.as_deref(), &outgoing)?;
        self.forget();
        Ok(draft.id)
    }

    /// Deletes what was saved of a discarded message. Until that works it stays on disk.
    /// Blocking.
    pub fn discard(&self) -> bool {
        let deleted = match self.mail().0 {
            None => true,
            Some(id) => match self.client.delete_draft(&id) {
                Ok(()) => true,
                Err(error) => mail::is_gone(&error),
            },
        };
        if deleted {
            self.forget();
        }
        deleted
    }

    fn wait(&self) {
        let state = self.state();
        drop(
            self.changed
                .wait_while(state, |state| state.stage == Stage::Out)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

/// Whether a message kept in `store` waits to go with this draft, which it uses up: its
/// send-later entry, left by a crash as it was queued, must not go too. Blocking (disk).
pub fn on_its_way(store: &Store, draft_id: &str) -> bool {
    #[derive(Deserialize)]
    struct Kept {
        stage: Stage,
        mail: Of,
    }
    #[derive(Deserialize)]
    struct Of {
        draft_id: Option<String>,
    }
    let names = store.scan_names(RECORD).0;
    names
        .iter()
        .filter_map(|name| store.load::<Kept>(name))
        .any(|kept| kept.stage == Stage::Held && kept.mail.draft_id.as_deref() == Some(draft_id))
}

/// Sends each Bcc recipient S/MIME would show to the others a message of their own
/// (`Outgoing::hidden_apart`), before `whole` itself, as its draft, which has its files, goes
/// with that. `went` is told who was just sent theirs and what is left to send. What became
/// of their copies in Sent. Blocking (network).
pub(crate) fn apart(
    client: &mail::Client,
    whole: &mail::Outgoing,
    mut went: impl FnMut(&str, &mail::Outgoing),
) -> anyhow::Result<mail::SentCopy> {
    let mut filed = mail::SentCopy::ProviderManaged;
    let mut next = whole.hidden_apart()?;
    if next.is_some() {
        // Someone without a certificate stops it before anyone is sent theirs.
        let (to, cc, bcc) = whole.recipients()?;
        let missing = crate::smime::missing_certificates(&[to, cc, bcc].concat());
        if !missing.is_empty() {
            return Err(crate::smime::MissingCertificates(missing).into());
        }
    }
    while let Some((own, rest)) = next {
        filed = least_filed(filed, client.send_with_copy(None, &own)?);
        went(&own.bcc, &rest);
        next = rest.hidden_apart()?;
    }
    Ok(filed)
}

/// Of two messages' copies in Sent, the one with more left to do.
pub(crate) fn least_filed(a: mail::SentCopy, b: mail::SentCopy) -> mail::SentCopy {
    let left = |copy| match copy {
        mail::SentCopy::ProviderManaged | mail::SentCopy::Confirmed => 0,
        mail::SentCopy::SavedLocally => 1,
        mail::SentCopy::Unconfirmed => 2,
    };
    if left(a) > left(b) { a } else { b }
}

/// Quitting: sends what is waiting and waits for what is out, until `deadline`. Whatever is
/// not through by then is on disk for the next launch.
pub fn finish(jobs: &[Arc<Job>], deadline: Instant) {
    let (done, finished) = mpsc::channel();
    for job in jobs {
        let (job, done) = (job.clone(), done.clone());
        std::thread::spawn(move || {
            // It may already be out, on another thread.
            if job.send().is_none() {
                job.wait();
            }
            done.send(()).ok();
        });
    }
    for _ in jobs {
        let left = deadline.saturating_duration_since(Instant::now());
        if finished.recv_timeout(left).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> Arc<mail::Client> {
        let server =
            |port| crate::servers::Server::new("localhost", port, crate::servers::Security::Tls);
        Arc::new(crate::imap_mail::Client::new(
            String::new(),
            String::new(),
            crate::servers::Servers {
                username: "me".into(),
                imap: server(1),
                smtp: server(1),
            },
            crate::imap_mail::Credential::Password(String::new()),
        ))
    }

    fn with_file(bytes: Vec<u8>) -> QueuedMail {
        QueuedMail {
            draft_id: None,
            outgoing: mail::Outgoing {
                subject: "Report".into(),
                files: vec![mail::OutgoingFile {
                    name: "a.bin".into(),
                    mime: "application/octet-stream".into(),
                    bytes,
                }],
                ..mail::Outgoing::default()
            },
        }
    }

    #[test]
    fn taking_back_does_not_wait_for_a_write_and_leaves_nothing_on_disk() {
        let (store, release) = Store::temp_held();
        let job = Job::new(
            String::new(),
            1,
            client(),
            Some(store.clone()),
            with_file(vec![1; 64]),
        )
        .unwrap();
        // Its record is busy on the writer, so a write of it waits.
        drop(store.read_soon::<u32>(&job.name));
        let writing = std::thread::spawn({
            let job = job.clone();
            move || job.keep()
        });
        while job.writing.try_lock().is_ok() {
            std::thread::yield_now();
        }
        job.forget();
        assert_eq!(job.stage(), Stage::Over);
        release.send(()).unwrap();
        assert!(!writing.join().unwrap());
        assert!(store.load::<serde_json::Value>(&job.name).is_none());
        assert!(job.send().is_none(), "taken back: never sent");
    }

    /// To ana and Cc ben, Bcc carl and dan, encrypted with S/MIME; `tag` makes the
    /// addresses the test's own (the certificate book is shared by the whole run).
    fn with_hidden(tag: &str) -> mail::Outgoing {
        let at = |name: &str| format!("{name}-{tag}@example.com");
        mail::Outgoing {
            to: at("ana"),
            cc: at("ben"),
            bcc: format!("Carl <{}>, {}", at("carl"), at("dan")),
            subject: "Plans".into(),
            protection: crate::protection::Protection {
                encrypt: true,
                ..Default::default()
            },
            ..mail::Outgoing::default()
        }
    }

    fn know(tag: &str, names: &[&str]) {
        for name in names {
            crate::smime::tests::correspondent(&format!("{name}-{tag}@example.com"));
        }
    }

    /// To, Cc and Bcc of each message sent, in order.
    fn recipients(server: &crate::testing::Fake) -> Vec<[String; 3]> {
        let sent = server.sent.lock().unwrap();
        sent.iter()
            .map(|m| [m.to.clone(), m.cc.clone(), m.bcc.clone()])
            .collect()
    }

    fn job(server: &Arc<crate::testing::Fake>, mail: QueuedMail) -> (Arc<Job>, Arc<Store>) {
        let store = Arc::new(Store::temp());
        let job = Job::new(String::new(), 1, server.clone(), Some(store.clone()), mail).unwrap();
        (job, store)
    }

    #[test]
    fn each_bcc_recipient_of_smime_mail_gets_a_message_of_their_own() {
        know("apart", &["ana", "ben", "carl", "dan"]);
        let server = crate::testing::Fake::new("me@example.com");
        let mail = with_hidden("apart");
        let (job, _) = job(
            &server,
            QueuedMail {
                draft_id: None,
                outgoing: mail.clone(),
            },
        );
        job.send().unwrap().unwrap();
        assert_eq!(job.stage(), Stage::Over);
        let at = |name: &str| format!("{name}-apart@example.com");
        let none = String::new;
        assert_eq!(
            recipients(&server),
            [
                [none(), none(), at("carl")],
                [none(), none(), at("dan")],
                [at("ana"), at("ben"), none()],
            ]
        );
        // Nothing changes for other mail: OpenPGP hides them itself, and what is not
        // encrypted names nobody.
        for protection in [
            crate::protection::Protection {
                scheme: crate::protection::Scheme::OpenPgp,
                ..mail.protection
            },
            crate::protection::Protection {
                sign: true,
                encrypt: false,
                ..mail.protection
            },
        ] {
            let whole = mail::Outgoing {
                protection,
                ..mail.clone()
            };
            assert!(whole.hidden_apart().unwrap().is_none());
        }
        // Nor for one Bcc recipient alone, or one everybody sees in To.
        for (to, bcc) in [("", "carl@x.test"), ("carl@x.test", "Carl@X.test")] {
            let alone = mail::Outgoing {
                to: to.into(),
                cc: none(),
                bcc: bcc.into(),
                ..mail.clone()
            };
            assert!(alone.hidden_apart().unwrap().is_none(), "{to} {bcc}");
        }
    }

    #[test]
    fn a_missing_certificate_stops_it_before_any_bcc_recipient_is_sent_theirs() {
        know("lacking", &["ana", "carl", "dan"]);
        let server = crate::testing::Fake::new("me@example.com");
        let (job, _) = job(
            &server,
            QueuedMail {
                draft_id: None,
                outgoing: with_hidden("lacking"),
            },
        );
        let error = job.send().unwrap().unwrap_err();
        assert_eq!(
            error.downcast_ref::<crate::smime::MissingCertificates>(),
            Some(&crate::smime::MissingCertificates(vec![
                "ben-lacking@example.com".into()
            ]))
        );
        assert!(recipients(&server).is_empty());
        assert_eq!(job.stage(), Stage::Refused);
    }

    #[test]
    fn what_is_left_after_a_failure_has_only_who_was_not_sent_it() {
        know("left", &["ana", "ben", "carl", "dan"]);
        let server = crate::testing::Fake::new("me@example.com");
        // Its draft is gone, so the message itself is refused, after the Bcc ones went.
        let (job, store) = job(
            &server,
            QueuedMail {
                draft_id: Some("gone".into()),
                outgoing: with_hidden("left"),
            },
        );
        assert!(job.send().unwrap().is_err());
        assert_eq!(recipients(&server).len(), 2);
        let (_, left) = job.mail();
        assert_eq!(left.to, "ana-left@example.com");
        assert_eq!(left.bcc, "");
        // On disk too, for the next launch.
        let record: serde_json::Value = store.load(&job.name).unwrap();
        assert_eq!(record["mail"]["outgoing"]["bcc"], "");
        // Sent again, it goes to the others alone.
        let (again, _) = self::job(
            &server,
            QueuedMail {
                draft_id: None,
                outgoing: (*left).clone(),
            },
        );
        again.send().unwrap().unwrap();
        let sent = recipients(&server);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[2][0], "ana-left@example.com");
        assert_eq!(sent[2][2], "");
    }

    #[test]
    fn a_message_called_back_goes_to_drafts_with_its_files_and_is_never_sent() {
        use crate::testing::Fake;
        let store = Arc::new(Store::temp());
        let fake = Fake::new("me@example.com");
        let client: Arc<mail::Client> = fake.clone();
        let mail = with_file(vec![7; 9]);
        let job = Job::new(String::new(), 1, client.clone(), Some(store.clone()), mail).unwrap();
        fake.offline.store(true, Ordering::SeqCst);
        assert!(job.send().unwrap().unwrap_err().is::<mail::Offline>());
        assert!(job.call_back() && job.keep());
        assert!(!job.call_back(), "once");
        assert!(job.save_draft().unwrap_err().is::<mail::Offline>());
        // The app ended there: the next run finds it for Drafts.
        drop(job);
        let found = Job::left_behind("", &client, &store);
        assert_eq!(found[0].stage(), Stage::Writing);
        fake.offline.store(false, Ordering::SeqCst);
        assert!(found[0].send().is_none());
        let id = found[0].save_draft().unwrap();
        assert_eq!(fake.drafts.lock().unwrap()[&id].files[0].bytes, [7; 9]);
        assert!(fake.sent.lock().unwrap().is_empty());
        assert!(Job::left_behind("", &client, &store).is_empty());
    }

    #[test]
    fn a_message_taken_back_as_it_goes_is_sent_or_taken_back_never_both() {
        use crate::testing::Fake;
        for _ in 0..200 {
            let fake = Fake::new("me@example.com");
            let store = Some(Arc::new(Store::temp()));
            let job = Job::new(String::new(), 1, fake.clone(), store, with_file(vec![1])).unwrap();
            let start = Arc::new(std::sync::Barrier::new(2));
            let sending = std::thread::spawn({
                let (job, start) = (job.clone(), start.clone());
                move || {
                    start.wait();
                    job.send().is_some()
                }
            });
            start.wait();
            let taken_back = job.take_back();
            assert_ne!(sending.join().unwrap(), taken_back);
            assert_eq!(fake.sent.lock().unwrap().is_empty(), taken_back);
        }
    }

    #[test]
    fn only_a_message_that_waits_to_go_uses_up_its_draft() {
        let fake = crate::testing::Fake::new("me@example.com");
        let store = Arc::new(Store::temp());
        let mail = QueuedMail {
            draft_id: Some("draft".into()),
            ..with_file(vec![1])
        };
        let job = Job::new(String::new(), 1, fake, Some(store.clone()), mail).unwrap();
        assert!(!on_its_way(&store, "draft"));
        assert!(job.keep());
        assert!(on_its_way(&store, "draft") && !on_its_way(&store, "other"));
        // Cancelled, or perhaps sent: its draft can be scheduled anew.
        assert!(job.call_back() && job.keep_called_back());
        assert!(!on_its_way(&store, "draft"));
    }

    #[test]
    fn a_message_called_back_on_a_full_disk_is_not_sent_by_the_next_run() {
        let fake = crate::testing::Fake::new("me@example.com");
        let client: Arc<mail::Client> = fake.clone();
        let (job, store) = job(&fake, with_file(vec![1]));
        assert!(job.keep() && job.call_back());
        store.full.store(true, Ordering::SeqCst);
        assert!(!job.keep_called_back() && !job.kept());
        assert!(Job::left_behind("", &client, &store).is_empty());
        // Room again: kept for Drafts, and still this one's.
        store.full.store(false, Ordering::SeqCst);
        assert!(job.keep_called_back() && job.kept());
        assert!(Job::left_behind("", &client, &store).is_empty());
        drop(job);
        let found = Job::left_behind("", &client, &store);
        assert_eq!(found[0].stage(), Stage::Writing);
    }

    #[test]
    fn a_message_called_back_as_it_goes_is_sent_or_called_back_never_both() {
        use crate::testing::Fake;
        for _ in 0..200 {
            let fake = Fake::new("me@example.com");
            let store = Some(Arc::new(Store::temp()));
            let mail = with_file(vec![1]);
            let job = Job::new(String::new(), 1, fake.clone(), store, mail).unwrap();
            let start = Arc::new(std::sync::Barrier::new(2));
            let sending = std::thread::spawn({
                let (job, start) = (job.clone(), start.clone());
                move || {
                    start.wait();
                    job.send().is_some()
                }
            });
            start.wait();
            let called_back = job.call_back();
            let sent = sending.join().unwrap();
            assert_ne!(sent, called_back);
            assert_eq!(fake.sent.lock().unwrap().len(), usize::from(sent));
        }
    }

    #[test]
    fn recovery_distinguishes_a_busy_claim_from_a_failed_claim() {
        let store = Arc::new(Store::temp());
        let client = client();
        store.save("sending-test", &42_u32).unwrap();
        let claim = store.claim("sending-test").unwrap();
        assert!(!Job::recover("", &client, &store).incomplete);
        drop(claim);
        let lock = store.dir().join("sending-test.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        assert!(Job::recover("", &client, &store).incomplete);
        std::fs::remove_dir_all(store.dir()).unwrap();
        assert!(Job::recover("", &client, &store).incomplete);
    }

    #[test]
    fn recovery_reports_unreadable_mail_and_keeps_good_jobs() {
        let store = Arc::new(Store::temp());
        let client = client();
        let job = Job::new(
            String::new(),
            1,
            client.clone(),
            Some(store.clone()),
            with_file(vec![1]),
        )
        .unwrap();
        assert!(job.keep());
        // A live job belongs to its sender and is not a recovery failure.
        assert!(!Job::recover("", &client, &store).incomplete);
        drop(job);
        store.save("sending-bad", &42_u32).unwrap();
        let recovered = Job::recover("", &client, &store);
        assert!(recovered.incomplete);
        assert_eq!(recovered.jobs.len(), 1);
        assert_eq!(recovered.jobs[0].stage(), Stage::Held);
        assert_eq!(store.load::<u32>("sending-bad"), Some(42));
    }

    #[test]
    fn a_kept_message_is_written_compactly_and_reads_back() {
        let store = Arc::new(Store::temp());
        let bytes: Vec<u8> = (0..=255).cycle().take(30_000).collect();
        let job = Job::new(
            String::new(),
            1,
            client(),
            Some(store.clone()),
            with_file(bytes.clone()),
        )
        .unwrap();
        assert!(job.keep() && job.kept());
        let raw: serde_json::Value = store.load(&job.name).unwrap();
        let written = raw["mail"]["outgoing"]["files"][0]["bytes"]
            .as_str()
            .unwrap();
        assert!(
            written.len() < bytes.len() * 3 / 2,
            "base64, not a list of numbers"
        );
        drop(job.state().claim.take());
        let found = Job::left_behind("", &client(), &store);
        assert_eq!(found[0].mail().1.files[0].bytes, bytes);
        assert_eq!(found[0].stage(), Stage::Held);
    }

    #[test]
    fn a_message_kept_by_an_earlier_version_still_reads_back() {
        let store = Arc::new(Store::temp());
        // As written before files were base64: each byte a number.
        let old = serde_json::json!({
            "stage": "Held",
            "mail": {
                "draft_id": "r123",
                "outgoing": {
                    "to": "ana@example.com", "cc": "", "bcc": "", "subject": "Old",
                    "body": "Hi", "html": null, "kept": [], "reply": null,
                    "files": [{"name": "a.txt", "mime": "text/plain", "bytes": [104, 105, 0, 255]}]
                }
            }
        });
        store.save("sending-0123456789abcdef", &old).unwrap();
        let found = Job::left_behind("", &client(), &store);
        let (draft, outgoing) = found[0].mail();
        assert_eq!(draft.as_deref(), Some("r123"));
        assert_eq!(outgoing.files[0].bytes, [104, 105, 0, 255]);
        assert_eq!(found[0].subject(), "Old");
    }

    #[test]
    fn a_message_taken_back_is_over_and_was_not_sent() {
        let store = || Some(Arc::new(Store::temp()));
        let job = |client| Job::new(String::new(), 1, client, store(), with_file(vec![1]));
        let (gone, kept) = (
            job(crate::testing::Fake::new("me@example.com")).unwrap(),
            job(client()).unwrap(),
        );
        assert!(!gone.was_sent());
        gone.send().unwrap().unwrap();
        kept.forget();
        assert_eq!((gone.stage(), kept.stage()), (Stage::Over, Stage::Over));
        assert!(gone.was_sent() && !kept.was_sent());
    }
}
