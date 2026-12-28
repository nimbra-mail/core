//! The background fill: older mail kept page by page, newest to oldest, through the
//! account's All Mail, so search and scrolling find it on the device; then the messages of
//! every thread kept, a few at a time, newest first, so each opens at once, offline too,
//! and search finds the words in them. Resumable (where it is, is All Mail's edge and the
//! threads without their messages in the store), bounded (a page or a few threads, then a
//! pause; longer pauses when the server says to slow down) and stopped at the window the
//! user chose. The app decides when it runs (`Backfill::start`, or `backfill_step` step by
//! step).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::filling::Keeping;
use super::network::{Extended, extend, put_rows_right};
use super::{
    MailStore, Read, WITH_CONTENTS, all_mail_of, locked, mailboxes, note_done, overlap, rows_of,
};
use crate::listing::Row;
use crate::mail::{self, View};

/// How long mail is kept on the device: the setting "Keep mail on this Mac for". It
/// bounds what the store keeps (a thread whose latest message is older goes, drafts
/// aside), how far back the background fill goes, and so how much room the mail takes.
/// Kept in the store (`MailStore::window`, `set_window`).
///
/// A name it does not know (a newer version's choice) reads as the default, so a settings
/// file, a backup or a store written by a newer version still opens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize)]
pub enum Window {
    OneWeek,
    OneMonth,
    ThreeMonths,
    SixMonths,
    #[default]
    OneYear,
    TwoYears,
    FiveYears,
    Everything,
}

impl Window {
    /// Every choice, shortest first, for the Settings row.
    pub const ALL: [Window; 8] = [
        Window::OneWeek,
        Window::OneMonth,
        Window::ThreeMonths,
        Window::SixMonths,
        Window::OneYear,
        Window::TwoYears,
        Window::FiveYears,
        Window::Everything,
    ];

    /// How many days it keeps, `None` for everything.
    pub fn days(self) -> Option<i64> {
        Some(match self {
            Window::OneWeek => 7,
            Window::OneMonth => 30,
            Window::ThreeMonths => 91,
            Window::SixMonths => 182,
            Window::OneYear => 365,
            Window::TwoYears => 730,
            Window::FiveYears => 1826,
            Window::Everything => return None,
        })
    }

    /// The oldest time it keeps, `None` for everything: the start (UTC) of the day that
    /// many days back, so it moves once a day, not with every check. A cutoff that moved
    /// with the clock had the prune (`MailStore::prune`) set every mailbox's edge again on
    /// each sync, and forget where the server's page past the window starts.
    pub fn cutoff_ms(self, now_ms: i64) -> Option<i64> {
        const DAY_MS: i64 = 24 * 60 * 60 * 1000;
        self.days()
            .map(|days| (now_ms - days * DAY_MS).div_euclid(DAY_MS) * DAY_MS)
    }
}

impl<'de> Deserialize<'de> for Window {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        // The derived `Debug` and `Serialize` both write the variant's name.
        Ok(Window::ALL
            .into_iter()
            .find(|window| format!("{window:?}") == name)
            .unwrap_or_default())
    }
}

/// How fast the fill goes.
#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// Between two pages, at least. Gmail's own pace is its rate limit's (`quota.rs`):
    /// the fill's requests go in the background, so they wait for units and give way to
    /// everything else. This only spaces out providers without one (IMAP).
    pub pause: Duration,
    /// The longest wait after the server said to slow down, or a failure.
    pub longest_wait: Duration,
    /// The most bytes of messages (`Provider::downloaded`) the fill downloads in any 24
    /// hours, for a server that holds an account back for hours past a daily limit (Gmail
    /// over IMAP: about 2,500 MB). Past it, the fill waits until that much of the day has
    /// gone by. `None`: no budget.
    pub daily_bytes: Option<u64>,
}

impl Pace {
    /// A page a second at least, waits up to ten minutes, no daily budget.
    pub const DEFAULT: Pace = Pace {
        pause: Duration::from_secs(1),
        longest_wait: Duration::from_secs(10 * 60),
        daily_bytes: None,
    };
}

impl Default for Pace {
    fn default() -> Self {
        Pace::DEFAULT
    }
}

/// Hours the daily budget looks back over.
const DAY_HOURS: u64 = 24;

/// Hours since 1970, and seconds, at `now`.
fn hour_of(now: SystemTime) -> (u64, u64) {
    let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    (secs / 3600, secs)
}

/// How long the fill waits before its next step, with `limit` bytes a day and `by_hour`
/// downloaded (`MailStore::fill_bytes`): `None` while there is room. Room comes back as
/// the oldest hours drop out of the last 24.
fn budget_wait(by_hour: &[(u64, u64)], limit: u64, now: SystemTime) -> Option<Duration> {
    let (hour, secs) = hour_of(now);
    let mut recent: Vec<(u64, u64)> = by_hour
        .iter()
        .copied()
        .filter(|(h, _)| h + DAY_HOURS > hour)
        .collect();
    let mut used: u64 = recent.iter().map(|(_, bytes)| bytes).sum();
    if used < limit {
        return None;
    }
    recent.sort_unstable();
    let mut free_at = hour + DAY_HOURS;
    for (h, bytes) in recent {
        used -= bytes;
        if used < limit {
            free_at = h + DAY_HOURS;
            break;
        }
    }
    Some(Duration::from_secs(
        (free_at * 3600).saturating_sub(secs).max(60),
    ))
}

