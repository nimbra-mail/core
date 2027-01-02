//! The queue of a mail database's writer: three lanes, each in the order handed over. The
//! background fill's writes go in a lane of their own (`Lane::Fill`), taken only when the
//! main one is empty, so what the user does and sees never waits behind them. Writes in
//! different lanes may land in another order than they were handed over: only a write that
//! checks, as it runs, that what it writes still holds may go in the fill's (`put_read`).
//! Giving the file's free space back (`compact`) goes last of all (`Lane::Space`): it
//! changes nothing a read could miss, and may take seconds.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use super::locked;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lane {
    Main,
    Fill,
    Space,
}

impl Lane {
    /// Each, the one the writer takes from first before the others.
    pub(super) const ALL: [Lane; 3] = [Lane::Main, Lane::Fill, Lane::Space];
}

/// A lane's writes waiting, and how many were ever handed over and done.
struct Waiting<T> {
    jobs: VecDeque<T>,
    handed: u64,
    done: u64,
}

impl<T> Waiting<T> {
    fn new() -> Self {
        Waiting {
            jobs: VecDeque::new(),
            handed: 0,
            done: 0,
        }
    }
}

struct State<T> {
    main: Waiting<T>,
    fill: Waiting<T>,
    space: Waiting<T>,
    closed: bool,
}

impl<T> State<T> {
    fn lane(&mut self, lane: Lane) -> &mut Waiting<T> {
        match lane {
            Lane::Main => &mut self.main,
            Lane::Fill => &mut self.fill,
            Lane::Space => &mut self.space,
        }
    }

    fn empty(&self) -> bool {
        [&self.main, &self.fill, &self.space]
            .iter()
            .all(|lane| lane.jobs.is_empty())
    }
}

/// What the writer does next.
pub(super) enum Next<T> {
    Job(Lane, T),
    /// Nothing was handed over for as long as it waited.
    Quiet,
    /// Closed, and every write handed over is taken.
    Closed,
}

pub(super) struct Lanes<T> {
    state: Mutex<State<T>>,
    handed: Condvar,
    done: Condvar,
}

impl<T> Lanes<T> {
    pub(super) fn new() -> Self {
        Lanes {
            state: Mutex::new(State {
                main: Waiting::new(),
                fill: Waiting::new(),
                space: Waiting::new(),
                closed: false,
            }),
            handed: Condvar::new(),
            done: Condvar::new(),
        }
    }

    /// Puts `job` at the end of `lane`. False once closed: the job is dropped, and nothing
    /// waits for it.
    pub(super) fn hand_over(&self, lane: Lane, job: T) -> bool {
        let mut state = locked(&self.state);
        if state.closed {
            // Dropped after the lock: what it holds may do anything as it goes.
            drop(state);
            return false;
        }
        let waiting = state.lane(lane);
        waiting.jobs.push_back(job);
        waiting.handed += 1;
        self.handed.notify_one();
        true
    }

    /// The writer's next job, from the first lane with one (`Lane::ALL`); waits up to
    /// `quiet` for one.
    /// `finish` says when it is done.
    pub(super) fn next(&self, quiet: Duration) -> Next<T> {
        let state = locked(&self.state);
        let (mut state, _) = self
            .handed
            .wait_timeout_while(state, quiet, |state| state.empty() && !state.closed)
            .unwrap_or_else(PoisonError::into_inner);
        for lane in Lane::ALL {
            if let Some(job) = state.lane(lane).jobs.pop_front() {
                return Next::Job(lane, job);
            }
        }
        if state.closed {
            Next::Closed
        } else {
            Next::Quiet
        }
    }

    /// The main lane's next job when there is one now and `wanted` takes it.
    pub(super) fn next_if(&self, wanted: impl FnOnce(&T) -> bool) -> Option<T> {
        let jobs = &mut locked(&self.state).main.jobs;
        if jobs.front().is_some_and(wanted) {
            jobs.pop_front()
        } else {
            None
        }
    }

    /// So many more of `lane`'s writes are done, in the order they were handed over.
    pub(super) fn finish(&self, lane: Lane, writes: usize) {
        locked(&self.state).lane(lane).done += writes as u64;
        self.done.notify_all();
    }

    /// How many writes `lane` was ever handed: what `wait_for` waits for to have them done.
    pub(super) fn handed(&self, lane: Lane) -> u64 {
        locked(&self.state).lane(lane).handed
    }

