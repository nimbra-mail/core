//! The faster fill (`Backfill::start_eager`) as a job on a provider in memory
//! (`testing::Fake`), which gives ten threads a step. The usual fill: `fill_tests`.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use super::backfill::{RENUMBERED_ROUNDS, RIGHT_TRIES};
use super::*;
use crate::testing::{Failure, Fake};

/// Waits kept short, but never the eager fill's own second between two tries.
const FAST: Pace = Pace {
    pause: Duration::from_millis(1),
    longest_wait: Duration::from_millis(20),
    daily_bytes: None,
};

/// `count` threads, `t0` the newest, in a store that has their rows alone.
fn listed(count: usize) -> (Arc<Fake>, Arc<MailStore>) {
    let fake = Fake::new("me@example.com");
    fake.answers_every_thread.store(true, Ordering::SeqCst);
    let now = now_ms();
    for n in 0..count {
        let at = now - n as i64 * 60_000;
        fake.add(Fake::thread(&format!("t{n}"), &["INBOX"], at));
    }
    let db = MailStore::temp();
    db.set_window(Window::Everything).unwrap();
    while !backfill_progress(&db).unwrap().listed {
        backfill_step(&*fake, &db).unwrap();
    }
    (fake, db)
}

fn remove(db: &MailStore) {
    db.close();
    std::fs::remove_dir_all(db.path().parent().unwrap()).ok();
}