/// `by_hour` with `bytes` more at `now`, and the hours past the last 24 gone.
fn add_bytes(by_hour: &mut Vec<(u64, u64)>, bytes: u64, now: SystemTime) {
    let (hour, _) = hour_of(now);
    by_hour.retain(|(h, _)| h + DAY_HOURS > hour);
    match by_hour.iter_mut().find(|(h, _)| *h == hour) {
        Some((_, kept)) => *kept += bytes,
        None => by_hour.push((hour, bytes)),
    }
}

/// What one step of the fill did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// A page was kept; there is more within the window.
    More,
    /// It has reached the window (or the account's oldest mail).
    Done,
}

/// How far the fill is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Progress {
    /// Threads kept of All Mail.
    pub threads: u64,
    /// The oldest date All Mail is kept back to, without a gap.
    pub oldest_ms: Option<i64>,
    /// All Mail's rows are kept back to the window or the account's oldest mail.
    pub listed: bool,
    /// So are its messages' rows, one each (`super::stored_messages_name`), when they are
    /// kept for the lists of messages one by one (`network::keep_messages_all_mail`): every
    /// such list then opens from the store. True when they are not (no list of messages
    /// kept, or a provider whose messages each cost a request).
    pub messages_listed: bool,
    /// Rows of All Mail's messages one by one listed so far (`messages_listed`), 0 when
    /// they are not kept.
    pub messages: u64,
    /// Threads kept with their messages, and without them yet.
    pub with_messages: u64,
    pub without_messages: u64,
    /// Both: every thread back to the window is kept with its messages.
    pub done: bool,
    /// A job is running (`Backfill`), and paused.
    pub running: bool,
    pub paused: bool,
    /// Why the last step failed, when it did; `None` once one goes through.
    pub stalled: Option<Stalled>,
    /// When it tries again after that failure; `None` when it has stopped (signed out).
    pub retry_at: Option<SystemTime>,
    /// When the step under way started; `None` between steps.
    pub step_since: Option<Instant>,
}

/// Why a step of the fill failed, for the app to say. Never what the server said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stalled {
    Offline,
    SignedOut,
    /// The server asked to slow down (Gmail's rate limit, or a 429).
    SlowDown,
    /// Anything else: the server did not answer, or answered with an error.
    NoAnswer,
    /// The day's download budget is used (`Pace::daily_bytes`).
    DailyLimit,
}

impl Stalled {
    /// Why `error` failed a step; `None` when it was only the account's other requests
    /// keeping its request slots taken (`mail::Busy`): no failure to show.
    fn of(error: &anyhow::Error) -> Option<Stalled> {
        Some(if error.is::<mail::Offline>() {
            Stalled::Offline
        } else if error.is::<mail::SignedOut>() {
            Stalled::SignedOut
        } else if rate_limited(error) {
            Stalled::SlowDown
        } else if error.is::<mail::Busy>() {
            return None;
        } else {
            Stalled::NoAnswer
        })
    }

    /// Worth ending its wait for (`Backfill::wake`): the network or the server may be back.
    /// A rate limit's backoff and the day's budget are waited out.
    fn wakes(self) -> bool {
        matches!(self, Stalled::Offline | Stalled::NoAnswer)
    }

    /// In a few words, for the log.
    fn words(self) -> &'static str {
        match self {
            Stalled::Offline => "offline",
            Stalled::SignedOut => "signed out",
            Stalled::SlowDown => "the server asked to slow down",
            Stalled::NoAnswer => "the server did not answer",
            Stalled::DailyLimit => "the day's download budget is used",
        }
    }
}

impl Progress {
    /// Every row there is to list is listed.
    pub(super) fn rows_listed(&self) -> bool {
        self.listed && self.messages_listed
    }

    /// What the fill is at, in a few words for the log; `None` once done.
    pub fn stage(&self) -> Option<&'static str> {
        if self.done {
            None
        } else if !self.listed {
            Some("listing conversations")
        } else if !self.messages_listed {
            Some("listing messages")
        } else {
            Some("downloading messages")
        }
    }
}

/// How many threads kept before their messages settled whether they have files are settled
/// a step (`MailStore::settle_attachments`): from the disk alone, no network.
const SETTLE_A_STEP: usize = 2_000;

/// How often what is kept is counted again while the fill goes (`Teller`), at most: it reads
/// every row's index entry. Apps look as often.
const COUNT_EVERY: Duration = Duration::from_secs(2);

/// The faster fill (`Backfill::start_eager`): its first wait after a failure or a step that
/// kept nothing, twice as long each time.
const RETRY_FLOOR: Duration = Duration::from_secs(1);
/// The longest wait between steps the server fails without a reason of the account's.
const REFUSED_WAIT: Duration = Duration::from_secs(60);
/// How often the fill tries to put its rows right (`all_right`) before it ends without.
pub(super) const RIGHT_TRIES: usize = 5;
/// How often in a run the threads of a folder numbered anew meanwhile are asked for again:
/// a server that does so all the time never keeps the fill going.
pub(super) const RENUMBERED_ROUNDS: usize = 2;

/// The threads whose messages could not be had, passed over until the next run; true for
/// those whose folder was numbered anew (`mail::Renumbered`), which may be asked for again
/// before this one ends.
pub(super) type Passed = HashMap<String, bool>;
/// How long it goes at the usual pace, step by step, after the server slowed it down, went
/// away or did not answer.
const QUIET_FOR: Duration = Duration::from_secs(10 * 60);
/// The least wait once the server asked to slow down, where no quota spaces the requests.
const SLOW_DOWN_WAIT: Duration = Duration::from_secs(5);

