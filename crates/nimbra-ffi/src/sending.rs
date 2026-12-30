//! `Engine`: sending, as the macOS app sends (`nimbra_core::sending`, `outbox`,
//! `scheduled`): a message is kept on the device from Send until the server has it, can be
//! taken back during its undo time, waits for the connection when offline, and is never
//! sent twice by itself. The app owns the timers: `pending_work` says when to look again.

use std::sync::Arc;

use nimbra_core::outbox::{self, Failed, NotReady, PickUp};
use nimbra_core::scheduled::{Audience, Hold, Released, SendReport};
use nimbra_core::sending::{self, Job, Stage};
use nimbra_core::store::Store;
use nimbra_core::{mail, scheduled, snooze};

use crate::engine::{Engine, Open, locked, now_ms};
use crate::error::{NimbraError, Result};
use crate::types::*;

/// What became of a message cancelled while it waited (`Engine::cancel_send`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum CancelOutcome {
    /// It is in Drafts.
    InDrafts { draft_id: String },
    /// It will not be sent, and goes to Drafts once the server can be reached.
    Waiting,
    /// It was not waiting: it is on its way, or sent.
    NotWaiting,
}

/// A message on its way: kept on the device from `queue_send` until the server has it.
#[derive(uniffi::Object)]
pub struct OutgoingSend {
    pub(crate) job: Arc<Job>,
    /// When its undo time is over (ms since 1970): hand it over then (`deliver`).
    deliver_at_ms: i64,
    /// What became of its copy in Sent, once `deliver` sent it.
    sent_copy: std::sync::Mutex<Option<SentCopy>>,
    /// What `undo` puts back.
    taken: std::sync::Mutex<Option<Taken>>,
}

/// What `queue_send` took with a message's draft, for `OutgoingSend::undo`.
struct Taken {
    /// Its send-later entry, when it had one.
    entry: Option<Released>,
    client: Arc<mail::Client>,
    store: Arc<Store>,
    draft_id: Option<String>,
    /// Whom the message goes to, those left out for having theirs already (`served`) too.
    goes: Option<Audience>,
    bcc: Vec<String>,
    served: Vec<String>,
}

impl Taken {
    /// `left`: the message as it was taken back, without the Bcc recipients sent theirs.
    fn put_back(self, left: &mail::Outgoing) -> anyhow::Result<()> {
        let left = mail::addresses(&left.bcc).unwrap_or_default();
        let has = |list: &[String], one: &str| list.iter().any(|a| a.eq_ignore_ascii_case(one));
        let mut served = self.served;
        for address in self.bcc {
            if !has(&left, &address) && !has(&served, &address) {
                served.push(address);
            }
        }
        // Not one that is due by now: it would go while it is being written. Nor one that
        // would go to someone since removed: its draft is as it was.
        if let Some(entry) = self.entry
            && entry.item().at_ms > now_ms()
            && goes_alike(
                entry.audience(),
                self.goes,
                &*self.client,
                &entry.item().draft_id,
            )
        {
            return entry.put_back(&served);
        }
        match self.draft_id {
            Some(draft_id) => scheduled::keep_served(&self.store, &draft_id, &served),
            None => Ok(()),
        }
    }
}

impl OutgoingSend {
    fn new(job: Arc<Job>, deliver_at_ms: i64) -> Arc<Self> {
        Arc::new(OutgoingSend {
            job,
            deliver_at_ms,
            sent_copy: std::sync::Mutex::new(None),
            taken: std::sync::Mutex::new(None),
        })
    }
}

#[uniffi::export]
impl OutgoingSend {
    /// The account it is sent from. Memory only.
    pub fn account_id(&self) -> String {
        self.job.account.clone()
    }

    /// Its subject, for a notice. Memory only.
    pub fn subject(&self) -> String {
        self.job.subject()
    }

    /// Where it is on its way. Memory only.
    pub fn stage(&self) -> SendStage {
        self.job.stage().into()
    }

    /// When the undo time is over and it is to be handed over (`deliver`). Memory only.
    pub fn deliver_at_ms(&self) -> i64 {
        self.deliver_at_ms
    }

    /// The message as it is now, to show again after Undo. Memory only.
    pub fn message(&self) -> OutgoingMessage {
        let (_, outgoing) = self.job.mail();
        OutgoingMessage::from(outgoing.as_ref())
    }

    /// Whether it is kept on the device (so quitting cannot lose it). Memory only.
    pub fn is_kept(&self) -> bool {
        self.job.kept()
    }

    /// Hands it to the server, once however often this is called, and says what became of
    /// it, as the Mac decides: sent; waiting for the connection (it is sent by `catch_up`);
    /// it may have gone (saved to Drafts, never sent again by itself); or refused (show the
    /// message again, or `save_to_drafts`). Network.
    pub fn deliver(&self) -> SendOutcome {
        let Some(result) = self.job.send_with_copy(|| {}) else {
            return SendOutcome::NotWaiting;
        };
        let error = match result {
            Ok(copy) => {
                *locked(&self.sent_copy) = Some(copy.into());
                return SendOutcome::Sent;
            }
            Err(error) => error,
        };
        if error.is::<mail::SignedOut>() {
            return SendOutcome::SignedOut;
        }
        match outbox::failed(&error) {
            Failed::Offline => SendOutcome::WaitingForConnection,
            Failed::Unsure => SendOutcome::MaybeSent {
                in_drafts: self.job.to_drafts(),
            },
            Failed::Refused => SendOutcome::Refused {
                message: format!("{error:#}"),
            },
        }
    }

    /// Once `deliver` said `Sent`: what became of its copy in Sent (`SavedLocally`: file it
    /// later with `Engine::file_sent_copies`). `None` before then, and for a message
    /// `catch_up` sent (its `CatchUpResult::sent_copy` says). Memory only.
    pub fn sent_copy(&self) -> Option<SentCopy> {
        *locked(&self.sent_copy)
    }

    /// Undo send, or taking a refused message back to edit: nothing is left of it on the
    /// device. Whether it was taken back (not once it has left). One that was to be sent
    /// later (`queue_send` took it off that list) is on the list again for its time, unless
    /// that has passed, or this message went to others or was protected in another way than
    /// the draft scheduled: `scheduled_sends` says. Bcc recipients who were sent a message of their
    /// own already (S/MIME, when sending the rest failed) are not in `message` any more, and
    /// are not sent another if its draft goes after all. Disk; network only for one scheduled by an
    /// earlier version.
    pub fn undo(&self) -> bool {
        if !self.job.take_back() {
            return false;
        }
        let taken = locked(&self.taken).take();
        if let Some(taken) = taken
            && taken.put_back(&self.job.mail().1).is_err()
        {
            eprintln!("nimbra: could not save the send-later list");
        }
        true
    }

    /// Puts it in Drafts instead. Its draft id, or `None` while that has not worked yet (it
    /// stays kept). Network.
    pub fn save_to_drafts(&self) -> Option<String> {
        self.job.saved_as_draft()
    }

    /// Deletes it and whatever draft was saved of it. Whether that worked. Network.
    pub fn discard(&self) -> bool {
        self.job.discard()
    }
}

impl Engine {
    /// The send-later entry of a draft of the account's, held so that nothing sends it
    /// meanwhile, in its own list or in another account's that keeps it
    /// (`Scheduled::account`). `None` when it has none. Disk.
    pub(crate) fn hold_draft(
        &self,
        account_id: &str,
        open: &Open,
        draft_id: Option<&str>,
    ) -> Result<Option<Hold>> {
        let Some(draft_id) = draft_id else {
            return Ok(None);
        };
        let own = |whose: Option<&str>| whose.is_none_or(|whose| whose == account_id);
        if let Some(held) = scheduled::hold(&open.store, draft_id, own)? {
            return Ok(Some(held));
        }
        let others: Vec<String> = locked(&self.settings)
            .accounts
            .iter()
            .map(|account| account.id.clone())
            .filter(|id| id != account_id)
            .collect();
        for id in others {
            // One that cannot be opened sends nothing either.
            let Ok(theirs) = self.connect_even_off(&id) else {
                continue;
            };
            let kept = |whose: Option<&str>| whose == Some(account_id);
            if let Some(held) = scheduled::hold(&theirs.store, draft_id, kept)? {
                return Ok(Some(held));
            }
        }
        Ok(None)
    }

