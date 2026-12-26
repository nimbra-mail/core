//! Send later. Each account's store has its list, which is the truth: whoever sends from
//! it takes the message out there and then, whichever account is shown by that time.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::store::Store;
use crate::{mail, outbox};

const LIST: &str = "scheduled";

/// A message to send later: its saved draft and when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scheduled {
    pub draft_id: String,
    pub at_ms: i64,
    pub subject: String,
    /// The account the draft is in, when not the one whose store keeps this list.
    #[serde(default)]
    pub account: Option<String>,
}

/// Whom a scheduled message goes to and how it is protected, in the version on the server.
/// Kept beside its entry, in a record of its own, to tell without the server whether an edit
/// that could not be saved changed either. It has addresses in it: never logged, and so it
/// has no `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Audience {
    to: BTreeSet<String>,
    cc: BTreeSet<String>,
    bcc: BTreeSet<String>,
    protection: crate::protection::Protection,
}

impl Audience {
    /// `outgoing`'s; `None` when an address in it is not one. Memory only.
    pub fn of(outgoing: &mail::Outgoing) -> Option<Self> {
        let people = |list: &str| -> Option<BTreeSet<String>> {
            let addresses = mail::addresses(list).ok()?;
            Some(addresses.iter().map(|a| a.to_lowercase()).collect())
        };
        Some(Audience {
            to: people(&outgoing.to)?,
            cc: people(&outgoing.cc)?,
            bcc: people(&outgoing.bcc)?,
            protection: outgoing.protection,
        })
    }

    /// Whether `now` still goes to everyone this does, each in the same field, and is
    /// protected the same: people may only have been added. Memory only.
    pub fn is_kept_by(&self, now: &Audience) -> bool {
        self.to.is_subset(&now.to)
            && self.cc.is_subset(&now.cc)
            && self.bcc.is_subset(&now.bcc)
            && self.protection == now.protection
    }

    /// That of the draft as the server has it; `None` when it cannot be read. Blocking
    /// (network).
    pub fn of_saved(client: &mail::Client, draft_id: &str) -> Option<Self> {
        Self::of(&mail::Outgoing::from(&client.draft(draft_id).ok()?))
    }
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Sent,
    /// Its draft is gone: sent already, or deleted.
    Gone,
}

/// What became of a scheduled send (`send_with_report`).
#[derive(Debug, PartialEq)]
pub enum SendReport {
    /// Sent, and what became of its copy in Sent.
    Sent(mail::SentCopy),
    /// A previous submission may have reached the server. Never submit the draft again automatically.
    Unknown,
    /// Not sent, as what is needed to send it only once could not be saved: tried again.
    NotSaved,
    /// The server said no, and why: still on the list and tried again, for the app to tell
    /// the user.
    Refused(String),
    /// Its draft is gone: sent already, or deleted.
    Gone,
}

pub fn list(store: &Store) -> Vec<Scheduled> {
    store.load(LIST).unwrap_or_default()
}

pub fn add(store: &Store, item: Scheduled) -> anyhow::Result<()> {
    add_for(store, item, None)
}

/// `add`, keeping whom it goes to (`Hold::audience`), when known. Blocking (disk).
pub fn add_for(store: &Store, item: Scheduled, goes: Option<&Audience>) -> anyhow::Result<()> {
    keep_audience(store, &item.draft_id, goes);
    store.update(LIST, |list: &mut Vec<Scheduled>| {
        list.retain(|kept| kept.draft_id != item.draft_id);
        list.push(item);
    })?;
    Ok(())
}

/// Keeps whom the scheduled draft goes to, in place of what was kept: with none, or when it
/// cannot be written, nothing is, which is asked of the server when it matters.
fn keep_audience(store: &Store, draft_id: &str, goes: Option<&Audience>) {
    let name = audience_name(draft_id);
    if goes.is_none_or(|goes| store.checkpoint(&name, goes).is_err())
        && store.has_record(&name).unwrap_or(true)
    {
        store.remove(&name);
    }
}

/// `add`, handed to the store's writer: on disk before quitting ends. The answer says
/// whether it was written.
pub fn add_soon(
    store: &std::sync::Arc<Store>,
    item: Scheduled,
) -> futures::channel::oneshot::Receiver<anyhow::Result<()>> {
    store.update_soon(LIST, move |list: &mut Vec<Scheduled>| {
        list.retain(|kept| kept.draft_id != item.draft_id);
        list.push(item);
    })
}

/// Takes one off the list without sending it (its draft stays). Blocking.
pub fn remove(store: &Store, draft_id: &str) -> anyhow::Result<()> {
    take_off(store, draft_id)?;
    keep_served(store, draft_id, &[])
}