/// A step that takes this long is said in the log, with what it was at.
pub(super) const SLOW_STEP: Duration = Duration::from_secs(60);
/// The messages kept in one write, in bytes, once past it: a larger one would hold up what
/// waits for the database.
const KEPT_AT_ONCE: usize = 1024 * 1024;

/// One step of the fill: the page of All Mail past what the store has, kept, back to the
/// store's window; once there, the same of All Mail's messages one by one when they are
/// kept (`Progress::messages_listed`); then the messages of the newest few threads
/// kept without them.
/// A thread whose messages cannot be had (gone from the server) is passed over in this
/// step; `Done` too when none of the step's could be had. Blocking (network).
/// Its requests go in the background (`quota::background`): they wait for what Gmail's
/// rate limit leaves, and never before a request someone is waiting for.
pub fn backfill_step(client: &mail::Client, db: &MailStore) -> Result<Step> {
    let did = crate::quota::background(|| step(client, db, &mut Passed::new()))?;
    if did.all_passed {
        // The next call would ask for the same again. What is kept is settled all the same.
        return settle(db);
    }
    Ok(did.step)
}

/// What a step of the fill did.
#[derive(Clone, Copy, Debug)]
pub(super) struct Did {
    pub(super) step: Step,
    /// Something was kept, or a list went on: another step has other work.
    pub(super) moved: bool,
    /// Every thread asked for was passed over.
    all_passed: bool,
    /// Some were because the server failed them, not because they are gone.
    refused: bool,
}

impl Did {
    pub(super) fn of(step: Step) -> Did {
        Did {
            step,
            moved: true,
            all_passed: false,
            refused: false,
        }
    }

    /// Messages were kept.
    pub(super) fn kept() -> Did {
        Did::of(Step::More)
    }

    /// Nothing was, though more may be wanted.
    pub(super) fn nothing(refused: bool) -> Did {
        Did {
            moved: false,
            refused,
            ..Did::kept()
        }
    }
}

/// `backfill_step`, in the calling thread's context (`quota::background`). Threads in
/// `passed` are passed over; one whose messages cannot be had joins them.
fn step(client: &mail::Client, db: &MailStore, passed: &mut Passed) -> Result<Did> {
    let now = db.fill_listed()?;
    if now.listed && now.messages_listed {
        return keep_messages(client, db, passed);
    }
    note_done(client, db)?;
    // The conversations first, then the messages.
    let name = all_mail_of(now.listed);
    let size = client.fill_page().clamp(1, 500);
    let before = db.read(mailboxes)?;
    Ok(
        match extend(client, db, &name, View::AllMail, None, size, None)? {
            Extended::More => Did {
                moved: db.read(mailboxes)? != before,
                ..Did::kept()
            },
            // What is left next, if anything: the messages' list, or the threads' messages.
            Extended::End | Extended::AtWindow(_) => Did::of(if progress(db)?.done {
                Step::Done
            } else {
                Step::More
            }),
        },
    )
}

/// The fill's last part, from what is kept: whether each thread has files
/// (`settle_attachments`), and the indexes of their files (`settle_files`) and of the lists
/// they come from (`settle_lists`). Blocking (disk).
pub(super) fn settle(db: &MailStore) -> Result<Step> {
    let settled = db.settle_attachments(SETTLE_A_STEP)?
        + db.settle_files(SETTLE_A_STEP)?
        + db.settle_lists(SETTLE_A_STEP)?;
    Ok(match settled {
        0 => Step::Done,
        _ => Step::More,
    })
}

/// Fetches and keeps the messages of the newest threads kept without them, as many as the
/// provider fetches in a step (`Provider::fill_threads`), those in `passed` aside. A
/// thread that changed while its messages were on their way is left for a later step; one
/// whose messages cannot be had joins `passed`. Once none is left, what is kept is settled,
/// then `Done`.
fn keep_messages(client: &mail::Client, db: &MailStore, passed: &mut Passed) -> Result<Did> {
    let step = client.fill_threads().max(1);
    let mut wanted = db.wanted(passed.len() + step)?;
    wanted.retain(|id| !passed.contains_key(id));
    wanted.truncate(step);
    if wanted.is_empty() {
        return Ok(Did::of(settle(db)?));
    }
    note_done(client, db)?;
    crate::quota::go_on()?;
    // As listed now: each kept only if still so once its messages are here.
    let before = db.threads(&wanted)?;
    let kept = keep_fetched(db, &wanted, before, client.threads(&wanted))?;
    let all_passed = kept.passed.len() == wanted.len();
    passed.extend(kept.passed);
    // The last ones there were: done now, not after another wait.
    if all_passed
        && db
            .wanted(passed.len() + 1)?
            .iter()
            .all(|id| passed.contains_key(id))
    {
        return Ok(Did::of(settle(db)?));
    }
    match kept.error {
        Some(error) => Err(error),
        None if kept.count == 0 => Ok(Did {
            all_passed,
            ..Did::nothing(kept.refused)
        }),
        None => Ok(Did::kept()),
    }
}

/// What came of the messages fetched for a step's threads (`keep_fetched`).
pub(super) struct Kept {
    /// How many threads were kept with them.
    pub(super) count: usize,
    /// The threads whose messages cannot be had, as `Passed` has them.
    pub(super) passed: Vec<(String, bool)>,
    /// The server failed some of `passed`, rather than have them no more.
    pub(super) refused: bool,
    /// Why others were not read, when that is the account's or the connection's
    /// (`waits`): they are asked for again.
    pub(super) error: Option<anyhow::Error>,
}