    /// Whether a message is refused as it is by what `schedule_send` checks first
    /// (`can_go`). Not when that could not be told (the Keychain did not answer). Disk and
    /// Keychain.
    pub(crate) fn cannot_go(&self, account_id: &str, outgoing: &mail::Outgoing) -> bool {
        matches!(
            self.can_go(account_id, outgoing),
            Err(NimbraError::Invalid { .. } | NimbraError::Protection { .. })
        )
    }

    /// Whether a message can be sent as it is, or why not: its recipients, its size and its
    /// protection. Disk and Keychain.
    fn can_go(&self, account_id: &str, outgoing: &mail::Outgoing) -> Result<()> {
        outbox::ready(outgoing).map_err(not_ready)?;
        self.check_protection(account_id, outgoing)
    }

    /// The same for an entry as `scheduled_sends` lists it with the account, whichever
    /// account its draft is in. Disk.
    fn hold_listed(&self, account_id: &str, open: &Open, draft_id: &str) -> Result<Option<Hold>> {
        match scheduled::hold(&open.store, draft_id, |_| true)? {
            Some(held) => Ok(Some(held)),
            None => self.hold_draft(account_id, open, Some(draft_id)),
        }
    }

    /// Keeps cancelled messages for `catch_up` to put in Drafts.
    fn keep_called_back(&self, account_id: &str, jobs: Vec<Arc<Job>>) {
        if jobs.is_empty() {
            return;
        }
        // One removed meanwhile: whoever signs in next must not get its mail.
        if !matches!(self.account(account_id), Ok(Some(_))) {
            return jobs.iter().for_each(|job| job.forget());
        }
        locked(&self.called_back)
            .entry(account_id.to_string())
            .or_default()
            .extend(jobs);
    }

    /// Puts the account's cancelled messages in Drafts: how many went, and whether some
    /// still wait. Each is taken out first, so no two calls save one twice. Network.
    fn save_called_back(&self, account_id: &str) -> (u32, bool) {
        let jobs = locked(&self.called_back)
            .remove(account_id)
            .unwrap_or_default();
        let asked = jobs.len();
        let left: Vec<Arc<Job>> = jobs.into_iter().filter(|job| !job.to_drafts()).collect();
        // One there was no room for on the disk, tried again.
        for job in left.iter().filter(|job| !job.kept()) {
            job.keep_called_back();
        }
        let saved = asked - left.len();
        let waits = !left.is_empty();
        self.keep_called_back(account_id, left);
        (saved as u32, waits)
    }
}

/// Sends a send-later message, unless one that an earlier run left on its way has its draft
/// (it crashed in `queue_send`, before the entry went): that one goes, once, so this entry
/// leaves the list as `Gone`. Network.
fn send_held(held: Hold, theirs: &Open) -> Result<ScheduledOutcome> {
    if sending::on_its_way(&theirs.store, &held.item().draft_id) {
        held.release()?;
        return Ok(ScheduledOutcome::Gone);
    }
    left(held.send(&*theirs.client)?)
}

fn not_ready(why: NotReady) -> NimbraError {
    NimbraError::invalid(match why {
        NotReady::Recipients(error) => error,
        NotReady::Empty => "Write a subject or a message first.".into(),
        NotReady::TooLarge => "Attachments can be 25 MB in total.".into(),
    })
}

/// What became of a scheduled message that left the list; the error of one that did not.
fn left(report: SendReport) -> Result<ScheduledOutcome> {
    match report {
        SendReport::Sent(copy) => Ok(ScheduledOutcome::Sent {
            sent_copy: copy.into(),
        }),
        SendReport::Unknown => Ok(ScheduledOutcome::Unknown),
        SendReport::Gone => Ok(ScheduledOutcome::Gone),
        SendReport::NotSaved => Err(NimbraError::Failed {
            message: "It was not sent.".into(),
        }),
        SendReport::Refused(message) => Err(NimbraError::Failed { message }),
    }
}

/// Saves a draft, giving back the hold of its send-later entry (`held`) for `Hold::replace`.
/// An entry whose version on the server goes to someone `outgoing` does not, or in another
/// field, or is protected otherwise is taken off the list before the save
/// (`Hold::set_aside`): a crash in between leaves it unscheduled, in Drafts, and never sends
/// that version. Any other stays on the list meanwhile, so a crash never loses it. What it
/// goes to is what is kept of it, or with nothing kept what the server's draft says; when
/// that cannot be told it is taken off too. When the save fails, the entry stays only if it
/// goes to the same people, each in the same field, and is protected the same. Network.
pub(crate) fn save_held(
    client: &mail::Client,
    store: &Store,
    draft_id: Option<&str>,
    outgoing: &mail::Outgoing,
    mut held: Option<Hold>,
) -> Result<(mail::SavedDraft, Option<Hold>)> {
    let goes = Audience::of(outgoing);
    let mut alike = false;
    if let Some(held) = &mut held {
        let before = held
            .audience()
            .or_else(|| Audience::of_saved(client, &held.item().draft_id));
        alike = goes.is_some() && before == goes;
        let keeps =
            matches!((&before, &goes), (Some(before), Some(goes)) if before.is_kept_by(goes));
        if !keeps {
            held.set_aside()?;
        } else if !alike {
            held.forget_audience();
        }
    }
    match client.save_draft(draft_id, outgoing) {
        Ok(saved) => {
            // With an entry, it takes that along (`Hold::replace`).
            if let (None, Some(before)) = (&held, draft_id) {
                scheduled::follow_served(store, before, &saved.id);
            }
            Ok((saved, held))
        }
        Err(error) => {
            if let Some(held) = held.filter(|_| !alike) {
                let is_off = held.is_aside();
                let released = held.release();
                if !is_off {
                    released?;
                }
            }
            Err(error.into())
        }
    }
}

/// Whether a scheduled draft goes to `goes`: `kept` says, else the server's draft. False when
/// it cannot be told. Network, only with nothing kept.
fn goes_alike(
    kept: Option<&Audience>,
    goes: Option<Audience>,
    client: &mail::Client,
    draft_id: &str,
) -> bool {
    goes.is_some_and(|goes| match kept {
        Some(kept) => *kept == goes,
        None => Audience::of_saved(client, draft_id) == Some(goes),
    })
}

fn moved(job: &Job, why: LeftBehind) -> MovedToDrafts {
    MovedToDrafts {
        subject: job.subject(),
        why,
        in_drafts: job.to_drafts(),
    }
}

