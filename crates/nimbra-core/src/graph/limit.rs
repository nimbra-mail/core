use std::collections::HashMap;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::mail::{Busy, RateLimited};
use crate::quota::{self, Priority};

// Outlook allows four concurrent requests and 10,000 requests in ten minutes per mailbox.
const INTERVAL: Duration = Duration::from_millis(125);
const MAX_INTERVAL: Duration = Duration::from_secs(1);
const RECOVERY: Duration = Duration::from_secs(60);
const MAX_WAIT: Duration = Duration::from_secs(30);

static LIMITS: LazyLock<Mutex<HashMap<String, Arc<Limit>>>> = LazyLock::new(Default::default);

struct State {
    active: usize,
    background: bool,
    waiting: [usize; 3],
    next: Instant,
    blocked_until: Instant,
    interval: Duration,
    last_limit: Option<Instant>,
    strikes: u32,
}

pub(super) struct Limit {
    state: Mutex<State>,
    wake: Condvar,
}

impl Limit {
    pub(super) fn of(account: &str) -> Arc<Self> {
        if account.is_empty() {
            return Arc::new(Self::new());
        }
        LIMITS
            .lock()
            .unwrap()
            .entry(account.into())
            .or_insert_with(|| Arc::new(Self::new()))
            .clone()
    }

    fn new() -> Self {
        let now = Instant::now();
        Self {
            state: Mutex::new(State {
                active: 0,
                background: false,
                waiting: [0; 3],
                next: now,
                blocked_until: now,
                interval: INTERVAL,
                last_limit: None,
                strikes: 0,
            }),
            wake: Condvar::new(),
        }
    }

    pub(super) fn acquire(&self, deadline: Option<Instant>) -> anyhow::Result<Permit<'_>> {
        let until = Instant::now() + MAX_WAIT;
        let deadline = deadline.map_or(until, |deadline| deadline.min(until));
        let priority = quota::current();
        let background = priority == Priority::Background;
        let rank = priority.rank();
        let mut state = self.state.lock().unwrap();
        state.waiting[rank] += 1;
        let result = loop {
            let now = Instant::now();
            if let Err(error) = quota::go_on() {
                break Err(error.into());
            }
            if now >= deadline {
                break Err(if state.blocked_until > now {
                    RateLimited.into()
                } else {
                    Busy.into()
                });
            }
            if state.last_limit.is_some_and(|last| {
                now.saturating_duration_since(last.max(state.blocked_until)) >= RECOVERY
            }) {
                state.interval = (state.interval / 2).max(INTERVAL);
                if state.interval == INTERVAL {
                    state.last_limit = None;
                    state.strikes = 0;
                } else {
                    state.last_limit = Some(now);
                }
            }
            let higher_waiting = state.waiting[rank + 1..].iter().any(|n| *n != 0);
            let capacity = if background { 2 } else { 3 };
            if now >= state.blocked_until
                && now >= state.next
                && !higher_waiting
                && state.active < capacity
                && (!background || !state.background)
            {
                state.active += 1;
                state.background |= background;
                state.next = now + state.interval;
                break Ok(Permit {
                    limit: self,
                    background,
                });
            }
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(100));
            state = self.wake.wait_timeout(state, wait).unwrap().0;
        };
        state.waiting[rank] -= 1;
        self.wake.notify_all();
        result
    }

    pub(super) fn slow_down(&self, status: u16, retry_after: Option<&str>) {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        if now >= state.blocked_until {
            state.strikes = state.strikes.saturating_add(1);
            state.interval = (state.interval * 2).min(MAX_INTERVAL);
        }
        let wait = retry_after.and_then(parse_retry_after).unwrap_or_else(|| {
            Duration::from_secs(30 * 2u64.pow(state.strikes.saturating_sub(1).min(4)))
        });
        if let Some(until) = now.checked_add(wait) {
            state.blocked_until = state.blocked_until.max(until);
        }
        state.last_limit = Some(now);
        eprintln!(
            "nimbra: Microsoft Graph busy ({status}); requests held for {} s",
            wait.as_secs()
        );
        self.wake.notify_all();
    }
}

fn parse_retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        (date.with_timezone(&chrono::Utc) - chrono::Utc::now())
            .to_std()
            .unwrap_or_default(),
    )
}

pub(super) struct Permit<'a> {
    limit: &'a Limit,
    background: bool,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut state = self.limit.state.lock().unwrap();
        state.active -= 1;
        if self.background {
            state.background = false;
        }
        self.limit.wake.notify_all();
    }
}