/// Keeps the messages fetched for threads `ids`, whose rows were `before`: of each thread
/// that came, whatever failed another. Not one whose row changed meanwhile. Written once it
/// returns. Blocking (disk).
pub(super) fn keep_fetched(
    db: &MailStore,
    ids: &[String],
    before: Vec<Option<Row>>,
    fetched: Vec<Result<Vec<mail::Message>>>,
) -> Result<Kept> {
    let mut kept = Kept {
        count: 0,
        passed: Vec::new(),
        refused: false,
        error: None,
    };
    let mut came = Vec::new();
    // Those the provider stopped short of are asked for in a later step.
    for ((id, before), messages) in ids.iter().zip(before).zip(fetched) {
        match messages {
            Ok(messages) if !messages.is_empty() => {
                if let Some(before) = before {
                    came.push((id.clone(), before, messages));
                }
            }
            // Offline, signed out, the rate limit, a pause: to go on later.
            Err(error) if waits(&error) => {
                kept.error.get_or_insert(error);
            }
            // Gone from the server (IMAP answers it with no messages), or a message it
            // cannot read: passed over, never kept as a thread without messages.
            gone => {
                let error = gone.err();
                let renumbered = error.as_ref().is_some_and(|e| e.is::<mail::Renumbered>());
                kept.refused |= error.is_some_and(|e| !renumbered && !mail::is_gone(&e));
                kept.passed.push((id.clone(), renumbered));
            }
        }
    }
    if came.is_empty() {
        return Ok(kept);
    }
    let ids: Vec<String> = came.iter().map(|(id, ..)| id.clone()).collect();
    let rows = db.threads(&ids)?;
    // One batch is written while the next is prepared.
    let mut writing = None;
    let (mut read, mut size) = (Vec::new(), 0);
    let mut place = overlap::work();
    for ((id, before, messages), row) in came.into_iter().zip(rows) {
        let Some(mut row) = row.filter(|row| {
            !row.loaded
                && row.snippet == before.snippet
                && row.message_count == before.message_count
        }) else {
            continue;
        };
        row.fill(messages);
        let messages = Read::of(id, &before, row)?;
        size += messages.size();
        read.push(messages);
        if size >= KEPT_AT_ONCE {
            kept.count += writing.take().map_or(Ok(0), Keeping::wait)?;
            writing = Some(db.keep_read_soon(std::mem::take(&mut read))?);
            size = 0;
            // Another account's turn, when one waits.
            drop(place);
            place = overlap::work();
        }
    }
    kept.count += writing.take().map_or(Ok(0), Keeping::wait)?;
    kept.count += db.keep_read(read)?;
    drop(place);
    Ok(kept)
}

/// The newest threads kept without their messages, `?1` of them.
pub(super) fn wanted_sql() -> String {
    format!(
        "SELECT id FROM threads WHERE rowid NOT IN {WITH_CONTENTS} AND {}
         ORDER BY timestamp_ms DESC LIMIT ?1",
        rows_of(false)
    )
}

/// Whether a failed fetch is the account's or the connection's (try again later, for
/// every thread) rather than the thread's own.
pub(super) fn waits(error: &anyhow::Error) -> bool {
    error.is::<crate::quota::Held>()
        || error.is::<mail::Busy>()
        || error.is::<mail::Offline>()
        || error.is::<mail::SignedOut>()
        || rate_limited(error)
}

/// How far the fill is, from the store (also when no job runs). Blocking (disk).
pub fn progress(db: &MailStore) -> Result<Progress> {
    let now = db.fill_counted()?;
    Ok(Progress {
        threads: now.threads,
        oldest_ms: now.listed.oldest_ms,
        listed: now.listed.listed,
        messages_listed: now.listed.messages_listed,
        messages: now.messages,
        with_messages: now.with_messages,
        without_messages: now.without_messages,
        done: now.done(),
        ..Default::default()
    })
}

pub(super) struct Control {
    pub(super) stop: bool,
    paused: bool,
    /// Ends the wait before the next step (`Backfill::wake`); cleared as each wait starts.
    woken: bool,
    progress: Progress,
}

pub(super) struct Shared {
    pub(super) control: Mutex<Control>,
    wake: Condvar,
    /// Set while paused or stopped: the step under way gives up its place in the rate
    /// limit's queue at once.
    pub(super) hold: Arc<AtomicBool>,
}

/// A fill running on a thread of its own. It stops when told (`stop`) or dropped; where it
/// was is in the store, so a new one goes on from there.
pub struct Backfill {
    shared: Arc<Shared>,
}

impl Backfill {
    /// Starts filling the account's older mail, page by page at `pace`, back to the
    /// store's window.
    pub fn start(client: Arc<mail::Client>, db: Arc<MailStore>, pace: Pace) -> Backfill {
        Self::start_with(client, db, pace, Manner::Paced)
    }

    /// For providers with their own request scheduler. After a successful page,
    /// idle for its elapsed time, capped by the usual pause.
    pub fn start_adaptive(client: Arc<mail::Client>, db: Arc<MailStore>, pace: Pace) -> Backfill {
        Self::start_with(client, db, pace, Manner::Adaptive)
    }

    /// For servers with no limit of their own to keep to (IMAP hosts, but Gmail and
    /// Microsoft): no pause while mail comes, and the next messages are fetched while the
    /// last are written. Once the server slows it down, goes away or does not answer, it
    /// goes on as `start` does, at `pace`, until ten minutes passed without.
    pub fn start_eager(client: Arc<mail::Client>, db: Arc<MailStore>, pace: Pace) -> Backfill {
        Self::start_with(client, db, pace, Manner::Eager)
    }