/// `remove`, leaving who was already sent it (`served`).
fn take_off(store: &Store, draft_id: &str) -> anyhow::Result<()> {
    // Commit list removal before releasing the on-disk submission marker.
    store.update_record(
        LIST,
        |list: &mut Vec<Scheduled>| {
            list.retain(|kept| kept.draft_id != draft_id);
        },
        true,
    )?;
    keep_audience(store, draft_id, None);
    Ok(())
}

/// The Bcc recipients of a draft that were sent a message of their own already, by a send
/// that then failed (`submit_saved`). Blocking (disk).
pub fn served(store: &Store, draft_id: &str) -> Vec<String> {
    store.load(&apart_name(draft_id)).unwrap_or_default()
}

/// Keeps who was (`served`), in place of what was kept; nothing for none. Blocking (disk).
pub fn keep_served(store: &Store, draft_id: &str, served: &[String]) -> anyhow::Result<()> {
    let name = apart_name(draft_id);
    if !served.is_empty() {
        store.checkpoint(&name, &served)?;
    } else if store.has_record(&name).unwrap_or(true) {
        store.remove(&name);
    }
    Ok(())
}

/// A draft that is not on the list was saved as `now`: who was sent it already goes with it.
/// Blocking (disk).
pub fn follow_served(store: &Store, draft_id: &str, now: &str) {
    let served = served(store, draft_id);
    if draft_id == now || served.is_empty() {
        return;
    }
    if keep_served(store, now, &served).is_err() {
        eprintln!("nimbra: could not save who a scheduled message went to");
        return;
    }
    store.remove(&apart_name(draft_id));
}

/// `outgoing` without the Bcc recipients in `served`. All of them stay when nobody else is
/// left to send it to: it is them it is meant for now. Memory only.
pub fn without_served(mut outgoing: mail::Outgoing, served: &[String]) -> mail::Outgoing {
    let Ok((to, cc, bcc)) = outgoing.recipients() else {
        return outgoing;
    };
    let is_served = |address: &String| served.iter().any(|s| s.eq_ignore_ascii_case(address));
    let left: Vec<String> = bcc.iter().filter(|a| !is_served(a)).cloned().collect();
    if left.len() < bcc.len() && !(to.is_empty() && cc.is_empty() && left.is_empty()) {
        outgoing.bcc = left.join(", ");
    }
    outgoing
}

/// Sends a saved draft. When S/MIME would show who is in its Bcc, each of them is sent a
/// message of their own first (`sending::apart`), and who was is kept, so that trying the
/// rest again on a later check never sends them another. Blocking (network).
fn submit_saved(
    store: &Store,
    client: &mail::Client,
    draft_id: &str,
) -> anyhow::Result<mail::SentCopy> {
    match client.send_saved_with_copy(draft_id) {
        Err(error) if error.is::<crate::protection::ShowsBcc>() => {}
        result => return result,
    }
    let mut rest = mail::Outgoing::from(&client.draft(draft_id).map_err(mail::before_sending)?);
    let name = apart_name(draft_id);
    let mut sent: Vec<String> = store.load(&name).unwrap_or_default();
    let mut bcc = mail::addresses(&rest.bcc)?;
    bcc.retain(|address| !sent.iter().any(|done| done.eq_ignore_ascii_case(address)));
    rest.bcc = bcc.join(", ");
    let whole = rest.clone();
    let filed = crate::sending::apart(client, &whole, |address, left| {
        sent.push(address.to_string());
        if store.checkpoint(&name, &sent).is_err() {
            eprintln!("nimbra: could not save who a scheduled message went to");
        }
        rest = left.clone();
    })?;
    let copy = client.send_with_copy(Some(draft_id), &rest)?;
    Ok(crate::sending::least_filed(filed, copy))
}

/// A scheduled message that is being sent, or whose draft is being saved, right now.
#[derive(Debug)]
pub struct BeingSent;

impl std::fmt::Display for BeingSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This scheduled message is being sent or saved. Try again in a moment.")
    }
}

impl std::error::Error for BeingSent {}

/// A scheduled message held (`hold`): until this is dropped nobody else sends it, moves it
/// or saves its draft through a hold of their own.
pub struct Hold {
    store: Arc<Store>,
    item: Scheduled,
    /// Off the list while its draft is saved (`set_aside`).
    aside: bool,
    _claim: std::fs::File,
}

/// Holds the message of `draft_id` in the list `store` keeps, if `whose` takes the account
/// its entry names (`Scheduled::account`): the claim is the one a send takes, so the two
/// never cross. `None` when it is not on the list; fails with `BeingSent` while someone else
/// has it, also one set aside (`Hold::set_aside`), told for the entries of the account whose
/// list it is. Blocking (disk).
pub fn hold(
    store: &Arc<Store>,
    draft_id: &str,
    whose: impl Fn(Option<&str>) -> bool,
) -> anyhow::Result<Option<Hold>> {
    let listed = || {
        list(store)
            .into_iter()
            .find(|item| item.draft_id == draft_id && whose(item.account.as_deref()))
    };
    let name = claim_name(draft_id);
    if listed().is_none() {
        // Being saved, it comes back: it is not to be taken for one that is not scheduled.
        if whose(None) && store.is_claimed(&name)? {
            anyhow::bail!(BeingSent);
        }
        return Ok(None);
    }
    let Some(claim) = store.try_claim(&name)? else {
        anyhow::bail!(BeingSent);
    };
    // As it is now that nobody else has it.
    let Some(item) = listed() else {
        store.remove(&name);
        return Ok(None);
    };
    Ok(Some(Hold {
        store: store.clone(),
        item,
        aside: false,
        _claim: claim,
    }))
}

