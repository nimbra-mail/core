//! The faster fill (`Backfill::start_eager`): the next threads' messages are fetched while
//! the last ones are prepared and written. And what every fill of the process shares, so
//! that many accounts at once neither crowd out the window nor fill the memory (`Cap`).

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Condvar, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::backfill::{
    Budget, Did, Passed, SLOW_STEP, Shared, Teller, keep_fetched, settle, waits,
};
use super::{MailStore, locked, note_done};
use crate::listing::Row;
use crate::mail;

/// How many steps are fetched side by side. They share the fill's connection, so one's
/// messages are read (parsed) while the other's are on their way.
const FETCHES: usize = 2;
/// How many of the threads wanted are looked up at once.
const WANTED_AT_ONCE: usize = 2_000;
/// How many batches of messages are prepared and written at once, every account's together:
/// half the processors, within these.
const WORKING: (usize, usize) = (2, 4);
/// No fill asks for more while this many bytes of messages, every account's together, have
/// come and are not written yet.
const BYTES_WAITING: u64 = 64 * 1024 * 1024;
/// How often a fetch waiting for room looks whether it was paused or stopped.
const LOOK_AGAIN: Duration = Duration::from_millis(100);

/// So much of something at once, for the whole process. Never held while waiting for a
/// server: a slow one would hold up every account.
pub(super) struct Cap {
    used: Mutex<u64>,
    freed: Condvar,
    most: u64,
}

/// A part of a `Cap`, given back when dropped.
pub(super) struct Taken<'a>(&'a Cap, u64);

impl Cap {
    fn new(most: u64) -> Self {
        Cap {
            used: Mutex::new(0),
            freed: Condvar::new(),
            most,
        }
    }

    /// Waits until there is a place, and takes it. Blocking.
    fn place(&self) -> Taken<'_> {
        let mut used = self
            .freed
            .wait_while(locked(&self.used), |used| *used >= self.most)
            .unwrap_or_else(PoisonError::into_inner);
        *used += 1;
        Taken(self, 1)
    }

    /// Takes `amount` at once, past the most too: it is there already.
    fn add(&self, amount: u64) -> Taken<'_> {
        *locked(&self.used) += amount;
        Taken(self, amount)
    }

    /// Waits until less than the most is taken, or the calling thread is held
    /// (`quota::held`). Blocking.
    fn wait_for_room(&self) {
        let mut used = locked(&self.used);
        while *used >= self.most && !crate::quota::held() {
            (used, _) = self
                .freed
                .wait_timeout(used, LOOK_AGAIN)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        *locked(&self.0.used) -= self.1;
        self.0.freed.notify_all();
    }
}

/// A place among those preparing and writing messages (`WORKING`). Blocking, until one of
/// the others is done: never on the network.
pub(super) fn work() -> Taken<'static> {
    static PLACES: LazyLock<Cap> = LazyLock::new(|| {
        let processors = std::thread::available_parallelism().map_or(2, |n| n.get());
        Cap::new((processors / 2).clamp(WORKING.0, WORKING.1) as u64)
    });
    PLACES.place()
}

static WAITING: LazyLock<Cap> = LazyLock::new(|| Cap::new(BYTES_WAITING));

/// A step's messages, as the server gave them.
struct Fetched {
    ids: Vec<String>,
    /// Their rows as they were before.
    before: Vec<Option<Row>>,
    messages: Vec<Result<Vec<mail::Message>>>,
    _bytes: Taken<'static>,
}

/// Which threads are asked for next.
struct Plan {
    /// Wanted, newest first.
    queue: VecDeque<String>,
    /// The queue is read again before the next step: newer mail may have come.
    stale: bool,
    /// Asked for, and neither written nor passed over yet.
    under_way: HashSet<String>,
    /// Those whose messages cannot be had, until the next run.
    passed: Passed,
    /// No more steps begin: those under way end.
    ending: bool,
    /// The store was asked, and nothing was wanted.
    none: bool,
}

struct Overlap<'a> {
    client: &'a mail::Client,
    db: &'a MailStore,
    plan: Mutex<Plan>,
    /// `Provider::downloaded` as last looked at, so each byte is counted for one step.
    downloaded: AtomicU64,
}