    fn start_with(
        client: Arc<mail::Client>,
        db: Arc<MailStore>,
        pace: Pace,
        manner: Manner,
    ) -> Backfill {
        let shared = Arc::new(Shared {
            control: Mutex::new(Control {
                stop: false,
                paused: false,
                woken: false,
                progress: Progress {
                    running: true,
                    ..progress(&db).unwrap_or_default()
                },
            }),
            wake: Condvar::new(),
            hold: Arc::new(AtomicBool::new(false)),
        });
        let running = shared.clone();
        let started = std::thread::Builder::new()
            .name("nimbra-backfill".into())
            .spawn(move || run(&*client, &db, pace, &running, manner));
        if started.is_err() {
            locked(&shared.control).progress.running = false;
        }
        Backfill { shared }
    }

    pub fn progress(&self) -> Progress {
        locked(&self.shared.control).progress.clone()
    }

    /// Pauses until `resume`. The page under way gives up what it still waits for of
    /// Gmail's rate limit at once (a request already sent finishes), and is asked again
    /// after `resume`.
    pub fn pause(&self) {
        let mut control = locked(&self.shared.control);
        control.paused = true;
        control.progress.paused = true;
        self.shared.hold.store(true, Ordering::SeqCst);
        self.shared.wake.notify_all();
    }

    pub fn resume(&self) {
        let mut control = locked(&self.shared.control);
        control.paused = false;
        control.progress.paused = false;
        self.shared.hold.store(false, Ordering::SeqCst);
        self.shared.wake.notify_all();
    }

    /// Takes the next step now, not after the wait for the network or for a server that did
    /// not answer (`Stalled::Offline`, `NoAnswer`): it may be back. Never a rate limit's
    /// backoff, the pause between pages or the day's budget. Not while paused.
    pub fn wake(&self) {
        let mut control = locked(&self.shared.control);
        if !control.paused && control.progress.stalled.is_some_and(Stalled::wakes) {
            control.woken = true;
            self.shared.wake.notify_all();
        }
    }

    /// Stops, as `pause` does, for good. Returns at once.
    pub fn stop(&self) {
        locked(&self.shared.control).stop = true;
        self.shared.hold.store(true, Ordering::SeqCst);
        self.shared.wake.notify_all();
    }
}

impl Drop for Backfill {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How a fill goes from one step to the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Manner {
    /// `Pace::pause` between two steps.
    Paced,
    /// `Backfill::start_adaptive`.
    Adaptive,
    /// `Backfill::start_eager`.
    Eager,
}

/// How long the fill waits after each step.
struct Waits {
    manner: Manner,
    pace: Pace,
    /// The wait after the last failure, or step that kept nothing, to grow from.
    last: Duration,
    /// When the server last slowed the fill down, went away or did not answer.
    struck: Option<Instant>,
}

impl Waits {
    fn new(manner: Manner, pace: Pace) -> Waits {
        Waits {
            manner,
            pace,
            last: Duration::ZERO,
            struck: None,
        }
    }

    /// Steps go one over the other, without a pause (`Manner::Eager`, no trouble lately).
    fn eager(&self, now: Instant) -> bool {
        let quiet = |at: Instant| now.saturating_duration_since(at) >= QUIET_FOR;
        self.manner == Manner::Eager && self.struck.is_none_or(quiet)
    }

    /// Twice the last wait, `floor` at first, `most` at most.
    fn grow(&mut self, floor: Duration, most: Duration) -> Duration {
        let most = most.min(self.pace.longest_wait);
        self.last = (self.last * 2).max(floor).min(most);
        self.last
    }

    /// After a step that went through and took `elapsed`.
    fn after(&mut self, did: Did, elapsed: Duration, now: Instant) -> Duration {
        let pause = page_pause(self.pace, self.manner == Manner::Adaptive, elapsed);
        if !self.eager(now) {
            self.last = Duration::ZERO;
            return pause;
        }
        if did.moved {
            self.last = Duration::ZERO;
            return Duration::ZERO;
        }
        if !did.refused {
            self.last = Duration::ZERO;
        }
        self.grow(RETRY_FLOOR, REFUSED_WAIT)
    }

    /// After a step that failed as `stalled` says (`Stalled::of`).
    fn after_failure(&mut self, stalled: Option<Stalled>, now: Instant) -> Duration {
        let floor = match self.manner {
            Manner::Eager => RETRY_FLOOR,
            _ => self.pace.pause * 2,
        };
        // Busy with the account's own requests is not the server's trouble.
        if stalled.is_some() {
            self.struck = Some(now);
        }
        let floor = match stalled {
            Some(Stalled::SlowDown) if self.manner != Manner::Paced => floor.max(SLOW_DOWN_WAIT),
            _ => floor,
        };
        self.grow(floor, self.pace.longest_wait)
    }
}

/// The pause after a page that came: adaptive, as long as the page took (at least 150 ms,
/// at most `pace.pause`), so a fast server fills sooner and a slow one is given room.
fn page_pause(pace: Pace, adaptive: bool, elapsed: Duration) -> Duration {
    if adaptive {
        elapsed.max(Duration::from_millis(150)).min(pace.pause)
    } else {
        pace.pause
    }
}

/// The day's download budget (`Pace::daily_bytes`), counted in one place whatever number of
/// steps are under way.
pub(super) struct Budget {
    limit: Option<u64>,
    /// `Provider::downloaded` as last counted.
    counted: u64,
}

impl Budget {
    /// How long until there is room again; `None` while there is.
    fn wait(&self, db: &MailStore) -> Option<Duration> {
        let limit = self.limit?;
        budget_wait(
            &db.fill_bytes().unwrap_or_default(),
            limit,
            SystemTime::now(),
        )
    }