    /// How many of `lane`'s writes are not done yet.
    pub(super) fn left(&self, lane: Lane) -> u64 {
        let mut state = locked(&self.state);
        let waiting = state.lane(lane);
        waiting.handed.saturating_sub(waiting.done)
    }

    /// Waits until so many of `lane`'s writes are done, or `patience` runs out.
    pub(super) fn wait_for(&self, lane: Lane, writes: u64, patience: Duration) -> bool {
        let state = locked(&self.state);
        let (mut state, _) = self
            .done
            .wait_timeout_while(state, patience, |state| state.lane(lane).done < writes)
            .unwrap_or_else(PoisonError::into_inner);
        state.lane(lane).done >= writes
    }

    /// Takes no more writes; those handed over, of every lane, are still the writer's to do.
    pub(super) fn close(&self) {
        locked(&self.state).closed = true;
        self.handed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Duration = Duration::ZERO;

    fn next(lanes: &Lanes<u32>) -> Option<u32> {
        match lanes.next(NOW) {
            Next::Job(lane, job) => {
                lanes.finish(lane, 1);
                Some(job)
            }
            _ => None,
        }
    }

    #[test]
    fn the_fills_writes_go_after_the_others_each_lane_in_its_order() {
        let lanes = Lanes::new();
        for (lane, job) in [
            (Lane::Fill, 10),
            (Lane::Main, 1),
            (Lane::Fill, 11),
            (Lane::Main, 2),
        ] {
            assert!(lanes.hand_over(lane, job));
        }
        assert_eq!(next(&lanes), Some(1));
        assert_eq!(next(&lanes), Some(2));
        assert!(lanes.wait_for(Lane::Main, 2, NOW));
        assert!(!lanes.wait_for(Lane::Fill, 1, NOW));
        assert_eq!(next(&lanes), Some(10));
        // One handed over between two of the fill's goes between them.
        lanes.hand_over(Lane::Main, 3);
        assert_eq!(next(&lanes), Some(3));
        assert_eq!(lanes.left(Lane::Fill), 1);
        assert_eq!(next(&lanes), Some(11));
        assert_eq!(lanes.left(Lane::Fill), 0);
        assert!(matches!(lanes.next(NOW), Next::Quiet));
    }

    #[test]
    fn giving_space_back_goes_last_and_nothing_else_waits_for_it() {
        let lanes = Lanes::new();
        for (lane, job) in [(Lane::Space, 20), (Lane::Fill, 10), (Lane::Main, 1)] {
            assert!(lanes.hand_over(lane, job));
        }
        assert_eq!(next(&lanes), Some(1));
        assert_eq!(next(&lanes), Some(10));
        assert_eq!(
            [Lane::Main, Lane::Fill].map(|lane| lanes.left(lane)),
            [0, 0]
        );
        // One handed over before it began goes before it.
        lanes.hand_over(Lane::Main, 2);
        assert_eq!(next(&lanes), Some(2));
        assert_eq!(lanes.left(Lane::Space), 1);
        // And it is still done once closed.
        lanes.close();
        assert_eq!(next(&lanes), Some(20));
        assert!(matches!(lanes.next(NOW), Next::Closed));
    }

    #[test]
    fn once_closed_what_was_handed_over_is_still_taken_and_nothing_more() {
        let lanes = Lanes::new();
        lanes.hand_over(Lane::Fill, 10);
        lanes.hand_over(Lane::Main, 1);
        lanes.close();
        assert!(!lanes.hand_over(Lane::Main, 2));
        assert_eq!(lanes.handed(Lane::Main), 1);
        assert_eq!(next(&lanes), Some(1));
        assert_eq!(next(&lanes), Some(10));
        assert!(matches!(lanes.next(NOW), Next::Closed));
    }

    #[test]
    fn a_job_is_taken_early_only_when_it_is_next_and_wanted() {
        let lanes = Lanes::new();
        lanes.hand_over(Lane::Fill, 1);
        assert_eq!(lanes.next_if(|_| true), None, "never the fill's");
        lanes.hand_over(Lane::Main, 2);
        lanes.hand_over(Lane::Main, 1);
        assert_eq!(lanes.next_if(|job| *job == 1), None);
        assert_eq!(lanes.next_if(|job| *job == 2), Some(2));
    }
}