#[track_caller]
fn until(what: &str, mut is: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !is() {
        assert!(Instant::now() < deadline, "never came: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[track_caller]
fn ended(job: &Backfill) -> Progress {
    until("the end of the fill", || !job.progress().running);
    job.progress()
}

/// How often each thread was asked for, by number.
fn asked(fake: &Fake, count: usize) -> Vec<usize> {
    let mut asked = vec![0; count];
    for (id, _) in fake.threads_read() {
        asked[id[1..].parse::<usize>().unwrap()] += 1;
    }
    asked
}

/// Keeps the writer busy until what it gives back is dropped.
fn jam(db: &MailStore) -> mpsc::Sender<()> {
    let (release, released) = mpsc::channel::<()>();
    db.write_soon(move |_| {
        released.recv().ok();
        Ok(())
    });
    release
}

#[test]
fn every_thread_is_kept_and_asked_for_once() {
    let (fake, db) = listed(205);
    let job = Backfill::start_eager(fake.clone(), db.clone(), FAST);
    let done = ended(&job);
    assert!(done.done, "{done:?}");
    assert_eq!((done.with_messages, done.without_messages), (205, 0));
    assert_eq!(db.counts().unwrap(), (205, 205));
    assert_eq!(asked(&fake, 205), [1; 205]);
    remove(&db);
}

#[test]
fn the_next_steps_come_while_one_is_written_but_only_so_many() {
    let (fake, db) = listed(100);
    // Held after the first step's rows were looked at, so the rest waits for the writer.
    let gate = fake.gate_thread("t0");
    let job = Backfill::start_eager(fake.clone(), db.clone(), FAST);
    gate.wait_for(1);
    // The other fetch goes on beside it, newest first.
    until("a step beside the one held", || {
        fake.threads_read().len() > 10
    });
    let release = jam(&db);
    gate.open();
    std::thread::sleep(Duration::from_millis(300));
    let read = fake.threads_read().len();
    // One being kept, and one more by each fetch, at most: beside those kept already.
    let kept = kept_now(&db);
    assert!(read <= kept + 10 * 4, "{read} read, {kept} kept");
    assert!(!job.progress().done);
    drop(release);
    assert!(ended(&job).done);
    assert_eq!(asked(&fake, 100), [1; 100]);
    remove(&db);
}

/// The threads kept with their messages, without waiting for the writer.
fn kept_now(db: &MailStore) -> usize {
    db.read_after_writes(false, |db| {
        Ok(db.query_row("SELECT count(*) FROM contents", [], |r| r.get::<_, i64>(0))?)
    })
    .unwrap() as usize
}

#[test]
fn a_pause_keeps_what_came_and_nothing_is_asked_for_twice() {
    let (fake, db) = listed(60);
    let gate = fake.gate_thread("t4");
    let job = Backfill::start_eager(fake.clone(), db.clone(), FAST);
    gate.wait_for(1);
    job.pause();
    gate.open();
    until("the end of the steps", || {
        job.progress().step_since.is_none()
    });
    let read = fake.threads_read().len();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(fake.threads_read().len(), read, "nothing while paused");
    let paused = job.progress();
    assert!(paused.running && !paused.done && paused.stalled.is_none());
    // All that came: t0 to t4 of the step held, and what the other fetch had.
    assert_eq!(db.counts().unwrap().1 as usize, read);
    assert_eq!(paused.with_messages as usize, read, "the count is right");
    job.resume();
    assert!(ended(&job).done);
    assert_eq!(asked(&fake, 60), [1; 60]);
    remove(&db);
}

/// `count` threads, in a store that has nothing of them yet.
fn unlisted(count: usize) -> (Arc<Fake>, Arc<MailStore>) {
    let (fake, db) = listed(count);
    remove(&db);
    let db = MailStore::temp();
    db.set_window(Window::Everything).unwrap();
    (fake, db)
}

/// Before it ends, the fill reads the change feed once to put its rows right. The fill at
/// the usual pace, for servers that limit what is asked, asks for nothing more.
#[test]
fn only_the_eager_fill_reads_the_change_feed_and_once() {
    let reads = |eager: bool| {
        let (fake, db) = unlisted(25);
        let start = if eager {
            Backfill::start_eager
        } else {
            Backfill::start
        };
        assert!(ended(&start(fake.clone(), db.clone(), FAST)).done);
        assert_eq!(db.counts().unwrap(), (25, 25));
        remove(&db);
        fake.feed_read.lock().unwrap().len()
    };
    assert_eq!((reads(false), reads(true)), (0, 1));
}

/// All was listed and the app quit while the messages came: the next run puts the rows
/// right too. One with nothing to download asks for nothing.
#[test]
fn a_run_that_goes_on_with_the_messages_reads_the_change_feed_and_a_later_one_does_not() {
    let (fake, db) = listed(25);
    let run = || {
        assert!(ended(&Backfill::start_eager(fake.clone(), db.clone(), FAST)).done);
        let requests = fake.requests.swap(0, Ordering::SeqCst);
        let reads = std::mem::take(&mut *fake.feed_read.lock().unwrap()).len();
        (requests, reads)
    };
    assert_eq!(run().1, 1);
    assert_eq!(db.counts().unwrap(), (25, 25));
    assert_eq!(run(), (0, 0));
    remove(&db);
}

/// The rows cannot be put right: the fill ends all the same, everything being here, after a
/// few tries with a wait before each.
#[test]
fn a_change_feed_that_cannot_be_read_does_not_keep_the_fill_from_ending() {
    for (failure, tries) in [
        (Failure::Offline, RIGHT_TRIES),
        (Failure::Busy, RIGHT_TRIES),
        (Failure::Gone, 1),
    ] {
        let (fake, db) = unlisted(25);
        *fake.feed_fails.lock().unwrap() = Some(failure);
        let done = ended(&Backfill::start_eager(fake.clone(), db.clone(), FAST));
        assert!(done.done && done.stalled.is_none(), "{done:?}");
        assert_eq!(done.with_messages, 25);
        let read = fake.feed_read.lock().unwrap().clone();
        assert_eq!(read.len(), tries);
        assert!(
            read.windows(2)
                .all(|two| two[1] - two[0] >= FAST.longest_wait)
        );
        remove(&db);
    }
}

/// Nor does a feed that no longer goes back that far: the app lists it all again.
#[test]
fn an_expired_change_feed_does_not_keep_the_fill_from_ending() {
    let (fake, db) = unlisted(25);
    *fake.latest.lock().unwrap() = crate::testing::EXPIRED.into();
    let done = ended(&Backfill::start_eager(fake.clone(), db.clone(), FAST));
    assert!(done.done, "{done:?}");
    assert_eq!(fake.feed_read.lock().unwrap().len(), 1);
    assert_eq!(
        db.history().unwrap().as_deref(),
        Some(crate::testing::EXPIRED)
    );
    remove(&db);
}

/// Paused after the fill looked whether it was, and resumed before it looks again: nothing
/// was asked for, which is not that nothing is wanted.
#[test]
fn a_pause_and_a_resume_before_anything_is_asked_for_do_not_end_it() {
    let (fake, db) = listed(25);
    let (give, given) = mpsc::channel::<Arc<Backfill>>();
    let mut job = None;
    let mut done = false;
    let act: overlap::Between = Box::new(move |point| match point {
        overlap::Point::BeforeFetching if !done => {
            job = given.recv().ok();
            job.as_ref().unwrap().pause();
        }
        overlap::Point::AfterFetching if !done => {
            job.take().unwrap().resume();
            done = true;
        }
        _ => {}
    });
    locked(&overlap::BETWEEN).push((db.path().to_path_buf(), act));
    let job = Arc::new(Backfill::start_eager(fake.clone(), db.clone(), FAST));
    give.send(job.clone()).unwrap();
    let end = ended(&job);
    locked(&overlap::BETWEEN).retain(|(path, _)| path.as_path() != db.path());
    assert!(end.done, "{end:?}");
    assert_eq!((end.with_messages, end.without_messages), (25, 0));
    assert_eq!(asked(&fake, 25), [1; 25]);
    remove(&db);
}

/// The thread of a folder numbered anew is asked for again once nothing else is wanted and
/// the server was looked at again; twice at most, and never by the fill at the usual pace.
#[test]
fn threads_of_a_folder_numbered_anew_are_asked_for_again_but_not_for_ever() {
    let fill = |eager: bool, times: usize| {
        let (fake, db) = unlisted(25);
        fake.fail_thread("t3", Failure::Renumbered, times);
        let start = if eager {
            Backfill::start_eager
        } else {
            Backfill::start
        };
        let done = ended(&start(fake.clone(), db.clone(), FAST));
        assert!(done.done, "{done:?}");
        remove(&db);
        let looks = fake.feed_read.lock().unwrap().len();
        (asked(&fake, 25)[3], done.with_messages, looks)
    };
    assert_eq!(fill(true, 1), (2, 25, 1));
    assert_eq!(fill(true, 2), (3, 25, 2));
    assert_eq!(
        fill(true, usize::MAX),
        (1 + RENUMBERED_ROUNDS, 24, RENUMBERED_ROUNDS)
    );
    assert_eq!(fill(false, 1), (1, 24, 0));
}

#[test]
fn a_thread_that_keeps_changing_is_asked_for_once_a_second() {
    let (fake, db) = listed(1);
    let pace = Pace {
        longest_wait: Duration::from_secs(5),
        ..FAST
    };
    let mut gate = fake.gate_thread("t0");
    let job = Backfill::start_eager(fake.clone(), db.clone(), pace);
    for n in 0..2 {
        gate.wait_for(1);
        let next = fake.gate_thread("t0");
        db.write(move |tx| {
            tx.execute("UPDATE threads SET snippet = ?1", [format!("newer {n}")])?;
            Ok(())
        })
        .unwrap();
        let answered = Instant::now();
        gate.open();
        next.wait_for(1);
        let waited = answered.elapsed();
        assert!(waited >= Duration::from_millis(950), "{waited:?}");
        assert!(!job.progress().done);
        gate = next;
    }
    gate.open();
    assert!(ended(&job).done);
    assert_eq!(db.counts().unwrap(), (1, 1));
    remove(&db);
}

/// Another step still on its way does not let it go round without a wait.
#[test]
fn a_step_that_kept_nothing_is_not_asked_for_again_beside_another() {
    let (fake, db) = listed(40);
    let (first, second) = (fake.gate_thread("t0"), fake.gate_thread("t15"));
    let third = fake.gate_thread("t25");
    let job = Backfill::start_eager(fake.clone(), db.clone(), FAST);
    first.wait_for(1);
    second.wait_for(1);
    db.write(|tx| {
        let newest = "SELECT rowid FROM threads ORDER BY timestamp_ms DESC LIMIT 10";
        let change = format!("UPDATE threads SET snippet = 'newer' WHERE rowid IN ({newest})");
        tx.execute(&change, [])?;
        Ok(())
    })
    .unwrap();
    first.open();
    third.wait_for(1);
    std::thread::sleep(Duration::from_millis(200));
    third.open();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(asked(&fake, 40)[..10], [1; 10]);
    second.open();
    assert!(ended(&job).done);
    assert_eq!(db.counts().unwrap(), (40, 40));
    remove(&db);
}

#[test]
fn whole_steps_gone_or_busy_do_not_end_it_and_only_the_gone_are_passed_over() {
    let (fake, db) = listed(60);
    let gone = (0..20).map(|n| format!("t{n}"));
    fake.empty_threads.lock().unwrap().extend(gone);
    for n in 20..40 {
        fake.fail_thread(&format!("t{n}"), Failure::Busy, 1);
    }
    let job = Backfill::start_eager(fake.clone(), db.clone(), FAST);
    let done = ended(&job);
    assert!(done.done, "{done:?}");
    assert_eq!((done.with_messages, done.without_messages), (40, 20));
    let asked = asked(&fake, 60);
    assert_eq!(asked[..20], [1; 20]);
    assert_eq!(asked[20..40], [2; 20]);
    remove(&db);
}

#[test]
fn after_trouble_it_goes_a_step_at_a_time() {
    let (fake, db) = listed(60);
    fake.fail_thread("t0", Failure::Offline, 1);
    let gate = fake.gate_thread("t45");
    let job = Backfill::start_eager(fake.clone(), db.clone(), FAST);
    gate.wait_for(1);
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        asked(&fake, 60)[50..].iter().all(|n| *n == 0),
        "no step beside it"
    );
    gate.open();
    assert!(ended(&job).done);
    assert_eq!(db.counts().unwrap(), (60, 60));
    remove(&db);
}

/// The usual fill and the faster one alike.
#[test]
fn a_pause_never_ends_a_rate_limits_wait() {
    for start in [Backfill::start, Backfill::start_eager] {
        let (fake, db) = listed(20);
        fake.rate_limited.store(true, Ordering::SeqCst);
        let pace = Pace {
            pause: Duration::from_millis(500),
            longest_wait: Duration::from_millis(1_000),
            daily_bytes: None,
        };
        let job = start(fake.clone(), db.clone(), pace);
        until("the server's word to slow down", || {
            job.progress().stalled == Some(Stalled::SlowDown)
        });
        fake.rate_limited.store(false, Ordering::SeqCst);
        let limited = Instant::now();
        let requests = fake.requests.load(Ordering::SeqCst);
        for _ in 0..5 {
            job.pause();
            std::thread::sleep(Duration::from_millis(20));
            job.resume();
            std::thread::sleep(Duration::from_millis(20));
        }
        while fake.requests.load(Ordering::SeqCst) == requests {
            assert!(limited.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(2));
        }
        let waited = limited.elapsed();
        assert!(waited >= Duration::from_millis(900), "{waited:?}");
        assert!(ended(&job).done);
        remove(&db);
    }
}

#[test]
fn the_days_budget_is_counted_once_whatever_is_under_way() {
    let (fake, db) = listed(200);
    let before = fake.downloaded.load(Ordering::SeqCst);
    let pace = Pace {
        // A thousand bytes a thread.
        daily_bytes: Some(45_000),
        ..FAST
    };
    let job = Backfill::start_eager(fake.clone(), db.clone(), pace);
    until("the budget used", || {
        job.progress().stalled == Some(Stalled::DailyLimit)
    });
    let used: u64 = db.fill_bytes().unwrap().iter().map(|(_, b)| b).sum();
    assert_eq!(used, fake.downloaded.load(Ordering::SeqCst) - before);
    // Past it by the steps under way at most.
    assert!((45_000..=45_000 + 40_000).contains(&used), "{used}");
    // What was fetched was kept, and the app told so.
    assert_eq!(db.counts().unwrap().1 * 1_000, used);
    assert_eq!(job.progress().with_messages * 1_000, used);
    job.stop();
    ended(&job);
    remove(&db);
}

#[test]
fn stopped_or_signed_out_it_ends_and_is_not_done() {
    let (fake, db) = listed(60);
    let gate = fake.gate_thread("t25");
    let job = Backfill::start_eager(fake.clone(), db.clone(), FAST);
    gate.wait_for(1);
    job.stop();
    gate.open();
    assert!(!ended(&job).done);
    let read = fake.threads_read().len();
    assert!(read < 60, "{read}");
    fake.fail_thread("t59", Failure::SignedOut, 1);
    let job = Backfill::start_eager(fake.clone(), db.clone(), FAST);
    let last = ended(&job);
    assert_eq!(last.stalled, Some(Stalled::SignedOut));
    assert!(!last.done && last.retry_at.is_none(), "{last:?}");
    assert_eq!(last.without_messages, 1);
    remove(&db);
}

#[test]
fn threads_a_step_stopped_short_of_are_asked_for_next() {
    let (fake, db) = listed(60);
    // Each step ends at the first thread that fails, the rest of it not asked for.
    fake.answers_every_thread.store(false, Ordering::SeqCst);
    fake.fail_thread("t3", Failure::Gone, 1);
    let job = Backfill::start_eager(fake.clone(), db.clone(), FAST);
    let done = ended(&job);
    assert!(done.done, "{done:?}");
    assert_eq!((done.with_messages, done.without_messages), (59, 1));
    assert_eq!(asked(&fake, 60), [1; 60]);
    // Before the threads two steps older.
    let read = fake.threads_read();
    let place = |n: usize| read.iter().position(|(id, _)| *id == format!("t{n}"));
    assert!((4..10).all(|n| place(n) < place(40)));
    remove(&db);
}