    /// Adds what was downloaded since the last count. Whether the budget is used up.
    pub(super) fn count(&mut self, client: &mail::Client, db: &MailStore) -> bool {
        let Some(limit) = self.limit else {
            return false;
        };
        let now = client.downloaded();
        let bytes = now.saturating_sub(self.counted);
        self.counted = now;
        let mut by_hour = db.fill_bytes().unwrap_or_default();
        if bytes > 0 {
            add_bytes(&mut by_hour, bytes, SystemTime::now());
            if db.set_fill_bytes(by_hour.clone()).is_err() {
                eprintln!("nimbra: older mail: could not keep what it downloaded");
            }
        }
        budget_wait(&by_hour, limit, SystemTime::now()).is_some()
    }
}

/// Tells the app how far the fill is (`Backfill::progress`), counted every `COUNT_EVERY`
/// at most, and the log what it is at.
pub(super) struct Teller<'a> {
    shared: &'a Shared,
    stage: Option<&'static str>,
    counted: Instant,
    /// A step ended since.
    behind: bool,
}

impl Teller<'_> {
    /// Whether the last count is, or will be `after` from now, too old.
    pub(super) fn due(&self, after: Duration) -> bool {
        self.counted.elapsed() + after >= COUNT_EVERY
    }

    /// Another step goes on.
    pub(super) fn stepped(&mut self) {
        self.behind = true;
        locked(&self.shared.control).progress.step_since = Some(Instant::now());
    }

    /// Counts and tells. `None` when the store could not be read. Blocking (disk).
    pub(super) fn count(&mut self, db: &MailStore) -> Option<Progress> {
        // Read before the lock is taken: an app draws from it (`Backfill::progress`) on its
        // main thread, which must never wait for the database, nor for its writer.
        let now = progress(db).ok()?;
        self.counted = Instant::now();
        self.behind = false;
        {
            let progress = &mut locked(&self.shared.control).progress;
            *progress = Progress {
                running: progress.running,
                paused: progress.paused,
                stalled: progress.stalled,
                retry_at: progress.retry_at,
                step_since: progress.step_since,
                ..now.clone()
            };
        }
        if now.stage() != self.stage && now.stage().is_some() {
            say(&now);
        }
        self.stage = now.stage();
        Some(now)
    }
}