impl Overlap<'_> {
    /// The next step's threads; `None` when none is wanted beyond those under way.
    fn next(&self) -> Result<Option<Vec<String>>> {
        // Held while the store is read: one written meanwhile is still under way here, so
        // it is never asked for again.
        let mut plan = locked(&self.plan);
        if plan.ending {
            return Ok(None);
        }
        if plan.stale || plan.queue.is_empty() {
            let aside = plan.passed.len() + plan.under_way.len();
            let mut wanted = self.db.wanted(aside + WANTED_AT_ONCE)?;
            wanted.retain(|id| !plan.passed.contains_key(id) && !plan.under_way.contains(id));
            plan.queue = wanted.into();
            plan.stale = false;
        }
        let count = self.client.fill_threads().max(1).min(plan.queue.len());
        let ids: Vec<String> = plan.queue.drain(..count).collect();
        plan.none = ids.is_empty();
        plan.under_way.extend(ids.iter().cloned());
        Ok((!ids.is_empty()).then_some(ids))
    }

    fn end(&self) {
        locked(&self.plan).ending = true;
    }

    /// Fetches step after step, each handed to `keeper`, until there is no more or one
    /// fails for a reason that is every thread's. Blocking (network).
    fn fetch(&self, keeper: &SyncSender<Result<Fetched>>) {
        loop {
            WAITING.wait_for_room();
            if crate::quota::held() {
                return;
            }
            let fetched = match self.next() {
                Ok(Some(ids)) => self.fetch_step(ids),
                Ok(None) => return,
                Err(error) => Err(error),
            };
            let last = match &fetched {
                Ok(step) => step
                    .messages
                    .iter()
                    .any(|thread| thread.as_ref().is_err_and(waits)),
                Err(_) => true,
            };
            if last {
                self.end();
            }
            if keeper.send(fetched).is_err() || last {
                return;
            }
        }
    }

    fn fetch_step(&self, mut ids: Vec<String>) -> Result<Fetched> {
        let before = self.db.threads(&ids)?;
        let started = Instant::now();
        let messages = self.client.threads(&ids);
        let took = started.elapsed();
        if took >= SLOW_STEP {
            eprintln!(
                "nimbra: older mail: {} threads took {} s to come",
                ids.len(),
                took.as_secs()
            );
        }
        // Those it stopped short of are the next step's.
        if messages.len() < ids.len() {
            let mut plan = locked(&self.plan);
            for id in ids.split_off(messages.len()).into_iter().rev() {
                plan.under_way.remove(&id);
                plan.queue.push_front(id);
            }
        }
        let now = self.client.downloaded();
        let bytes = now.saturating_sub(self.downloaded.fetch_max(now, Ordering::SeqCst));
        Ok(Fetched {
            ids,
            before,
            messages,
            _bytes: WAITING.add(bytes),
        })
    }
}