#[uniffi::export]
impl Engine {
    /// Send: checks the message as the Mac does (its signing and encryption too:
    /// `NimbraError::Protection`), keeps it on the device and hands it back, held.
    /// `deliver` it at `deliver_at_ms` (now plus the undo time in Preferences), or `undo`
    /// it before. `draft_id` is its saved draft, which sending uses up: one to be sent later
    /// leaves that list here, so it goes once (`undo` puts it back), and while it is being
    /// sent at its time this is `Invalid`. Bcc recipients who were sent a message of their own
    /// already, when it was sent at its time and the rest failed (S/MIME), are left out. An
    /// error means it is not on its way, and an entry it had is as it was. Disk and Keychain.
    pub fn queue_send(
        &self,
        account_id: String,
        message: OutgoingMessage,
        draft_id: Option<String>,
    ) -> Result<Arc<OutgoingSend>> {
        let outgoing = self.outgoing(&account_id, &message);
        outbox::ready(&outgoing).map_err(not_ready)?;
        self.check_protection(&account_id, &outgoing)?;
        let open = self.connect(&account_id)?;
        let serial = {
            let mut sends = locked(&self.sends);
            *sends += 1;
            *sends
        };
        let held = self.hold_draft(&account_id, &open, draft_id.as_deref())?;
        let served = match (&held, &draft_id) {
            (Some(held), _) => held.served(),
            (None, Some(draft_id)) => scheduled::served(&open.store, draft_id),
            (None, None) => Vec::new(),
        };
        let mut taken = Taken {
            entry: None,
            client: open.client.clone(),
            store: open.store.clone(),
            draft_id: draft_id.clone(),
            goes: Audience::of(&outgoing),
            bcc: mail::addresses(&outgoing.bcc).unwrap_or_default(),
            served,
        };
        let outgoing = scheduled::without_served(outgoing, &taken.served);
        let job = Job::new(
            account_id,
            serial,
            open.client.clone(),
            Some(open.store.clone()),
            sending::QueuedMail { draft_id, outgoing },
        )?;
        // Not kept: it can still be sent, but quitting before then loses it (`is_kept`).
        let kept = job.keep_asking();
        // Only now: a crash before leaves both, and then the kept message goes and the entry
        // does not (`send_held`, `unsent`).
        if let Some(held) = held {
            match held.release() {
                Ok(entry) => taken.entry = Some(entry),
                Err(error) => {
                    job.forget();
                    return Err(error.into());
                }
            }
        }
        // It says itself who is left.
        if kept && let Some(draft_id) = &taken.draft_id {
            scheduled::keep_served(&open.store, draft_id, &[])?;
        }
        self.track_send(&job);
        let undo = outbox::undo_delay(self.preferences().undo_send_seconds);
        let send = OutgoingSend::new(job, now_ms() + i64::try_from(undo.as_millis()).unwrap_or(0));
        *locked(&send.taken) = Some(taken);
        Ok(send)
    }

    /// What an earlier run left unsent for this account, as the Mac picks it up: what never
    /// left comes back to be sent (`deliver`); what may have gone, was refused, was still
    /// being written or was not scheduled goes to Drafts (listed, to say so); what was
    /// discarded is deleted. `incomplete` when some could not be looked at: ask again later.
    /// Network.
    pub fn unsent(&self, account_id: String) -> Result<UnsentReport> {
        let open = self.connect(&account_id)?;
        let recovery = Job::recover(&account_id, &open.client, &open.store);
        let mut report = UnsentReport {
            to_send: Vec::new(),
            moved_to_drafts: Vec::new(),
            incomplete: recovery.incomplete,
        };
        for job in recovery.jobs {
            // Left before its draft's send-later entry went: this one goes, not both.
            if job.stage() == Stage::Held {
                let draft_id = job.mail().0;
                let held = self.hold_draft(&account_id, &open, draft_id.as_deref());
                let off = held.and_then(|held| Ok(held.map(Hold::release).transpose()?));
                if off.is_err() {
                    report.incomplete = true;
                    continue;
                }
            }
            match outbox::pick_up(job.stage()) {
                PickUp::Send => {
                    self.track_send(&job);
                    report.to_send.push(OutgoingSend::new(job, now_ms()));
                }
                PickUp::MaybeSent => report
                    .moved_to_drafts
                    .push(moved(&job, LeftBehind::MaybeSent)),
                PickUp::Refused => report
                    .moved_to_drafts
                    .push(moved(&job, LeftBehind::Refused)),
                PickUp::Writing => report
                    .moved_to_drafts
                    .push(moved(&job, LeftBehind::Writing)),
                PickUp::Unscheduled => report
                    .moved_to_drafts
                    .push(moved(&job, LeftBehind::Unscheduled)),
                PickUp::Discard => {
                    job.discard();
                }
                PickUp::Forget => job.forget(),
            }
        }
        Ok(report)
    }

    /// A message `deliver` left waiting for the connection: `catch_up` sends it.
    /// Memory only.
    pub fn wait_for_connection(&self, send: Arc<OutgoingSend>) {
        let mut waiting = locked(&self.waiting);
        let queue = waiting.entry(send.job.account.clone()).or_default();
        if !queue.iter().any(|job| Arc::ptr_eq(job, &send.job)) {
            queue.push(send.job.clone());
        }
    }

    /// Cancels a message that waits to be sent (its undo time runs, or it waits for the
    /// connection), so it goes to Drafts instead, as the Mac's Cancel in Actions does. From
    /// here on it is never sent: it is written down as one for Drafts before anything else.
    /// `Waiting` when the server could not save the draft now (offline): it stays kept on
    /// the device, `catch_up` puts it in Drafts, and after a restart `unsent` does. Should the
    /// device have no room to write that down, `OutgoingSend::is_kept` is then false: it is
    /// still never sent, but quitting before it is in Drafts loses it, so say so.
    /// `NotWaiting` when it is too late (it is out, or sent): nothing changes. For Undo
    /// while the app still shows the message, `OutgoingSend::undo` gives it back instead.
    /// Network, after disk.
    pub fn cancel_send(&self, send: Arc<OutgoingSend>) -> CancelOutcome {
        let job = &send.job;
        if !job.call_back() {
            return CancelOutcome::NotWaiting;
        }
        // Before anything that can take long: quitting now must not send it at next launch.
        job.keep_called_back();
        if let Some(queue) = locked(&self.waiting).get_mut(&job.account) {
            queue.retain(|waiting| !Arc::ptr_eq(waiting, job));
        }
        match job.saved_as_draft() {
            Some(draft_id) => CancelOutcome::InDrafts { draft_id },
            None => {
                self.keep_called_back(&job.account, vec![job.clone()]);
                CancelOutcome::Waiting
            }
        }
    }

    /// Back online (or `pending_work` said so): makes the changes that waited, in order,
    /// then sends the messages that waited. Fails as offline while the server cannot be
    /// reached. One the server answers but never takes is set aside after a few tries
    /// (`outbox::TRIES`): a change is counted as made, a message goes to Drafts. Messages
    /// cancelled meanwhile (`cancel_send`) go to Drafts too. Network.
    pub fn catch_up(&self, account_id: String) -> Result<CatchUpResult> {
        let open = self.connect(&account_id)?;
        let changes = outbox::load(&open.store).changes;
        let queue: Vec<Arc<Job>> = locked(&self.waiting)
            .get(&account_id)
            .cloned()
            .unwrap_or_default();
        let mut stuck = locked(&self.stuck)
            .get(&account_id)
            .cloned()
            .unwrap_or_default();
        let done = outbox::catch_up_with_report(&*open.client, &changes, &queue, &mut stuck);
        locked(&self.stuck).insert(account_id.clone(), stuck);
        let (done, sent_copy) = done?;
        let left = outbox::drop_caught_up(&open.store, done.changes)?;
        if done.changes > 0 {
            self.recount_inbox(&account_id, &open);
        }
        let (called_back, left_back) = self.save_called_back(&account_id);
        let mut waiting = locked(&self.waiting);
        if let Some(queue) = waiting.get_mut(&account_id) {
            queue.retain(|job| matches!(job.stage(), Stage::Held | Stage::Out));
        }
        let still_waiting = waiting
            .get(&account_id)
            .is_some_and(|queue| !queue.is_empty());
        Ok(CatchUpResult {
            changes: done.changes as u32,
            sent: done.sent as u32,
            moved_to_drafts: done
                .kept
                .into_iter()
                .map(|(subject, unsure, in_drafts)| MovedToDrafts {
                    subject,
                    why: if unsure {
                        LeftBehind::MaybeSent
                    } else {
                        LeftBehind::Refused
                    },
                    in_drafts,
                })
                .collect(),
            done: !left && !still_waiting && !left_back,
            sent_copy: sent_copy.map(SentCopy::from),
            called_back,
        })
    }

    /// What waits for this account, and when to look again: the soonest snooze or send
    /// later, or the next retry while something waits for the connection. Schedule a timer
    /// or a background task for `next_deadline_ms`, then call `wake_due`, `send_due` and
    /// `catch_up`. Disk.
    pub fn pending_work(&self, account_id: String) -> Result<PendingWork> {
        let open = self.connect(&account_id)?;
        let queued_changes = outbox::load(&open.store).changes.len() as u32;
        let waiting_messages = locked(&self.waiting)
            .get(&account_id)
            .map_or(0, |queue| queue.len())
            + locked(&self.called_back)
                .get(&account_id)
                .map_or(0, |cancelled| cancelled.len());
        let waiting_messages = waiting_messages as u32;
        let retry = (queued_changes > 0 || waiting_messages > 0)
            .then(|| now_ms() + i64::try_from(outbox::RETRY_EVERY.as_millis()).unwrap_or(15_000));
        let next = [
            snooze::next_due(&snooze::list(&open.store)),
            scheduled::next_due(&open.store),
            retry,
        ]
        .into_iter()
        .flatten()
        .min();
        Ok(PendingWork {
            queued_changes,
            waiting_messages,
            next_deadline_ms: next,
        })
    }