fn run(client: &mail::Client, db: &MailStore, pace: Pace, shared: &Shared, manner: Manner) {
    let mut waits = Waits::new(manner, pace);
    let mut passed = Passed::new();
    // How often those of a folder numbered anew were asked for again.
    let mut rounds = 0;
    // How often more the rows may be put right (`all_right`): none, but once listed here, or
    // in a run before that ended with messages still to come.
    let unfinished = manner == Manner::Eager && db.wanted(1).is_ok_and(|wanted| !wanted.is_empty());
    let mut looks = if unfinished { RIGHT_TRIES } else { 0 };
    let mut budget = Budget {
        limit: pace.daily_bytes,
        counted: client.downloaded(),
    };
    let mut teller = {
        let progress = locked(&shared.control).progress.clone();
        say(&progress);
        Teller {
            shared,
            stage: progress.stage(),
            counted: Instant::now(),
            behind: false,
        }
    };
    loop {
        {
            let control = locked(&shared.control);
            let control = shared
                .wake
                .wait_while(control, |c| c.paused && !c.stop)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if control.stop {
                break;
            }
        }
        // Past the day's budget: no step until there is room again.
        if let Some(wait) = budget.wait(db) {
            eprintln!(
                "nimbra: older mail: the day's download budget is used; going on in {} min",
                wait.as_secs().div_ceil(60)
            );
            if teller.behind {
                teller.count(db);
            }
            let mut control = locked(&shared.control);
            control.progress.stalled = Some(Stalled::DailyLimit);
            control.progress.retry_at = Some(SystemTime::now() + wait);
            let (control, _) = shared
                .wake
                .wait_timeout_while(control, wait, |c| !c.stop && !c.paused)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if control.stop {
                break;
            }
            continue;
        }
        let started = Instant::now();
        teller.stepped();
        let listed = db.fill_listed().unwrap_or_default();
        let downloads = listed.listed && listed.messages_listed;
        if !downloads && manner == Manner::Eager {
            looks = RIGHT_TRIES;
        }
        let overlaps = downloads && waits.eager(started);
        let step = if overlaps {
            overlap::keep_all(client, db, shared, &mut passed, &mut budget, &mut teller)
        } else {
            crate::quota::background_unless(&shared.hold, || step(client, db, &mut passed))
        };
        let renumbered = manner == Manner::Eager
            && rounds < RENUMBERED_ROUNDS
            && passed.values().any(|renumbered| *renumbered);
        if renumbered && looks == 0 && matches!(&step, Ok(did) if did.step == Step::Done) {
            looks = RIGHT_TRIES;
        }
        let step = match step {
            Ok(did) if did.step == Step::Done && looks > 0 => {
                let right = || all_right(client, db, &mut passed, renumbered);
                match crate::quota::background_unless(&shared.hold, right) {
                    // Once for each listing: what changes from here on is the app's to sync.
                    Ok(right) => {
                        looks = 0;
                        rounds += usize::from(renumbered);
                        Ok(if right { did } else { Did::kept() })
                    }
                    Err(error) if error.is::<crate::quota::Held>() => Err(error),
                    // Tried again after a wait, as any step, but not for ever: every
                    // message is here.
                    Err(error) => {
                        looks -= 1;
                        if looks == 0 { Ok(did) } else { Err(error) }
                    }
                }
            }
            step => step,
        };
        budget.count(client, db);
        let took = started.elapsed();
        // A failed step waits longer each time, up to the longest wait. Worked out before
        // `stalled` is shown, so that it is never shown without when it is tried again.
        let (stalled, wait) = match &step {
            Ok(did) => (None, waits.after(*did, took, Instant::now())),
            // Paused or stopped while it waited: asked again on resume, no error.
            Err(error) if error.is::<crate::quota::Held>() => (None, Duration::ZERO),
            Err(error) => {
                let stalled = Stalled::of(error);
                (stalled, waits.after_failure(stalled, Instant::now()))
            }
        };
        {
            let mut control = locked(&shared.control);
            control.progress.stalled = stalled;
            control.progress.retry_at = stalled
                .is_some_and(|why| why != Stalled::SignedOut)
                .then(|| SystemTime::now() + wait);
            // A wake ends the next wait from now on, even one that comes while what is kept
            // is counted below, but never one from before the step ended.
            control.woken = false;
        }
        // Counted now when the app would be left for long with an old count.
        let on_the_go = matches!(&step, Ok(did) if did.step == Step::More)
            && db.fill_listed().is_ok_and(|now| now.same_stage(&listed));
        if !on_the_go || teller.due(wait) {
            teller.count(db);
        }
        if took >= SLOW_STEP && !overlaps {
            eprintln!(
                "nimbra: older mail: a step took {} s ({})",
                took.as_secs(),
                teller.stage.unwrap_or("done")
            );
        }
        let mut control = locked(&shared.control);
        control.progress.step_since = None;
        match step {
            Ok(did) if did.step == Step::Done => {
                control.progress.done = true;
                eprintln!(
                    "nimbra: older mail all kept ({} threads, {} passed over)",
                    control.progress.threads,
                    passed.len()
                );
                break;
            }
            Ok(_) => {}
            Err(error) if error.is::<crate::quota::Held>() => {}
            Err(_) => {
                let why = stalled.map_or("the account is busy", Stalled::words);
                if stalled == Some(Stalled::SignedOut) {
                    eprintln!("nimbra: older mail stopped ({why})");
                    break;
                }
                eprintln!(
                    "nimbra: older mail paused ({why}); trying again in {} s",
                    wait.as_secs()
                );
            }
        }
        // A pause ends the wait too, and the loop then waits for `resume`; but the server's
        // word to slow down holds, however often the fill is paused meanwhile.
        let slow = stalled == Some(Stalled::SlowDown);
        let (control, _) = shared
            .wake
            .wait_timeout_while(control, wait, |c| {
                !c.stop && !c.woken && (slow || !c.paused)
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if control.stop {
            break;
        }
    }
    locked(&shared.control).progress.running = false;
}

/// Puts right the rows listed before all their conversation was found (`put_rows_right`),
/// which takes their messages out of the store: left to the app's next sync, after the
/// fill ended, those would stay away until opened. The threads of a folder numbered anew
/// are wanted again when `renumbered`: that look at the feed reads the folder's new numbers.
/// Whether no thread wants its messages after that, beyond those `passed` over. Blocking
/// (network).
fn all_right(
    client: &mail::Client,
    db: &MailStore,
    passed: &mut Passed,
    renumbered: bool,
) -> Result<bool> {
    match put_rows_right(client, db) {
        // The app's next sync does it.
        Err(error) if !waits(&error) => {}
        done => done?,
    }
    if renumbered {
        passed.retain(|_, renumbered| !*renumbered);
    }
    let wanted = db.wanted(passed.len() + 1)?;
    Ok(wanted.iter().all(|id| passed.contains_key(id)))
}

/// Says in the log what the fill is at, and how far it has come: never what the mail says.
fn say(progress: &Progress) {
    if let Some(stage) = progress.stage() {
        eprintln!(
            "nimbra: older mail: {stage} ({} threads, {} messages listed, {} without their messages)",
            progress.threads, progress.messages, progress.without_messages
        );
    }
}

/// Gmail said to slow down (`mail::RateLimited`), or another server answered 429.
fn rate_limited(error: &anyhow::Error) -> bool {
    error.is::<mail::RateLimited>()
        || error
            .downcast_ref::<mail::Answered>()
            .is_some_and(|answer| answer.code == 429)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_window_reads_back_and_an_unknown_one_is_the_default() {
        for window in Window::ALL {
            let json = serde_json::to_string(&window).unwrap();
            assert_eq!(serde_json::from_str::<Window>(&json).unwrap(), window);
        }
        assert_eq!(
            serde_json::from_str::<Window>("\"TenYears\"").unwrap(),
            Window::OneYear
        );
        assert!(serde_json::from_str::<Window>("7").is_err());
    }

    #[test]
    fn the_short_windows_keep_a_week_and_a_month() {
        assert_eq!(Window::OneWeek.days(), Some(7));
        assert_eq!(Window::OneMonth.days(), Some(30));
        // Shortest first, for the Settings row.
        let days: Vec<i64> = Window::ALL.iter().filter_map(|w| w.days()).collect();
        assert!(days.is_sorted());
    }

    #[test]
    fn the_daily_budget_waits_for_the_oldest_hours_to_drop_out() {
        let at =
            |hour: u64, minute: u64| UNIX_EPOCH + Duration::from_secs(hour * 3600 + minute * 60);
        let mut by_hour = Vec::new();
        add_bytes(&mut by_hour, 600, at(100, 5));
        add_bytes(&mut by_hour, 300, at(100, 50));
        add_bytes(&mut by_hour, 500, at(110, 0));
        assert_eq!(by_hour, [(100, 900), (110, 500)]);
        // Room left: no wait.
        assert_eq!(budget_wait(&by_hour, 2_000, at(111, 0)), None);
        // Used up: until hour 100 drops out, at hour 124.
        assert_eq!(
            budget_wait(&by_hour, 1_000, at(120, 30)),
            Some(Duration::from_secs(3 * 3600 + 30 * 60))
        );
        // Then hour 110 is all that counts.
        assert_eq!(budget_wait(&by_hour, 1_000, at(124, 0)), None);
        // A day on, the old hours are gone when more is kept.
        add_bytes(&mut by_hour, 1, at(134, 0));
        assert_eq!(by_hour, [(134, 1)]);
    }

    #[test]
    fn adaptive_pause_tracks_successful_pages_within_bounds() {
        let pace = Pace::default();
        let ms = Duration::from_millis;
        assert_eq!(page_pause(pace, true, ms(10)), ms(150));
        assert_eq!(page_pause(pace, true, ms(420)), ms(420));
        assert_eq!(page_pause(pace, true, ms(1500)), pace.pause);
        assert_eq!(page_pause(pace, false, ms(10)), pace.pause);
    }

    #[test]
    fn an_eager_fill_never_pauses_while_mail_comes_and_waits_when_none_does() {
        let secs = Duration::from_secs;
        let now = Instant::now();
        // Whatever the pause: retries have a floor of their own.
        for pause in [Duration::ZERO, secs(1)] {
            let pace = Pace {
                pause,
                ..Pace::DEFAULT
            };
            let mut waits = Waits::new(Manner::Eager, pace);
            assert_eq!(waits.after(Did::kept(), secs(3), now), Duration::ZERO);
            // Changed or gone: once a second. Failed by the server: less and less often.
            for _ in 0..3 {
                assert_eq!(waits.after(Did::nothing(false), secs(0), now), secs(1));
            }
            assert_eq!(waits.after(Did::nothing(true), secs(0), now), secs(2));
            assert_eq!(waits.after(Did::nothing(true), secs(0), now), secs(4));
            for _ in 0..9 {
                waits.after(Did::nothing(true), secs(0), now);
            }
            assert_eq!(waits.after(Did::nothing(true), secs(0), now), secs(60));
            assert_eq!(waits.after(Did::kept(), secs(3), now), Duration::ZERO);
            // Failures: a second, then twice as long each time, up to the longest wait.
            let offline = Some(Stalled::Offline);
            for wait in [1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 600, 600] {
                assert_eq!(waits.after_failure(offline, now), secs(wait));
            }
        }
    }

    #[test]
    fn an_eager_fill_keeps_to_the_pause_for_ten_quiet_minutes_after_trouble() {
        let secs = Duration::from_secs;
        for why in [Stalled::SlowDown, Stalled::NoAnswer, Stalled::Offline] {
            let now = Instant::now();
            let mut waits = Waits::new(Manner::Eager, Pace::DEFAULT);
            assert!(waits.eager(now));
            let wait = waits.after_failure(Some(why), now);
            assert_eq!(wait, secs(if why == Stalled::SlowDown { 5 } else { 1 }));
            let later = now + secs(599);
            assert!(!waits.eager(later));
            assert_eq!(waits.after(Did::kept(), secs(0), later), secs(1));
            // Another starts the ten minutes again.
            waits.after_failure(Some(why), later);
            assert!(!waits.eager(now + secs(600)));
            assert!(waits.eager(later + secs(600)));
            assert_eq!(
                waits.after(Did::kept(), secs(0), later + secs(600)),
                Duration::ZERO
            );
        }
        // The account's own requests in the way are no trouble of the server's.
        let now = Instant::now();
        let mut waits = Waits::new(Manner::Eager, Pace::DEFAULT);
        waits.after_failure(None, now);
        assert!(waits.eager(now));
    }

    #[test]
    fn the_other_fills_wait_as_they_always_did() {
        let secs = Duration::from_secs;
        let now = Instant::now();
        for manner in [Manner::Paced, Manner::Adaptive] {
            let mut waits = Waits::new(manner, Pace::DEFAULT);
            assert!(!waits.eager(now));
            assert_eq!(waits.after(Did::nothing(true), secs(9), now), secs(1));
            for wait in [2, 4, 8] {
                assert_eq!(
                    waits.after_failure(Some(Stalled::NoAnswer), now),
                    secs(wait)
                );
            }
            assert_eq!(waits.after(Did::kept(), secs(9), now), secs(1));
            let slow = waits.after_failure(Some(Stalled::SlowDown), now);
            assert_eq!(slow, secs(if manner == Manner::Paced { 2 } else { 5 }));
        }
    }

    #[test]
    fn each_failure_says_why_it_stalled() {
        let of = |error: anyhow::Error| Stalled::of(&error);
        assert_eq!(of(mail::RateLimited.into()), Some(Stalled::SlowDown));
        let answered = mail::Answered {
            code: 429,
            text: String::new(),
            from: Some("Gmail"),
        };
        assert_eq!(of(answered.into()), Some(Stalled::SlowDown));
        assert_eq!(of(mail::Offline.into()), Some(Stalled::Offline));
        assert_eq!(
            of(mail::SignedOut {
                account: String::new()
            }
            .into()),
            Some(Stalled::SignedOut)
        );
        assert_eq!(
            of(anyhow::anyhow!("Gmail error 500")),
            Some(Stalled::NoAnswer)
        );
        // Waiting on the account's own requests is no failure to show.
        assert_eq!(of(mail::Busy.into()), None);
    }
}