impl Hold {
    pub fn item(&self) -> &Scheduled {
        &self.item
    }

    /// Whom its draft goes to, as last saved from here; `None` when that was not kept (one
    /// scheduled by the desktop app or an earlier version). Blocking (disk).
    pub fn audience(&self) -> Option<Audience> {
        self.store.load(&audience_name(&self.item.draft_id))
    }

    /// Who was sent it already (`served`). Blocking (disk).
    pub fn served(&self) -> Vec<String> {
        served(&self.store, &self.item.draft_id)
    }

    /// Takes its entry off the list, still held, until `replace` puts it back: before a save
    /// that takes someone out or changes the protection. A crash before then leaves it off
    /// the list, never going as it was. What is known of an earlier try and who was sent it
    /// (`served`) stay kept. On an error it is on the list as it was. Blocking (disk).
    pub fn set_aside(&mut self) -> anyhow::Result<()> {
        take_off(&self.store, &self.item.draft_id)?;
        self.aside = true;
        Ok(())
    }

    /// Whether it was (`set_aside`). Memory only.
    pub fn is_aside(&self) -> bool {
        self.aside
    }

    /// Before a save that changes it: cut short, what was kept could be wrong. Blocking (disk).
    pub fn forget_audience(&self) {
        keep_audience(&self.store, &self.item.draft_id, None);
    }

    /// Its entry as `now`, in place of what it was, in one write that is on disk when this
    /// returns: a crash leaves the one or the other, never both or neither. What is known of
    /// an earlier try goes with it, so that another draft id never sends it again. The entry
    /// written, or `None` when it was taken off the list meanwhile and so stays off (`or_add`
    /// puts it there all the same). `goes`: whom the draft just saved goes to; `None` leaves
    /// what was kept of that. One set aside (`set_aside`) goes back on the list. On an error
    /// the list is as it was, so one set aside stays off it, and who was sent it (`served`)
    /// is kept by the draft it is now. Blocking (disk).
    pub fn replace(
        self,
        now: Scheduled,
        or_add: bool,
        goes: Option<&Audience>,
    ) -> anyhow::Result<Option<Scheduled>> {
        let draft_id = now.draft_id.clone();
        let written = self.write(now, or_add || self.aside, goes);
        if written.is_err() && self.aside {
            // Not scheduled any more: only who was sent it still counts.
            follow_served(&self.store, &self.item.draft_id, &draft_id);
            keep_audience(&self.store, &draft_id, None);
            for name in [claim_name(&self.item.draft_id), claim_name(&draft_id)] {
                self.store.remove(&name);
            }
        }
        written
    }

    fn write(
        &self,
        now: Scheduled,
        or_add: bool,
        goes: Option<&Audience>,
    ) -> anyhow::Result<Option<Scheduled>> {
        let kept = goes.is_none().then(|| self.audience()).flatten();
        keep_audience(&self.store, &now.draft_id, goes.or(kept.as_ref()));
        if now == self.item && !or_add {
            return Ok(Some(now));
        }
        let (store, before) = (&self.store, &self.item.draft_id);
        let moves = now.draft_id != *before;
        if moves {
            // First, so that the new entry is never on the list without them.
            if store.has_record(&claim_name(before))? {
                store.checkpoint(&claim_name(&now.draft_id), &self.item.at_ms)?;
            }
            if store.has_record(&apart_name(before))? {
                let sent: Vec<String> = store
                    .load(&apart_name(before))
                    .ok_or_else(|| anyhow::anyhow!("could not read who it was sent to"))?;
                store.checkpoint(&apart_name(&now.draft_id), &sent)?;
            }
        }
        let draft_id = now.draft_id.clone();
        let mut written = None;
        store.update_record(
            LIST,
            |list: &mut Vec<Scheduled>| {
                let was = list.iter().any(|kept| kept.draft_id == *before);
                if was || or_add {
                    list.retain(|kept| kept.draft_id != *before && kept.draft_id != now.draft_id);
                    list.push(now.clone());
                    written = Some(now);
                }
            },
            true,
        )?;
        if moves {
            store.remove(&apart_name(before));
            store.remove(&audience_name(before));
            store.remove(&claim_name(before));
        }
        if written.is_none() {
            keep_audience(store, &draft_id, None);
        }
        Ok(written)
    }