    /// Send later: saves the draft and keeps it on the list for `at_ms`. The app sends what
    /// is due with `send_due`. One already on the list takes the new time in the same write,
    /// also when the save gives it another draft id, so it is there once. To change the time
    /// alone: `reschedule`. One whose edit takes someone out, moves them to another field or
    /// changes the protection leaves the list before the save and is put back after it: should
    /// the app end in between, it is in Drafts, not scheduled.
    ///
    /// On an error it is not scheduled for `at_ms`, and an entry it already had, which is of
    /// the message before this edit, is left as follows; `scheduled_sends` says how it ended.
    /// - `Protection`, and `Invalid` for the message itself (no recipient, nothing written,
    ///   too large): taken off the list, nothing saved.
    /// - The save failed (`Offline`, `Busy`, the server's refusal): kept, for its old time,
    ///   only if its recipients and protection are still those of the version last saved, by
    ///   what the device keeps of it (for one scheduled by an earlier version, by the draft on
    ///   the server). Taken off the list otherwise, and when that cannot be told.
    /// - `Invalid` as it is being sent: left alone, nothing saved.
    /// - The list itself could not be written: still there if the draft was not saved, or the
    ///   edit only changed the text or added people; else taken off it.
    ///
    /// Network.
    pub fn schedule_send(
        &self,
        account_id: String,
        message: OutgoingMessage,
        draft_id: Option<String>,
        at_ms: i64,
    ) -> Result<ScheduledSend> {
        let outgoing = self.outgoing(&account_id, &message);
        let ready = self.can_go(&account_id, &outgoing);
        let open = self.connect(&account_id)?;
        let held = self.hold_draft(&account_id, &open, draft_id.as_deref())?;
        if let Err(refused) = ready {
            held.map(|held| held.release()).transpose()?;
            return Err(refused);
        }
        let (saved, held) = save_held(
            &*open.client,
            &open.store,
            draft_id.as_deref(),
            &outgoing,
            held,
        )?;
        let draft_id = saved.id;
        let goes = Audience::of(&outgoing);
        let item = scheduled::Scheduled {
            draft_id,
            at_ms,
            subject: outgoing.subject.clone(),
            account: held.as_ref().and_then(|held| held.item().account.clone()),
        };
        match held {
            Some(held) => {
                held.replace(item.clone(), true, goes.as_ref())?;
            }
            None => scheduled::add_for(&open.store, item.clone(), goes.as_ref())?,
        }
        Ok((&item).into())
    }

    /// Change time: a message on the send-later list goes at `at_ms` instead. Its draft is not
    /// saved again and keeps its id. `Invalid` for a time that has passed and while it is
    /// being sent; `NotFound` when it is no longer on the list (sent, or taken off). On any
    /// error it keeps the time it had. Disk.
    pub fn reschedule(
        &self,
        account_id: String,
        draft_id: String,
        at_ms: i64,
    ) -> Result<ScheduledSend> {
        if at_ms <= now_ms() {
            return Err(NimbraError::invalid("That time has passed."));
        }
        let open = self.connect(&account_id)?;
        let held = self
            .hold_listed(&account_id, &open, &draft_id)?
            .ok_or(NimbraError::NotFound)?;
        let now = scheduled::Scheduled {
            at_ms,
            ..held.item().clone()
        };
        let item = held
            .replace(now, false, None)?
            .ok_or(NimbraError::NotFound)?;
        Ok((&item).into())
    }

    /// Send now: sends one message on the send-later list, whatever its time, and nothing
    /// else, as `send_due_with_report` would: once at most, signed and encrypted as its draft
    /// says. What became of it once it left the list, or `None` when it was not on it any
    /// more (sent or taken off meanwhile). An error means it was not sent and stays on the
    /// list for the time it had: `Offline`, `Protection`, `Failed` with the server's refusal,
    /// or `Invalid` while it is being sent already. Network.
    pub fn send_scheduled_now(
        &self,
        account_id: String,
        draft_id: String,
    ) -> Result<Option<ScheduledReport>> {
        let open = self.connect(&account_id)?;
        let Some(held) = self.hold_listed(&account_id, &open, &draft_id)? else {
            return Ok(None);
        };
        let owner = held.item().account.clone().unwrap_or(account_id);
        let theirs = self.connect(&owner)?;
        let subject = held.item().subject.clone();
        let outcome = send_held(held, &theirs)?;
        Ok(Some(ScheduledReport {
            draft_id,
            subject,
            outcome,
        }))
    }

    /// Disk.
    pub fn scheduled_sends(&self, account_id: String) -> Result<Vec<ScheduledSend>> {
        let open = self.connect(&account_id)?;
        let mut list = scheduled::list(&open.store);
        list.sort_by_key(|item| item.at_ms);
        Ok(list.iter().map(ScheduledSend::from).collect())
    }

    /// Takes a message off the send-later list. Its draft stays in Drafts. Nothing to do when
    /// it is not on it; `Invalid` when it is too late (it is being sent), with the entry as it
    /// was. Disk.
    pub fn cancel_scheduled(&self, account_id: String, draft_id: String) -> Result<()> {
        let open = self.connect(&account_id)?;
        let held = self.hold_listed(&account_id, &open, &draft_id)?;
        held.map(Hold::release).transpose()?;
        Ok(())
    }

    /// Sends the send-later messages kept with this account that are due, each from its
    /// draft's own account. The drafts sent (or found gone). One whose server's answer
    /// never came is not sent again: it leaves the list, its draft stays in Drafts, and it
    /// is not listed here (`send_due_with_report` says so). Network.
    pub fn send_due(&self, account_id: String) -> Result<Vec<String>> {
        Ok(self
            .send_due_with_report(account_id)?
            .into_iter()
            .filter(|report| report.outcome != ScheduledOutcome::Unknown)
            .map(|report| report.draft_id)
            .collect())
    }

    /// `send_due`, saying what became of each message that left the list: sent (and its
    /// copy in Sent), gone, or `Unknown`, when the server's answer never came, which is
    /// never sent again by itself (tell the user to check Sent; its draft stays in Drafts).
    /// One that is not sent yet (offline, say) stays on the list and is not listed.
    /// Network.
    pub fn send_due_with_report(&self, account_id: String) -> Result<Vec<ScheduledReport>> {
        let open = self.connect(&account_id)?;
        let now = now_ms();
        let mut reports = Vec::new();
        for item in scheduled::list(&open.store) {
            if item.at_ms > now {
                continue;
            }
            let owner = item.account.clone().unwrap_or_else(|| account_id.clone());
            let Ok(theirs) = self.connect(&owner) else {
                continue; // not connected: later
            };
            // As it is now: moved to another time or taken off meanwhile, it does not go.
            let Ok(Some(held)) = scheduled::hold(&open.store, &item.draft_id, |_| true) else {
                continue;
            };
            if held.item().at_ms > now {
                continue;
            }
            let subject = held.item().subject.clone();
            // Not sent, it is still on the list: tried again later.
            let Ok(outcome) = send_held(held, &theirs) else {
                continue;
            };
            reports.push(ScheduledReport {
                draft_id: item.draft_id,
                subject,
                outcome,
            });
        }
        Ok(reports)
    }