/// Fetches and keeps the messages of every thread wanted, newest first, until none is, a
/// pause, a stop, a failure, the day's budget, or a step of which nothing could be kept.
/// What came before any of those is kept, but for a stop. `Done` only when nothing was
/// wanted to begin with, with nothing under way. Blocking (network).
pub(super) fn keep_all(
    client: &mail::Client,
    db: &MailStore,
    shared: &Shared,
    passed: &mut Passed,
    budget: &mut Budget,
    teller: &mut Teller,
) -> Result<Did> {
    // Written by a step that failed after handing it over: `wanted` must see it.
    db.fill_written(Instant::now() + super::READ_WAIT);
    let overlap = Overlap {
        client,
        db,
        plan: Mutex::new(Plan {
            queue: VecDeque::new(),
            stale: true,
            under_way: HashSet::new(),
            passed: std::mem::take(passed),
            ending: false,
            none: false,
        }),
        downloaded: AtomicU64::new(client.downloaded()),
    };
    let mut steps = 0;
    let mut last = Did::kept();
    let mut failure: Option<anyhow::Error> = None;
    #[cfg(test)]
    between(db, Point::BeforeFetching);
    std::thread::scope(|scope| {
        let (keeper, fetched) = sync_channel::<Result<Fetched>>(0);
        for _ in 0..FETCHES {
            let (overlap, keeper) = (&overlap, keeper.clone());
            scope.spawn(move || {
                crate::quota::background_unless(&shared.hold, || overlap.fetch(&keeper));
            });
        }
        drop(keeper);
        for step in fetched {
            steps += 1;
            // Stopped: nobody waits for it, and what it had is asked for again another day.
            if locked(&shared.control).stop {
                overlap.end();
                continue;
            }
            let ids;
            let kept = match step {
                Ok(step) => {
                    ids = step.ids;
                    if steps == 1 {
                        note_done(client, db).ok();
                    }
                    keep_fetched(db, &ids, step.before, step.messages)
                }
                Err(error) => {
                    ids = Vec::new();
                    Err(error)
                }
            };
            let mut plan = locked(&overlap.plan);
            for id in &ids {
                plan.under_way.remove(id);
            }
            let error = match kept {
                Ok(kept) => {
                    if kept.error.is_none() && kept.count == 0 {
                        // Asked for again at once, it could go round for ever.
                        plan.ending = true;
                        last = Did::nothing(kept.refused);
                    }
                    plan.passed.extend(kept.passed);
                    kept.error
                }
                Err(error) => Some(error),
            };
            if let Some(error) = error {
                plan.ending = true;
                // A pause says nothing of the server, where another failure does.
                if failure
                    .as_ref()
                    .is_none_or(|kept| kept.is::<crate::quota::Held>())
                {
                    failure = Some(error);
                }
            }
            if budget.count(client, db) {
                plan.ending = true;
            }
            drop(plan);
            teller.stepped();
            if teller.due(Duration::ZERO) {
                locked(&overlap.plan).stale = true;
                // Listed again from the top (`relist`): the rows come first.
                if teller.count(db).is_some_and(|now| !now.rows_listed()) {
                    overlap.end();
                }
            }
        }
    });
    #[cfg(test)]
    between(db, Point::AfterFetching);
    let plan = overlap
        .plan
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    *passed = plan.passed;
    if let Some(error) = failure {
        return Err(error);
    }
    crate::quota::background_unless(&shared.hold, crate::quota::go_on)?;
    if steps == 0 {
        // Paused before anything was asked for, and resumed since: what is wanted is not
        // known, so it goes on as after any pause.
        if !plan.none {
            return Err(crate::quota::Held.into());
        }
        return Ok(Did::of(settle(db)?));
    }
    Ok(last)
}

/// Where a test does something to a fill under way (`BETWEEN`), on the fill's own thread.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Point {
    /// `run` found it not paused; nothing is asked for yet.
    BeforeFetching,
    /// Nothing more is asked for; whether it was paused is not looked at yet.
    AfterFetching,
}

/// What a test does at each `Point` of its own store's fill, by the store's file.
#[cfg(test)]
pub(super) type Between = Box<dyn FnMut(Point) + Send>;
#[cfg(test)]
pub(super) static BETWEEN: Mutex<Vec<(std::path::PathBuf, Between)>> = Mutex::new(Vec::new());

#[cfg(test)]
fn between(db: &MailStore, point: Point) {
    for (path, act) in locked(&BETWEEN).iter_mut() {
        if path.as_path() == db.path() {
            act(point);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cap_gives_so_many_places_and_takes_them_back() {
        let cap = Cap::new(2);
        let (one, two) = (cap.place(), cap.place());
        std::thread::scope(|scope| {
            let third = scope.spawn(|| drop(cap.place()));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!third.is_finished());
            drop(one);
            third.join().unwrap();
        });
        drop(two);
        assert_eq!(*locked(&cap.used), 0);
    }

    #[test]
    fn waiting_for_room_ends_with_a_pause() {
        let cap = Cap::new(10);
        let taken = cap.add(25);
        let hold = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        std::thread::scope(|scope| {
            let held =
                scope.spawn(|| crate::quota::background_unless(&hold, || cap.wait_for_room()));
            let waits = scope.spawn(|| cap.wait_for_room());
            std::thread::sleep(Duration::from_millis(50));
            assert!(!held.is_finished() && !waits.is_finished());
            hold.store(true, Ordering::SeqCst);
            held.join().unwrap();
            assert!(!waits.is_finished());
            drop(taken);
            waits.join().unwrap();
        });
    }
}