    /// Takes it off the list: its draft is sent some other way, or deleted. What it was, to
    /// put it back. Who was sent it already (`served`) stays kept by its draft, for whatever
    /// sends that next. Blocking (disk).
    pub fn release(self) -> anyhow::Result<Released> {
        let goes = self.audience();
        take_off(&self.store, &self.item.draft_id)?;
        self.store.remove(&claim_name(&self.item.draft_id));
        Ok(Released {
            store: self.store,
            item: self.item,
            goes,
        })
    }

    /// Sends it now, whatever its time, as `send_with_report` does: once at most, and signed
    /// and encrypted as its draft says. An error means it was not sent and is on the list as
    /// it was, with its own time. Blocking (network).
    pub fn send(self, client: &mail::Client) -> anyhow::Result<SendReport> {
        let submit = || submit_saved(&self.store, client, &self.item.draft_id);
        submit_held(&self.store, &self.item, true, submit).map_err(|unsent| match unsent {
            Unsent::NotSaved => anyhow::anyhow!(
                "It was not sent: what is needed to send it only once could not be saved."
            ),
            Unsent::Failed(error) => error,
        })
    }
}

/// An entry taken off the list (`Hold::release`).
pub struct Released {
    store: Arc<Store>,
    item: Scheduled,
    goes: Option<Audience>,
}

impl Released {
    pub fn item(&self) -> &Scheduled {
        &self.item
    }

    /// Whom its draft goes to, as `Hold::audience`. Memory only.
    pub fn audience(&self) -> Option<&Audience> {
        self.goes.as_ref()
    }

    /// Puts it back as it was, with who was sent it by now (`served`), kept first: without
    /// that it does not go back. Blocking (disk).
    pub fn put_back(self, served: &[String]) -> anyhow::Result<()> {
        keep_served(&self.store, &self.item.draft_id, served)?;
        add_for(&self.store, self.item, self.goes.as_ref())
    }
}

/// Sends one, unless someone else is on it or has sent it. `None`: nothing came of it.
/// Blocking.
/// As before `send_with_report`: a send whose answer never came is tried again on a later
/// check, as `None`.
pub fn send(store: &Store, client: &mail::Client, draft_id: &str) -> Option<Outcome> {
    send_once(store, draft_id, false, || {
        submit_saved(store, client, draft_id)
    })
    .and_then(SendReport::completed)
}

impl SendReport {
    /// Legacy callers, including the Swift bridge, treat every Some as sent or gone.
    fn completed(self) -> Option<Outcome> {
        match self {
            Self::Sent(_) => Some(Outcome::Sent),
            Self::Gone => Some(Outcome::Gone),
            Self::Unknown | Self::NotSaved | Self::Refused(_) => None,
        }
    }
}

/// Like `send`, with separate outcomes for filing and an interrupted submission. A send
/// whose answer never came (or that a crash cut short) is never tried again: it leaves the
/// schedule as `Unknown`, its draft kept, for the app to tell the user to check Sent.
pub fn send_with_report(
    store: &Store,
    client: &mail::Client,
    draft_id: &str,
) -> Option<SendReport> {
    send_once(store, draft_id, true, || {
        submit_saved(store, client, draft_id)
    })
}

/// `once`: never submit a second time after an unclear answer (`send_with_report`).
/// Without it, such a send is tried again on a later check, as `send` always did.
fn send_once(
    store: &Store,
    draft_id: &str,
    once: bool,
    submit: impl FnOnce() -> anyhow::Result<mail::SentCopy>,
) -> Option<SendReport> {
    let name = claim_name(draft_id);
    let _claim = store.claim(&name)?;
    let Some(item) = list(store)
        .into_iter()
        .find(|item| item.draft_id == draft_id)
    else {
        // Done with already: what is left of it goes.
        store.remove(&name);
        return None;
    };
    match submit_held(store, &item, once, submit) {
        Ok(report) => Some(report),
        Err(Unsent::NotSaved) => Some(SendReport::NotSaved),
        Err(Unsent::Failed(error)) => {
            let waits = outbox::failed(&error) == outbox::Failed::Offline
                || error.is::<mail::RateLimited>()
                || error.is::<mail::SignedOut>();
            (once && !waits).then(|| SendReport::Refused(format!("{error:#}")))
        }
    }
}

/// Why a message was not sent (`submit_held`): it is still on the list, as it was.
enum Unsent {
    /// What is needed to send it only once could not be saved.
    NotSaved,
    Failed(anyhow::Error),
}