    /// Files in Sent the copies this account kept of messages it sent (`SentCopy::
    /// SavedLocally`), never sending one again: for when the user reloads Sent, or the
    /// connection is back. What became of them: `Confirmed`, all filed; `SavedLocally`,
    /// some still kept for a later try; `Unconfirmed`, one cannot be filed (unreadable, or
    /// never confirmed as sent). `None`: none was kept (every provider but IMAP). Network.
    pub fn file_sent_copies(&self, account_id: String) -> Result<Option<SentCopy>> {
        let open = self.connect(&account_id)?;
        Ok(open.client.retry_sent_copies().map(SentCopy::from))
    }
}

/// The times Send later offers from now. Memory only.
#[uniffi::export]
pub fn send_later_times() -> Vec<SendLaterTime> {
    use nimbra_core::scheduled::Later;
    scheduled::later_times(chrono::Local::now())
        .into_iter()
        .map(|(kind, when)| SendLaterTime {
            kind: match kind {
                Later::InAnHour => SendLaterKind::InAnHour,
                Later::ThisEvening => SendLaterKind::ThisEvening,
                Later::TomorrowMorning => SendLaterKind::TomorrowMorning,
                Later::MondayMorning => SendLaterKind::MondayMorning,
            },
            at_ms: when.timestamp_millis(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::{engine, fake_account};
    use std::sync::atomic::Ordering;

    fn message() -> OutgoingMessage {
        OutgoingMessage {
            to: "ben@example.com".into(),
            subject: "Lunch".into(),
            ..OutgoingMessage::from(&mail::Outgoing::default())
        }
    }

    #[test]
    fn a_cancelled_message_is_in_drafts_once_and_never_sent() {
        let engine = engine();
        let (id, fake) = fake_account(&engine, "cancel@example.com");
        let queue = || engine.queue_send(id.clone(), message(), None).unwrap();

        // In its undo time.
        let send = queue();
        assert!(matches!(
            engine.cancel_send(send.clone()),
            CancelOutcome::InDrafts { .. }
        ));
        assert_eq!(send.deliver(), SendOutcome::NotWaiting);
        assert_eq!(engine.cancel_send(send), CancelOutcome::NotWaiting);
        assert_eq!(fake.drafts.lock().unwrap().len(), 1);

        // Waiting for the connection: kept until Drafts can be reached.
        let send = queue();
        fake.offline.store(true, Ordering::SeqCst);
        assert_eq!(send.deliver(), SendOutcome::WaitingForConnection);
        engine.wait_for_connection(send.clone());
        assert_eq!(engine.cancel_send(send.clone()), CancelOutcome::Waiting);
        assert!(send.is_kept());
        let waits = engine.pending_work(id.clone()).unwrap();
        assert_eq!(waits.waiting_messages, 1);
        assert!(waits.next_deadline_ms.is_some());
        assert!(engine.catch_up(id.clone()).is_err(), "still offline");
        fake.offline.store(false, Ordering::SeqCst);
        let done = engine.catch_up(id.clone()).unwrap();
        assert_eq!((done.sent, done.called_back, done.done), (0, 1, true));
        assert_eq!(engine.catch_up(id.clone()).unwrap().called_back, 0);
        assert_eq!(fake.drafts.lock().unwrap().len(), 2);
        assert!(fake.sent.lock().unwrap().is_empty());

        // Too late: it is sent, and there is no draft of it.
        let send = queue();
        assert_eq!(send.deliver(), SendOutcome::Sent);
        assert_eq!(engine.cancel_send(send), CancelOutcome::NotWaiting);
        assert_eq!(fake.drafts.lock().unwrap().len(), 2);
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn a_cancelled_message_left_by_an_earlier_run_goes_to_drafts() {
        let engine = engine();
        let (id, fake) = fake_account(&engine, "cancel-quit@example.com");
        let send = engine.queue_send(id.clone(), message(), None).unwrap();
        fake.offline.store(true, Ordering::SeqCst);
        assert_eq!(engine.cancel_send(send), CancelOutcome::Waiting);
        // The app quits: only what is on disk is left.
        locked(&engine.called_back).remove(&id);
        fake.offline.store(false, Ordering::SeqCst);
        let report = engine.unsent(id.clone()).unwrap();
        assert!(report.to_send.is_empty());
        assert_eq!(report.moved_to_drafts.len(), 1);
        assert_eq!(report.moved_to_drafts[0].why, LeftBehind::Writing);
        assert!(fake.sent.lock().unwrap().is_empty());
        engine.remove_account(id).unwrap();
    }

    const LATER: i64 = i64::MAX - 1;

    fn about(subject: &str) -> OutgoingMessage {
        OutgoingMessage {
            subject: subject.into(),
            ..message()
        }
    }

    /// An account whose draft gets a new id at each save, as on IMAP.
    fn renaming(engine: &Engine, email: &str) -> (String, Arc<nimbra_core::testing::Fake>) {
        let (id, fake) = fake_account(engine, email);
        fake.new_draft_each_save.store(true, Ordering::SeqCst);
        (id, fake)
    }

    fn listed(engine: &Engine, id: &str) -> Vec<(String, i64, String)> {
        let list = engine.scheduled_sends(id.to_string()).unwrap();
        list.into_iter()
            .map(|item| (item.draft_id, item.at_ms, item.subject))
            .collect()
    }

    #[test]
    fn a_scheduled_draft_saved_again_is_still_sent_at_its_time() {
        let engine = engine();
        for renames in [true, false] {
            let (id, fake) = fake_account(&engine, "autosave@example.com");
            fake.new_draft_each_save.store(renames, Ordering::SeqCst);
            let first = engine
                .schedule_send(id.clone(), about("One"), None, 1)
                .unwrap();
            let saved = engine
                .save_draft(id.clone(), Some(first.draft_id.clone()), about("Two"))
                .unwrap();
            assert_eq!(saved.id != first.draft_id, renames);
            assert_eq!(saved.stale_schedule, None);
            assert_eq!(listed(&engine, &id), [(saved.id.clone(), 1, "Two".into())]);
            let reports = engine.send_due_with_report(id.clone()).unwrap();
            assert_eq!(reports.len(), 1);
            assert!(matches!(reports[0].outcome, ScheduledOutcome::Sent { .. }));
            assert_eq!(reports[0].draft_id, saved.id);
            assert_eq!(fake.sent.lock().unwrap()[0].subject, "Two");
            assert!(listed(&engine, &id).is_empty());
            engine.remove_account(id).unwrap();
        }
    }

    #[test]
    fn a_scheduled_draft_kept_with_another_account_is_followed_there() {
        let engine = engine();
        let (id, fake) = renaming(&engine, "theirs@example.com");
        let (keeper, _) = fake_account(&engine, "keeper@example.com");
        let draft = engine
            .save_draft(id.clone(), None, about("One"))
            .unwrap()
            .id;
        let store = engine.connect(&keeper).unwrap().store.clone();
        let entry = |account: Option<String>| scheduled::Scheduled {
            draft_id: draft.clone(),
            at_ms: 1,
            subject: "One".into(),
            account,
        };
        // The keeper's own draft of the same id is not this one.
        scheduled::add(&store, entry(None)).unwrap();
        assert!(
            engine
                .hold_draft(&id, &engine.connect(&id).unwrap(), Some(&draft))
                .unwrap()
                .is_none()
        );
        scheduled::add(&store, entry(Some(id.clone()))).unwrap();
        let saved = engine
            .save_draft(id.clone(), Some(draft), about("Two"))
            .unwrap();
        assert_eq!(scheduled::list(&store)[0].account, Some(id.clone()));
        assert_eq!(listed(&engine, &keeper), [(saved.id, 1, "Two".into())]);
        assert_eq!(engine.send_due(keeper.clone()).unwrap().len(), 1);
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
        engine.remove_account(id).unwrap();
        engine.remove_account(keeper).unwrap();
    }

    #[test]
    fn a_scheduled_message_being_sent_is_not_saved_moved_deleted_or_sent_again() {
        let engine = engine();
        let (id, fake) = renaming(&engine, "going@example.com");
        let draft = engine
            .schedule_send(id.clone(), message(), None, 1)
            .unwrap()
            .draft_id;
        let store = engine.connect(&id).unwrap().store.clone();
        let sending = scheduled::hold(&store, &draft, |_| true).unwrap().unwrap();
        let refused = |result: Result<()>| {
            assert!(
                matches!(result, Err(NimbraError::Invalid { .. })),
                "{result:?}"
            );
        };
        let (a, d) = (|| id.clone(), || draft.clone());
        refused(engine.save_draft(a(), Some(d()), message()).map(drop));
        refused(
            engine
                .schedule_send(a(), message(), Some(d()), LATER)
                .map(drop),
        );
        refused(engine.reschedule(a(), d(), LATER).map(drop));
        refused(engine.send_scheduled_now(a(), d()).map(drop));
        refused(engine.queue_send(a(), message(), Some(d())).map(drop));
        refused(engine.delete_draft(a(), d()));
        refused(engine.cancel_scheduled(a(), d()));
        assert!(engine.send_due(a()).unwrap().is_empty());
        assert_eq!(listed(&engine, &id), [(d(), 1, "Lunch".into())]);
        assert_eq!(fake.drafts.lock().unwrap().len(), 1);
        assert!(fake.sent.lock().unwrap().is_empty());
        drop(sending);
        assert_eq!(engine.send_due(a()).unwrap(), [d()]);
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
        engine.remove_account(id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_list_that_cannot_be_written_is_said_with_the_saved_draft() {
        use std::os::unix::fs::PermissionsExt;
        let engine = engine();
        let (id, fake) = renaming(&engine, "full@example.com");
        let first = engine
            .schedule_send(id.clone(), message(), None, LATER)
            .unwrap();
        let store = engine.connect(&id).unwrap().store.clone();
        // Its claim's file is made before the folder takes no more.
        drop(scheduled::hold(&store, &first.draft_id, |_| true).unwrap());
        let folder = store.temp_folder();
        let allow =
            |mode| std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
        allow(0o500);
        if std::fs::write(folder.join("probe"), "").is_ok() {
            allow(0o700); // root writes anywhere
            engine.remove_account(id).unwrap();
            return;
        }
        let saved = engine.save_draft(id.clone(), Some(first.draft_id.clone()), message());
        let moved = engine.reschedule(id.clone(), first.draft_id.clone(), LATER - 1);
        allow(0o700);
        let saved = saved.unwrap();
        assert!(moved.is_err());
        assert_eq!(saved.stale_schedule.as_ref(), Some(&first));
        assert!(fake.drafts.lock().unwrap().contains_key(&saved.id));
        // As its documentation has it put right.
        engine
            .schedule_send(id.clone(), message(), Some(saved.id), LATER)
            .unwrap();
        engine.cancel_scheduled(id.clone(), first.draft_id).unwrap();
        let list = listed(&engine, &id);
        assert_eq!(list.len(), 1);
        assert!(fake.drafts.lock().unwrap().contains_key(&list[0].0));
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn a_scheduled_message_scheduled_again_is_listed_once() {
        let engine = engine();
        let (id, fake) = renaming(&engine, "again@example.com");
        let first = engine
            .schedule_send(id.clone(), message(), None, 1)
            .unwrap();
        let again = engine
            .schedule_send(id.clone(), about("Dinner"), Some(first.draft_id), LATER)
            .unwrap();
        let entry = [(again.draft_id.clone(), LATER, "Dinner".to_string())];
        assert_eq!(listed(&engine, &id), entry);
        assert!(engine.send_due(id.clone()).unwrap().is_empty());

        // The time alone: no draft is saved.
        let moved = engine
            .reschedule(id.clone(), again.draft_id.clone(), LATER - 1)
            .unwrap();
        assert_eq!((&moved.draft_id, moved.at_ms), (&again.draft_id, LATER - 1));
        assert_eq!(listed(&engine, &id)[0].1, LATER - 1);
        assert_eq!(fake.drafts.lock().unwrap().len(), 1);
        assert!(matches!(
            engine.reschedule(id.clone(), again.draft_id, 1),
            Err(NimbraError::Invalid { .. })
        ));
        assert!(matches!(
            engine.reschedule(id.clone(), "another".into(), LATER),
            Err(NimbraError::NotFound)
        ));
        assert_eq!(listed(&engine, &id)[0].1, LATER - 1);
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn a_scheduled_draft_that_cannot_be_sent_as_edited_is_not_scheduled() {
        let engine = engine();
        let (id, fake) = renaming(&engine, "unready@example.com");
        let nobody = || OutgoingMessage {
            to: String::new(),
            ..message()
        };
        let schedule = || {
            engine
                .schedule_send(id.clone(), message(), None, 1)
                .unwrap()
                .draft_id
        };
        let draft = schedule();
        let saved = engine
            .save_draft(id.clone(), Some(draft.clone()), nobody())
            .unwrap();
        assert!(saved.unscheduled && saved.stale_schedule.is_none());
        assert!(fake.drafts.lock().unwrap().contains_key(&saved.id));
        assert!(listed(&engine, &id).is_empty());
        // Cancelled too, as an app does: harmless.
        engine.cancel_scheduled(id.clone(), draft).unwrap();
        engine
            .cancel_scheduled(id.clone(), saved.id.clone())
            .unwrap();
        // A draft that had no time says nothing of one.
        let again = engine.save_draft(id.clone(), Some(saved.id), nobody());
        assert!(!again.unwrap().unscheduled);

        // Off the list before the save: cut short there, it is not scheduled.
        let draft = schedule();
        fake.offline.store(true, Ordering::SeqCst);
        assert!(
            engine
                .save_draft(id.clone(), Some(draft), nobody())
                .is_err()
        );
        fake.offline.store(false, Ordering::SeqCst);
        assert!(listed(&engine, &id).is_empty());
        assert!(engine.send_due(id.clone()).unwrap().is_empty());

        // Scheduled again, it is refused, and the one before the edit goes neither.
        let draft = schedule();
        assert!(matches!(
            engine.schedule_send(id.clone(), nobody(), Some(draft), LATER),
            Err(NimbraError::Invalid { .. })
        ));
        assert!(listed(&engine, &id).is_empty());
        assert!(engine.send_due(id.clone()).unwrap().is_empty());
        assert!(fake.sent.lock().unwrap().is_empty());
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn a_failed_save_keeps_the_schedule_only_for_the_same_recipients() {
        let engine = engine();
        let (id, fake) = fake_account(&engine, "unsaved@example.com");
        let schedule = || {
            engine
                .schedule_send(id.clone(), message(), None, 1)
                .unwrap()
                .draft_id
        };
        let again = |draft: &str, to: &str| {
            let edited = OutgoingMessage {
                to: to.into(),
                ..about("Edited")
            };
            engine
                .schedule_send(id.clone(), edited, Some(draft.into()), LATER)
                .unwrap_err()
        };
        let refused = |draft: &str, to: &str| {
            fake.refuses_saving.store(true, Ordering::SeqCst);
            let error = again(draft, to);
            fake.refuses_saving.store(false, Ordering::SeqCst);
            assert!(matches!(error, NimbraError::Failed { .. }));
        };
        // The same people, written another way: it keeps the time it had.
        let draft = schedule();
        refused(&draft, "Ben <BEN@example.com>");
        assert_eq!(listed(&engine, &id), [(draft.clone(), 1, "Lunch".into())]);
        // Another: it must not go to the one before.
        refused(&draft, "ana@example.com");
        assert!(listed(&engine, &id).is_empty());
        // Offline: what is kept of it tells, for a save of the draft too.
        let offline = |draft: &str, edited: OutgoingMessage| {
            fake.offline.store(true, Ordering::SeqCst);
            let scheduling =
                engine.schedule_send(id.clone(), edited.clone(), Some(draft.into()), LATER);
            let left = listed(&engine, &id).len();
            let saving = engine.save_draft(id.clone(), Some(draft.into()), edited);
            fake.offline.store(false, Ordering::SeqCst);
            assert!(matches!(scheduling, Err(NimbraError::Offline)));
            assert!(matches!(saving, Err(NimbraError::Offline)));
            assert_eq!(listed(&engine, &id).len(), left);
            left == 1
        };
        let removed = || OutgoingMessage {
            to: "ana@example.com".into(),
            ..message()
        };
        let draft = schedule();
        assert!(offline(&draft, about("Edited")));
        assert!(!offline(&draft, removed()));
        // The same by a save of the draft alone, once it had other recipients.
        let draft = schedule();
        engine
            .save_draft(id.clone(), Some(draft.clone()), removed())
            .unwrap();
        fake.offline.store(true, Ordering::SeqCst);
        let save = |edited| engine.save_draft(id.clone(), Some(draft.clone()), edited);
        assert!(save(removed()).is_err());
        assert_eq!(listed(&engine, &id).len(), 1);
        assert!(save(message()).is_err());
        assert!(listed(&engine, &id).is_empty());
        fake.offline.store(false, Ordering::SeqCst);

        // Nothing kept of it (an earlier version's): the server's draft tells, when read.
        let draft = schedule();
        let earlier = || {
            let store = engine.connect(&id).unwrap().store.clone();
            let entry = scheduled::list(&store).remove(0);
            scheduled::add(&store, entry).unwrap();
        };
        earlier();
        refused(&draft, "ben@example.com");
        assert_eq!(listed(&engine, &id).len(), 1);
        refused(&draft, "ana@example.com");
        assert!(listed(&engine, &id).is_empty());
        let draft = schedule();
        earlier();
        assert!(!offline(&draft, message()));
        assert!(engine.send_due(id.clone()).unwrap().is_empty());
        assert!(fake.sent.lock().unwrap().is_empty());
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn a_message_cancelled_on_a_full_disk_is_not_kept_and_never_sent() {
        let engine = engine();
        let (id, fake) = fake_account(&engine, "cancel-full@example.com");
        let store = engine.connect(&id).unwrap().store.clone();
        let send = engine.queue_send(id.clone(), message(), None).unwrap();
        fake.offline.store(true, Ordering::SeqCst);
        store.full.store(true, Ordering::SeqCst);
        assert_eq!(engine.cancel_send(send.clone()), CancelOutcome::Waiting);
        assert!(!send.is_kept());
        // Quitting now loses it, and must not send it.
        assert!(engine.unsent(id.clone()).unwrap().to_send.is_empty());
        // Room again: it is kept, then in Drafts.
        store.full.store(false, Ordering::SeqCst);
        engine.save_called_back(&id);
        assert!(send.is_kept());
        fake.offline.store(false, Ordering::SeqCst);
        assert_eq!(engine.catch_up(id.clone()).unwrap().called_back, 1);
        assert_eq!(fake.drafts.lock().unwrap().len(), 1);
        assert!(fake.sent.lock().unwrap().is_empty());
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn a_crash_as_a_scheduled_message_is_sent_sends_it_once() {
        let engine = engine();
        for picked_up_first in [true, false] {
            let (id, fake) = fake_account(&engine, "crash@example.com");
            let schedule = || {
                engine
                    .schedule_send(id.clone(), message(), None, 1)
                    .unwrap()
                    .draft_id
            };
            let open = engine.connect(&id).unwrap();
            // Killed in `queue_send`: the message is kept, the entry still there.
            let draft = schedule();
            let left = Job::new(
                id.clone(),
                1,
                open.client.clone(),
                Some(open.store.clone()),
                sending::QueuedMail {
                    draft_id: Some(draft.clone()),
                    outgoing: engine.outgoing(&id, &about("Edited")),
                },
            )
            .unwrap();
            assert!(left.keep());
            drop(left);
            if !picked_up_first {
                let reports = engine.send_due_with_report(id.clone()).unwrap();
                assert_eq!(reports.len(), 1);
                assert_eq!(reports[0].outcome, ScheduledOutcome::Gone);
                assert!(fake.sent.lock().unwrap().is_empty());
            }
            let report = engine.unsent(id.clone()).unwrap();
            assert_eq!(report.to_send.len(), 1);
            // Off the list before it goes: also where the server keeps the draft.
            assert!(listed(&engine, &id).is_empty());
            assert_eq!(report.to_send[0].deliver(), SendOutcome::Sent);
            assert!(engine.send_due(id.clone()).unwrap().is_empty());
            let sent = fake.sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].subject, "Edited");
            drop(sent);
            engine.remove_account(id).unwrap();
        }
    }

    #[test]
    fn a_scheduled_message_that_cannot_be_kept_to_send_stays_scheduled() {
        let engine = engine();
        let (id, _) = fake_account(&engine, "no-room@example.com");
        let draft = engine
            .schedule_send(id.clone(), message(), None, LATER)
            .unwrap()
            .draft_id;
        let store = engine.connect(&id).unwrap().store.clone();
        store.full.store(true, Ordering::SeqCst);
        assert!(
            engine
                .queue_send(id.clone(), message(), Some(draft))
                .is_err()
        );
        store.full.store(false, Ordering::SeqCst);
        assert_eq!(listed(&engine, &id).len(), 1);
        assert!(engine.unsent(id.clone()).unwrap().to_send.is_empty());
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn who_was_already_sent_a_scheduled_message_is_never_sent_another() {
        let engine = engine();
        let (id, fake) = renaming(&engine, "served@example.com");
        let store = engine.connect(&id).unwrap().store.clone();
        let hidden = |subject: &str| OutgoingMessage {
            bcc: "carl@example.com, dan@example.com".into(),
            ..about(subject)
        };
        let carl = ["carl@example.com".to_string()];
        // Its Bcc copies partly went, then the rest failed.
        let schedule = || {
            let draft = engine
                .schedule_send(id.clone(), hidden("One"), None, LATER)
                .unwrap()
                .draft_id;
            scheduled::keep_served(&store, &draft, &carl).unwrap();
            draft
        };
        let draft = schedule();
        let send = engine
            .queue_send(id.clone(), hidden("Two"), Some(draft.clone()))
            .unwrap();
        assert_eq!(send.message().bcc, "dan@example.com");
        // Taken back, the list has it again.
        assert!(send.undo());
        assert_eq!(listed(&engine, &id).len(), 1);
        assert_eq!(scheduled::served(&store, &draft), carl);
        // Sent, with someone new: only who has it is skipped.
        let changed = OutgoingMessage {
            bcc: "carl@example.com, eve@example.com".into(),
            ..about("Three")
        };
        let send = engine
            .queue_send(id.clone(), changed.clone(), Some(draft))
            .unwrap();
        assert_eq!(send.deliver(), SendOutcome::Sent);
        assert_eq!(fake.sent.lock().unwrap()[0].bcc, "eve@example.com");
        // Off the list and saved under another id first, it is known all the same.
        let draft = schedule();
        engine.cancel_scheduled(id.clone(), draft.clone()).unwrap();
        let saved = engine
            .save_draft(id.clone(), Some(draft.clone()), changed.clone())
            .unwrap();
        assert_ne!(saved.id, draft);
        let send = engine
            .queue_send(id.clone(), changed, Some(saved.id))
            .unwrap();
        assert_eq!(send.message().bcc, "eve@example.com");
        assert!(send.undo());
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn an_edit_that_takes_someone_out_is_off_the_list_while_it_is_saved() {
        let engine = engine();
        let carl = ["carl@example.com".to_string()];
        let to = |to: &str, cc: &str| OutgoingMessage {
            to: to.into(),
            cc: cc.into(),
            ..message()
        };
        let both = || to("ben@example.com, ana@example.com", "");
        for renames in [true, false] {
            let (id, fake) = fake_account(&engine, "set-aside@example.com");
            fake.new_draft_each_save.store(renames, Ordering::SeqCst);
            let open = engine.connect(&id).unwrap();
            let store = open.store.clone();
            let schedule = || {
                let draft = engine
                    .schedule_send(id.clone(), both(), None, LATER)
                    .unwrap()
                    .draft_id;
                scheduled::keep_served(&store, &draft, &carl).unwrap();
                draft
            };
            // How many are on the list as the server is asked to save, when the message can
            // not be cancelled either.
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let watch = |draft: &str| {
                let (engine, id, draft) = (engine.clone(), id.clone(), draft.to_string());
                let seen = seen.clone();
                *fake.on_save.lock().unwrap() = Some(Box::new(move || {
                    let cancelled = engine.cancel_scheduled(id.clone(), draft.clone());
                    assert!(matches!(cancelled, Err(NimbraError::Invalid { .. })));
                    seen.lock().unwrap().push(listed(&engine, &id).len());
                }));
            };
            let edits = [
                (about("Edited"), 0),
                (
                    to("ben@example.com, ana@example.com, eve@example.com", ""),
                    1,
                ),
                (to("ben@example.com", ""), 0),
                (to("ben@example.com", "ana@example.com"), 0),
            ];
            for (edited, on_list) in edits {
                for again in [false, true] {
                    let draft = schedule();
                    watch(&draft);
                    let now = if again {
                        let sent = engine.schedule_send(
                            id.clone(),
                            edited.clone(),
                            Some(draft),
                            LATER + 1,
                        );
                        sent.unwrap().draft_id
                    } else {
                        let saved = engine.save_draft(id.clone(), Some(draft), edited.clone());
                        let saved = saved.unwrap();
                        assert!(!saved.unscheduled && saved.stale_schedule.is_none());
                        saved.id
                    };
                    *fake.on_save.lock().unwrap() = None;
                    assert_eq!(std::mem::take(&mut *seen.lock().unwrap()), [on_list]);
                    // Back at its time, and who has theirs is still known.
                    let entry = (
                        now.clone(),
                        LATER + i64::from(again),
                        edited.subject.clone(),
                    );
                    assert_eq!(listed(&engine, &id), [entry]);
                    assert_eq!(scheduled::served(&store, &now), carl);
                    engine.cancel_scheduled(id.clone(), now).unwrap();
                }
            }

            // The app ends after the save, before the entry is written.
            for (edited, left) in [(to("ben@example.com", ""), 0), (both(), 1)] {
                let draft = schedule();
                let held = engine.hold_draft(&id, &open, Some(&draft)).unwrap();
                let outgoing = engine.outgoing(&id, &edited);
                let ended = save_held(&*open.client, &store, Some(&draft), &outgoing, held);
                let (saved, held) = ended.unwrap();
                drop(held);
                assert_eq!(listed(&engine, &id).len(), left);
                assert!(fake.drafts.lock().unwrap().contains_key(&saved.id));
                assert_eq!(scheduled::served(&store, &draft), carl);
                engine.cancel_scheduled(id.clone(), draft).unwrap();
            }

            // It could not be put back: said, and not scheduled.
            for again in [false, true] {
                let draft = schedule();
                let full = store.full.clone();
                *fake.on_save.lock().unwrap() =
                    Some(Box::new(move || full.store(true, Ordering::SeqCst)));
                let edited = to("ben@example.com", "");
                if again {
                    let sent = engine.schedule_send(id.clone(), edited, Some(draft), LATER);
                    assert!(sent.is_err());
                } else {
                    let saved = engine.save_draft(id.clone(), Some(draft), edited).unwrap();
                    assert!(saved.unscheduled && saved.stale_schedule.is_none());
                }
                *fake.on_save.lock().unwrap() = None;
                store.full.store(false, Ordering::SeqCst);
                assert!(listed(&engine, &id).is_empty());
            }
            assert!(fake.sent.lock().unwrap().is_empty());
            engine.remove_account(id).unwrap();
        }
    }

    #[test]
    fn undo_puts_a_schedule_back_only_for_the_same_recipients_and_protection() {
        let engine = engine();
        let (id, fake) = fake_account(&engine, "undone@example.com");
        let restored = |to: &str, earlier: bool| {
            let draft = engine
                .schedule_send(id.clone(), message(), None, LATER)
                .unwrap()
                .draft_id;
            if earlier {
                let store = engine.connect(&id).unwrap().store.clone();
                let entry = scheduled::list(&store).remove(0);
                scheduled::add(&store, entry).unwrap();
            }
            let edited = OutgoingMessage {
                to: to.into(),
                ..about("Edited")
            };
            let send = engine
                .queue_send(id.clone(), edited, Some(draft.clone()))
                .unwrap();
            assert!(send.undo());
            let left = listed(&engine, &id).len();
            engine.delete_draft(id.clone(), draft).unwrap();
            assert!(listed(&engine, &id).is_empty());
            left == 1
        };
        for earlier in [false, true] {
            assert!(restored("ben@example.com", earlier));
            assert!(!restored("ana@example.com", earlier));
            assert!(!restored("ben@example.com, ana@example.com", earlier));
        }
        assert!(fake.sent.lock().unwrap().is_empty());
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn a_scheduled_draft_deleted_or_sent_from_the_composer_has_no_schedule() {
        let engine = engine();
        let (id, fake) = renaming(&engine, "used@example.com");
        let schedule = |at_ms| {
            engine
                .schedule_send(id.clone(), message(), None, at_ms)
                .unwrap()
                .draft_id
        };
        engine.delete_draft(id.clone(), schedule(1)).unwrap();
        assert!(listed(&engine, &id).is_empty());
        // Not deleted (offline): it keeps its time.
        let draft = schedule(LATER);
        fake.offline.store(true, Ordering::SeqCst);
        assert!(engine.delete_draft(id.clone(), draft.clone()).is_err());
        fake.offline.store(false, Ordering::SeqCst);
        assert_eq!(listed(&engine, &id).len(), 1);

        // Sent by hand, it goes once, and Undo gives it its time back.
        let queue = |draft: String| {
            engine
                .queue_send(id.clone(), message(), Some(draft))
                .unwrap()
        };
        let send = queue(draft.clone());
        assert!(listed(&engine, &id).is_empty());
        assert!(send.undo());
        assert_eq!(
            listed(&engine, &id),
            [(draft.clone(), LATER, "Lunch".into())]
        );
        assert_eq!(queue(draft).deliver(), SendOutcome::Sent);
        assert!(listed(&engine, &id).is_empty());
        // Due by the time of Undo, it does not go behind the one writing it.
        let send = queue(schedule(1));
        assert!(engine.send_due(id.clone()).unwrap().is_empty());
        assert!(send.undo());
        assert!(listed(&engine, &id).is_empty());
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn send_now_sends_that_message_alone_and_a_refused_one_keeps_its_time() {
        let engine = engine();
        let (id, fake) = fake_account(&engine, "now@example.com");
        let schedule = |subject: &str, at_ms| {
            engine
                .schedule_send(id.clone(), about(subject), None, at_ms)
                .unwrap()
                .draft_id
        };
        let due = schedule("Due", 1);
        let later = schedule("Later", LATER);
        let now = |draft: &str| engine.send_scheduled_now(id.clone(), draft.to_string());
        fake.offline.store(true, Ordering::SeqCst);
        assert!(matches!(now(&later), Err(NimbraError::Offline)));
        fake.offline.store(false, Ordering::SeqCst);
        fake.refuses_sending.store(true, Ordering::SeqCst);
        assert!(matches!(
            now(&later),
            Err(NimbraError::Failed { message }) if message.contains("550")
        ));
        fake.refuses_sending.store(false, Ordering::SeqCst);
        assert!(fake.sent.lock().unwrap().is_empty());
        assert_eq!(
            listed(&engine, &id)[1],
            (later.clone(), LATER, "Later".into())
        );

        let report = now(&later).unwrap().unwrap();
        assert_eq!((&*report.draft_id, &*report.subject), (&*later, "Later"));
        assert!(matches!(report.outcome, ScheduledOutcome::Sent { .. }));
        assert_eq!(now(&later).unwrap(), None);
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
        assert_eq!(listed(&engine, &id), [(due.clone(), 1, "Due".into())]);

        // Its answer lost: never sent again.
        fake.send_answer_lost.store(true, Ordering::SeqCst);
        let report = now(&due).unwrap().unwrap();
        assert_eq!(report.outcome, ScheduledOutcome::Unknown);
        assert_eq!(now(&due).unwrap(), None);
        assert!(engine.send_due(id.clone()).unwrap().is_empty());
        assert_eq!(fake.sent.lock().unwrap().len(), 2);
        engine.remove_account(id).unwrap();
    }
}