/// `send_once` for a message whose claim is held.
fn submit_held(
    store: &Store,
    item: &Scheduled,
    once: bool,
    submit: impl FnOnce() -> anyhow::Result<mail::SentCopy>,
) -> Result<SendReport, Unsent> {
    let name = claim_name(&item.draft_id);
    // A crash between submission and list removal must not schedule a second submission.
    let outcome = match store.has_record(&name) {
        Ok(true) if once => SendReport::Unknown,
        Err(_) if once => return Err(Unsent::NotSaved),
        _ => {
            if once && store.checkpoint(&name, &item.at_ms).is_err() {
                store.remove(&name);
                return Err(Unsent::NotSaved);
            }
            match submit() {
                Ok(copy) => SendReport::Sent(copy),
                Err(error) if once && error.is::<mail::MayHaveArrived>() => SendReport::Unknown,
                Err(error) if mail::is_gone(&error) => SendReport::Gone,
                Err(error) => {
                    store.remove(&name);
                    return Err(Unsent::Failed(error));
                }
            }
        }
    };
    if remove(store, &item.draft_id).is_ok() {
        store.remove(&name);
    } else {
        eprintln!("nimbra: could not save the send-later list");
    }
    Ok(outcome)
}

/// The times Send later offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Later {
    /// An hour from now, on the minute.
    InAnHour,
    /// 18:00 today, before 17:00.
    ThisEvening,
    /// 8:00 tomorrow.
    TomorrowMorning,
    /// 8:00 next Monday, unless that is tomorrow.
    MondayMorning,
}

/// The times Send later offers from `now`, in order.
pub fn later_times(
    now: chrono::DateTime<chrono::Local>,
) -> Vec<(Later, chrono::DateTime<chrono::Local>)> {
    use chrono::{Datelike, Duration as Days, Local, TimeZone, Timelike, Weekday};
    let at = |date: chrono::NaiveDate, hour: u32| {
        Local
            .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap_or_default())
            .single()
    };
    let mut choices = Vec::new();
    choices.push((
        Later::InAnHour,
        (now + Days::hours(1)).with_second(0).unwrap_or(now),
    ));
    if now.hour() < 17
        && let Some(when) = at(now.date_naive(), 18)
    {
        choices.push((Later::ThisEvening, when));
    }
    let tomorrow = now.date_naive() + Days::days(1);
    if let Some(when) = at(tomorrow, 8) {
        choices.push((Later::TomorrowMorning, when));
    }
    let mut monday = now.date_naive() + Days::days(1);
    while monday.weekday() != Weekday::Mon {
        monday += Days::days(1);
    }
    if monday != tomorrow
        && let Some(when) = at(monday, 8)
    {
        choices.push((Later::MondayMorning, when));
    }
    choices
}

/// When the next one is due, if any: when to look again.
pub fn next_due(store: &Store) -> Option<i64> {
    list(store).iter().map(|item| item.at_ms).min()
}

fn claim_name(draft_id: &str) -> String {
    record_name("due", draft_id)
}

/// The Bcc recipients of a scheduled message already sent theirs (`submit_saved`).
fn apart_name(draft_id: &str) -> String {
    record_name("apart", draft_id)
}

/// Whom a scheduled message goes to (`Audience`).
fn audience_name(draft_id: &str) -> String {
    record_name("goes", draft_id)
}

fn record_name(kind: &str, draft_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(draft_id.as_bytes());
    let id: String = hash[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("{kind}-{id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued() -> Store {
        let store = Store::temp();
        add(
            &store,
            Scheduled {
                draft_id: "draft".into(),
                at_ms: 10,
                subject: String::new(),
                account: None,
            },
        )
        .unwrap();
        store
    }

    fn any(_: Option<&str>) -> bool {
        true
    }

    fn entries(store: &Store) -> Vec<(String, i64, String)> {
        list(store)
            .into_iter()
            .map(|item| (item.draft_id, item.at_ms, item.subject))
            .collect()
    }

    #[test]
    fn a_held_message_is_sent_by_nobody_else_and_follows_its_draft() {
        let store = Arc::new(queued());
        assert!(hold(&store, "other", any).unwrap().is_none());
        // Another account's draft with the same id is not it.
        assert!(hold(&store, "draft", |a| a.is_some()).unwrap().is_none());

        store.checkpoint(&apart_name("draft"), &["a@x"]).unwrap();
        let held = hold(&store, "draft", any).unwrap().unwrap();
        let sent = || panic!("sent while its draft was being saved");
        assert_eq!(send_once(&store, "draft", true, sent), None);
        let refused = hold(&store, "draft", any).err().unwrap();
        assert!(refused.is::<BeingSent>());

        let now = Scheduled {
            draft_id: "draft-2".into(),
            subject: "Edited".into(),
            ..held.item().clone()
        };
        assert!(held.replace(now, false, None).unwrap().is_some());
        assert_eq!(entries(&store), [("draft-2".into(), 10, "Edited".into())]);
        // Who was sent theirs already is not sent another.
        let apart: Vec<String> = store.load(&apart_name("draft-2")).unwrap();
        assert_eq!(apart, ["a@x"]);
        assert!(!store.has_record(&apart_name("draft")).unwrap());
        assert_eq!(send_once(&store, "draft", true, || panic!("old id")), None);
        // Free again.
        assert!(hold(&store, "draft-2", any).unwrap().is_some());
    }

    #[test]
    fn who_was_sent_it_already_stays_with_the_draft_off_the_list() {
        let store = Arc::new(queued());
        let carl = ["carl@example.com".to_string()];
        keep_served(&store, "draft", &carl).unwrap();
        let held = hold(&store, "draft", any).unwrap().unwrap();
        assert_eq!(held.served(), carl);
        let released = held.release().unwrap();
        assert_eq!(served(&store, "draft"), carl);
        follow_served(&store, "draft", "draft-2");
        assert!(served(&store, "draft").is_empty());
        assert_eq!(served(&store, "draft-2"), carl);
        released.put_back(&carl).unwrap();
        assert_eq!(served(&store, "draft"), carl);
        remove(&store, "draft").unwrap();
        assert!(served(&store, "draft").is_empty());

        let mail = |to: &str, bcc: &str| mail::Outgoing {
            to: to.into(),
            bcc: bcc.into(),
            ..mail::Outgoing::default()
        };
        let left = |to, bcc| without_served(mail(to, bcc), &carl).bcc;
        assert_eq!(
            left("a@x.example", "Carl <CARL@example.com>, d@x.example"),
            "d@x.example"
        );
        // Only those already sent it are skipped, whoever else is new.
        assert_eq!(
            left("a@x.example", "New <n@x.example>"),
            "New <n@x.example>"
        );
        assert_eq!(left("", "carl@example.com"), "carl@example.com");
    }

    #[test]
    fn whom_a_message_goes_to_is_kept_moved_and_removed_with_its_entry() {
        let to = |to: &str, encrypt| {
            let outgoing = mail::Outgoing {
                to: to.into(),
                protection: crate::protection::Protection {
                    encrypt,
                    ..Default::default()
                },
                ..mail::Outgoing::default()
            };
            Audience::of(&outgoing).unwrap()
        };
        let ana = to("ana@example.com", false);
        assert!(ana == to("Ana <ANA@example.com>", false));
        assert!(ana != to("ana@example.com", true) && ana != to("ben@example.com", false));
        // Only adding people keeps it.
        let both = to("ben@example.com, ana@example.com", false);
        assert!(ana.is_kept_by(&ana) && ana.is_kept_by(&both) && !both.is_kept_by(&ana));
        assert!(!ana.is_kept_by(&to("ana@example.com", true)));
        let hidden = mail::Outgoing {
            to: "ben@example.com".into(),
            bcc: "ana@example.com".into(),
            ..mail::Outgoing::default()
        };
        assert!(!both.is_kept_by(&Audience::of(&hidden).unwrap()));
        let store = Arc::new(queued());
        let kept = |id: &str| hold(&store, id, any).unwrap().unwrap().audience();
        assert!(kept("draft").is_none());
        let item = list(&store).remove(0);
        add_for(&store, item.clone(), Some(&ana)).unwrap();
        assert!(kept("draft") == Some(ana.clone()));
        let moved = Scheduled {
            draft_id: "draft-2".into(),
            ..item.clone()
        };
        let held = hold(&store, "draft", any).unwrap().unwrap();
        held.replace(moved.clone(), false, None).unwrap();
        assert!(kept("draft-2") == Some(ana.clone()));
        assert!(!store.has_record(&audience_name("draft")).unwrap());
        // Clearing the kept mail leaves it with the list.
        store.clear_mail_soon();
        assert!(kept("draft-2") == Some(ana.clone()));
        // Taken off and put back, and scheduled anew by who does not say.
        let held = hold(&store, "draft-2", any).unwrap().unwrap();
        let released = held.release().unwrap();
        assert!(!store.has_record(&audience_name("draft-2")).unwrap());
        released.put_back(&[]).unwrap();
        assert!(kept("draft-2") == Some(ana.clone()));
        add(&store, moved).unwrap();
        assert!(kept("draft-2").is_none());
        // Cancelled while its draft is saved, nothing of it stays.
        let held = hold(&store, "draft-2", any).unwrap().unwrap();
        remove(&store, "draft-2").unwrap();
        held.replace(item, false, Some(&ana)).unwrap();
        assert!(!store.has_record(&audience_name("draft")).unwrap());
    }

    #[test]
    fn a_message_set_aside_is_off_the_list_until_it_is_put_back() {
        let store = Arc::new(queued());
        let carl = ["carl@example.com".to_string()];
        keep_served(&store, "draft", &carl).unwrap();
        let aside = || {
            let mut held = hold(&store, "draft", any).unwrap().unwrap();
            held.set_aside().unwrap();
            assert!(list(&store).is_empty());
            // Being saved, not gone.
            assert!(hold(&store, "draft", any).is_err_and(|e| e.is::<BeingSent>()));
            held
        };
        let held = aside();
        let now = held.item().clone();
        held.replace(now.clone(), false, None).unwrap();
        assert_eq!(list(&store), std::slice::from_ref(&now));
        assert_eq!(served(&store, "draft"), carl);
        // It could not be put back: off the list, and nothing holds it.
        let held = aside();
        store.full.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(held.replace(now.clone(), false, None).is_err());
        store.full.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(list(&store).is_empty());
        assert!(hold(&store, "draft", any).unwrap().is_none());
        assert_eq!(served(&store, "draft"), carl);
        // The app ended in between.
        add(&store, now).unwrap();
        drop(aside());
        assert!(list(&store).is_empty());
        assert!(hold(&store, "draft", any).unwrap().is_none());
        assert_eq!(served(&store, "draft"), carl);
    }

    #[test]
    fn a_draft_saved_after_an_interrupted_send_is_not_sent_again() {
        let store = Arc::new(queued());
        store.checkpoint(&claim_name("draft"), &10).unwrap();
        let held = hold(&store, "draft", any).unwrap().unwrap();
        let now = Scheduled {
            draft_id: "draft-2".into(),
            ..held.item().clone()
        };
        held.replace(now, false, None).unwrap();
        assert_eq!(
            send_once(&store, "draft-2", true, || panic!("duplicate")),
            Some(SendReport::Unknown)
        );
        assert!(list(&store).is_empty());
    }

    #[test]
    fn a_message_cancelled_while_its_draft_is_saved_stays_cancelled() {
        let store = Arc::new(queued());
        let held = hold(&store, "draft", any).unwrap().unwrap();
        let now = Scheduled {
            draft_id: "draft-2".into(),
            ..held.item().clone()
        };
        remove(&store, "draft").unwrap();
        assert!(held.replace(now, false, None).unwrap().is_none());
        assert!(list(&store).is_empty());
    }

    #[test]
    fn a_held_message_the_server_refuses_keeps_its_time() {
        use crate::mail::Provider;
        use std::sync::atomic::Ordering;
        let fake = crate::testing::Fake::new("me@example.org");
        let saved = fake.save_draft(None, &mail::Outgoing::default()).unwrap();
        let store = Arc::new(Store::temp());
        let item = Scheduled {
            draft_id: saved.id.clone(),
            at_ms: i64::MAX,
            subject: String::new(),
            account: None,
        };
        add(&store, item).unwrap();
        let held = || hold(&store, &saved.id, any).unwrap().unwrap();
        fake.offline.store(true, Ordering::SeqCst);
        assert!(held().send(&*fake).unwrap_err().is::<mail::Offline>());
        assert_eq!(list(&store)[0].at_ms, i64::MAX);
        fake.offline.store(false, Ordering::SeqCst);
        // Its answer lost, it leaves the list and is never sent again.
        fake.send_answer_lost.store(true, Ordering::SeqCst);
        assert_eq!(held().send(&*fake).unwrap(), SendReport::Unknown);
        assert!(hold(&store, &saved.id, any).unwrap().is_none());
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn only_sent_or_gone_drafts_are_reported_as_completed_to_legacy_callers() {
        assert_eq!(SendReport::NotSaved.completed(), None);
        assert_eq!(SendReport::Unknown.completed(), None);
        assert_eq!(SendReport::Gone.completed(), Some(Outcome::Gone));
        assert_eq!(
            SendReport::Sent(mail::SentCopy::SavedLocally).completed(),
            Some(Outcome::Sent)
        );
    }

    #[test]
    fn an_unclear_answer_is_tried_again_by_send_as_before() {
        let store = queued();
        let unclear = || Err(anyhow::anyhow!(mail::Offline).context(mail::MayHaveArrived));
        assert_eq!(send_once(&store, "draft", false, unclear), None);
        assert_eq!(list(&store).len(), 1);
        // Nor does what `send_with_report` noted of an earlier try stop `send`.
        let fake = crate::testing::Fake::new("me@example.org");
        let draft = {
            use crate::mail::Provider;
            fake.save_draft(None, &mail::Outgoing::default())
                .unwrap()
                .id
        };
        let store = {
            let store = Store::temp();
            add(
                &store,
                Scheduled {
                    draft_id: draft.clone(),
                    at_ms: 10,
                    subject: String::new(),
                    account: None,
                },
            )
            .unwrap();
            store.checkpoint(&claim_name(&draft), &10).unwrap();
            store
        };
        assert_eq!(send(&store, &*fake, &draft), Some(Outcome::Sent));
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
        assert!(list(&store).is_empty());
        assert!(!store.has_record(&claim_name(&draft)).unwrap());
    }

    #[test]
    fn a_scheduled_smime_message_sends_each_bcc_recipient_theirs_once() {
        use crate::mail::Provider;
        for name in ["ana", "carl", "dan"] {
            crate::smime::tests::correspondent(&format!("{name}-later@example.com"));
        }
        let fake = crate::testing::Fake::new("me@example.org");
        let outgoing = mail::Outgoing {
            to: "ana-later@example.com".into(),
            bcc: "carl-later@example.com, dan-later@example.com".into(),
            protection: crate::protection::Protection {
                encrypt: true,
                ..Default::default()
            },
            ..mail::Outgoing::default()
        };
        let draft = fake.save_draft(None, &outgoing).unwrap().id;
        let store = Store::temp();
        let item = Scheduled {
            draft_id: draft.clone(),
            at_ms: 10,
            subject: String::new(),
            account: None,
        };
        add(&store, item).unwrap();
        // Carl was sent his on an earlier check, which then failed.
        store
            .checkpoint(&apart_name(&draft), &["carl-later@example.com"])
            .unwrap();
        assert_eq!(
            send_with_report(&store, &*fake, &draft),
            Some(SendReport::Sent(mail::SentCopy::ProviderManaged))
        );
        let sent = fake.sent.lock().unwrap();
        let to: Vec<_> = sent.iter().map(|m| [&*m.to, &*m.bcc]).collect();
        assert_eq!(
            to,
            [["", "dan-later@example.com"], ["ana-later@example.com", ""]]
        );
        assert!(list(&store).is_empty());
        assert!(!store.has_record(&apart_name(&draft)).unwrap());
        assert!(fake.drafts.lock().unwrap().is_empty());
    }

    #[test]
    fn lost_smtp_reply_is_never_retried_even_if_the_connection_went_offline() {
        let store = queued();
        let outcome = send_once(&store, "draft", true, || {
            Err(anyhow::anyhow!(mail::Offline).context(mail::MayHaveArrived))
        });
        assert_eq!(outcome, Some(SendReport::Unknown));
        assert_eq!(
            send_once(&store, "draft", true, || panic!("duplicate")),
            None
        );
    }

    #[test]
    fn a_refused_message_stays_on_the_list_and_says_why() {
        let store = queued();
        let refused = || Err(anyhow::anyhow!("550 no such mailbox"));
        let said = SendReport::Refused("550 no such mailbox".into());
        assert_eq!(send_once(&store, "draft", true, refused), Some(said));
        // Offline is no refusal, and `send` says nothing of one, as before.
        let offline = || Err(anyhow::anyhow!(mail::Offline));
        assert_eq!(send_once(&store, "draft", true, offline), None);
        assert_eq!(send_once(&store, "draft", false, refused), None);
        assert_eq!(list(&store).len(), 1);
    }

    #[test]
    fn a_background_account_reports_the_copy_instead_of_silently_discarding_it() {
        use crate::mail::Provider;
        use std::sync::atomic::Ordering;
        let fake = crate::testing::Fake::new("me@example.org");
        fake.sent_copy_missing.store(true, Ordering::SeqCst);
        let draft = fake.save_draft(None, &mail::Outgoing::default()).unwrap();
        let store = Store::temp();
        add(
            &store,
            Scheduled {
                draft_id: draft.id,
                at_ms: 10,
                subject: String::new(),
                account: None,
            },
        )
        .unwrap();
        let client: std::sync::Arc<mail::Client> = fake.clone();
        let connected = std::collections::HashMap::from([("away".to_string(), client)]);
        let mut outcomes = Vec::new();
        for _ in 0..2 {
            crate::snooze::carry_out_due_with_report(
                "away",
                &store,
                &connected,
                || (),
                |outcome| outcomes.push(outcome),
            );
        }
        assert_eq!(outcomes, [SendReport::Sent(mail::SentCopy::SavedLocally)]);
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_draft_no_longer_scheduled_leaves_nothing_behind() {
        let store = Store::temp();
        let name = claim_name("draft");
        store.checkpoint(&name, &10).unwrap();
        assert_eq!(
            send_once(&store, "draft", true, || panic!("not scheduled")),
            None
        );
        assert!(!store.has_record(&name).unwrap());
    }

    #[test]
    fn interrupted_submission_is_taken_off_the_schedule() {
        let store = queued();
        store.checkpoint(&claim_name("draft"), &10).unwrap();
        assert_eq!(
            send_once(&store, "draft", true, || panic!("duplicate")),
            Some(SendReport::Unknown)
        );
        assert!(list(&store).is_empty());
    }

    #[test]
    fn offline_before_submission_waits_and_preserves_the_filing_result() {
        let store = queued();
        assert_eq!(
            send_once(&store, "draft", true, || Err(mail::Offline.into())),
            None
        );
        let copy = mail::SentCopy::SavedLocally;
        assert_eq!(
            send_once(&store, "draft", true, || Ok(copy)),
            Some(SendReport::Sent(copy))
        );
        assert_eq!(
            send_once(&store, "draft", true, || panic!("duplicate")),
            None
        );
    }
}
