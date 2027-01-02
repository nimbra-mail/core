//! The background fill as a job (`Backfill::start`) on a provider in memory
//! (`testing::Fake`), which holds up or fails the reading of the threads a test names: what
//! is kept and what is asked for, whatever goes wrong meanwhile. Over IMAP, see
//! `imap_mail/fill_tests.rs`.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use super::*;
use crate::mail::{Changes, Provider};
use crate::testing::{Failure, Fake};

const DAY: i64 = 24 * 60 * 60 * 1000;

/// Next to no pauses.
const FAST: Pace = Pace {
    pause: Duration::from_millis(1),
    longest_wait: Duration::from_millis(20),
    daily_bytes: None,
};

/// `count` threads, `t0` the newest, `apart` milliseconds from one to the next, added in no
/// order.
fn threads(count: usize, apart: i64) -> Arc<Fake> {
    let fake = Fake::new("me@example.com");
    let now = now_ms();
    for n in 0..count {
        let n = (n * 37) % count;
        let at = now - n as i64 * apart;
        fake.add(Fake::thread(&format!("t{n}"), &["INBOX"], at));
    }
    assert_eq!(fake.threads.lock().unwrap().len(), count);
    fake
}

fn store() -> Arc<MailStore> {
    let db = MailStore::temp();
    db.set_window(Window::Everything).unwrap();
    db
}

fn remove(db: &MailStore) {
    db.close();
    std::fs::remove_dir_all(db.path().parent().unwrap()).ok();
}

/// Waits for something the fill's thread does.
#[track_caller]
fn until(what: &str, mut is: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !is() {
        assert!(Instant::now() < deadline, "never came: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The fill's last word, once its thread ended.
#[track_caller]
fn ended(job: &Backfill) -> Progress {
    until("the end of the fill", || !job.progress().running);
    job.progress()
}

/// The threads read or tried, by number, in order.
fn read(fake: &Fake) -> Vec<usize> {
    let read = fake.threads_read();
    read.iter()
        .map(|(id, _)| id[1..].parse().unwrap())
        .collect()
}

fn sorted(mut numbers: Vec<usize>) -> Vec<usize> {
    numbers.sort_unstable();
    numbers
}

/// The threads kept with their messages, by number.
fn kept(db: &MailStore, count: usize) -> Vec<usize> {
    (0..count)
        .filter(|n| {
            let row = db.thread(&format!("t{n}")).unwrap();
            row.is_some_and(|row| row.loaded)
        })
        .collect()
}

#[test]
fn a_fill_job_takes_the_newest_threads_first_and_each_once() {
    let (fake, db) = (threads(100, 60_000), store());
    // The newest thread is held: nothing much older is read ahead of it.
    let gate = fake.gate_thread("t0");
    let job = Backfill::start(fake.clone(), db.clone(), FAST);
    gate.wait_for(1);
    std::thread::sleep(Duration::from_millis(100));
    let ahead = read(&fake);
    assert!(ahead.iter().all(|n| *n < 40), "{ahead:?}");
    gate.open();
    assert!(ended(&job).done);
    assert_eq!(kept(&db, 100), Vec::from_iter(0..100));
    let read = read(&fake);
    assert_eq!(sorted(read.clone()), Vec::from_iter(0..100));
    // Never one while one four steps newer waits.
    let mut newest_left = std::collections::BTreeSet::from_iter(0..100);
    for n in read {
        assert!(n < newest_left.first().unwrap() + 40, "t{n}");
        newest_left.remove(&n);
    }
    remove(&db);
}

/// The app is killed while a step's messages are on their way: what its files hold at that
/// moment is opened afresh, as after a crash, and a new fill reads only what they lack.
#[test]
fn a_fill_killed_in_the_middle_of_a_step_goes_on_where_it_was() {
    let (fake, db) = (threads(30, 60_000), store());
    let gate = fake.gate_thread("t15");
    let job = Backfill::start(fake.clone(), db.clone(), FAST);
    gate.wait_for(1);
    until("the first step kept", || kept(&db, 30).len() >= 10);
    assert!(db.flush(Instant::now() + Duration::from_secs(30)));
    let left = db.path().parent().unwrap().with_extension("killed");
    std::fs::create_dir_all(&left).unwrap();
    // The shared-memory file is only an index of the log: it is made again.
    for file in [FILE.to_string(), format!("{FILE}-wal")] {
        std::fs::copy(db.path().with_file_name(&file), left.join(&file)).unwrap();
    }
    job.stop();
    gate.open();
    ended(&job);
    remove(&db);

    let db = Arc::new(MailStore::open_at(&left.join(FILE), DbKey::from_bytes([3; 32])).unwrap());
    let before = kept(&db, 30);
    assert!(before.len() >= 10 && before.len() < 30, "{before:?}");
    let progress = backfill_progress(&db).unwrap();
    assert!(progress.listed && !progress.done, "{progress:?}");
    assert_eq!(progress.with_messages, before.len() as u64);
    let fake = threads(30, 60_000);
    let job = Backfill::start(fake.clone(), db.clone(), FAST);
    assert!(ended(&job).done);
    assert_eq!(kept(&db, 30), Vec::from_iter(0..30));
    let lacked: Vec<usize> = (0..30).filter(|n| !before.contains(n)).collect();
    assert_eq!(sorted(read(&fake)), lacked);
    remove(&db);
}

#[test]
fn a_paused_fill_job_reads_nothing_more_until_resumed() {
    let (fake, db) = (threads(40, 60_000), store());
    let gate = fake.gate_thread("t5");
    let job = Backfill::start(fake.clone(), db.clone(), FAST);
    gate.wait_for(1);
    job.pause();
    let asked = read(&fake);
    gate.open();
    until("the end of the step", || {
        job.progress().step_since.is_none()
    });
    // Nor woken: that is for a wait, not a pause.
    job.wake();
    std::thread::sleep(Duration::from_millis(100));
    let paused = job.progress();
    assert!(paused.running && paused.paused && !paused.done);
    assert_eq!(paused.stalled, None, "a pause is no failure");
    assert_eq!(read(&fake), asked);
    // What had come is kept.
    assert!(kept(&db, 40).contains(&5));
    job.resume();
    assert!(ended(&job).done);
    assert_eq!(kept(&db, 40), Vec::from_iter(0..40));
    assert_eq!(sorted(read(&fake)), Vec::from_iter(0..40), "each once");
    remove(&db);
}

#[test]
fn a_fill_job_stopped_in_the_middle_of_a_download_does_not_wait_for_it() {
    let (fake, db) = (threads(40, 60_000), store());
    let gate = fake.gate_thread("t5");
    let job = Backfill::start(fake.clone(), db.clone(), FAST);
    gate.wait_for(1);
    let asked = read(&fake);
    // Returns while the server has yet to answer.
    job.stop();
    assert!(job.progress().running);
    gate.open();
    assert!(!ended(&job).done);
    assert_eq!(read(&fake), asked);
    remove(&db);
}

#[test]
fn a_failing_server_is_asked_less_and_less_often_and_no_thread_is_passed_over() {
    let pace = Pace {
        pause: Duration::from_millis(20),
        longest_wait: Duration::from_millis(160),
        daily_bytes: None,
    };
    for (failure, stalled) in [
        (Failure::RateLimited, Stalled::SlowDown),
        (Failure::Offline, Stalled::Offline),
    ] {
        let (fake, db) = (threads(20, 60_000), store());
        fake.fail_thread("t0", failure, 5);
        let job = Backfill::start(fake.clone(), db.clone(), pace);
        until("the end of the fill", || {
            let now = job.progress();
            if let Some(why) = now.stalled {
                assert_eq!(why, stalled);
            }
            // Never further off than the longest wait.
            if let Some(at) = now.retry_at {
                assert!(at <= SystemTime::now() + pace.longest_wait);
            }
            !now.running
        });
        assert!(job.progress().done);
        assert_eq!(kept(&db, 20), Vec::from_iter(0..20));
        let tries: Vec<Instant> = fake
            .threads_read()
            .into_iter()
            .filter_map(|(id, at)| (id == "t0").then_some(at))
            .collect();
        let waits: Vec<Duration> = tries.windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(waits.len(), 5);
        for (wait, least) in waits.iter().zip([40, 80, 160, 160, 160]) {
            assert!(*wait >= Duration::from_millis(least), "{waits:?}");
        }
        remove(&db);
    }
}

#[test]
fn a_fill_job_stops_for_an_account_signed_out_and_passes_nothing_over() {
    let (fake, db) = (threads(20, 60_000), store());
    fake.fail_thread("t3", Failure::SignedOut, 1);
    let job = Backfill::start(fake.clone(), db.clone(), FAST);
    let last = ended(&job);
    assert_eq!(last.stalled, Some(Stalled::SignedOut));
    assert!(!last.done && last.retry_at.is_none(), "{last:?}");
    assert_eq!(kept(&db, 20), [0, 1, 2], "what came before is kept");
    let again = Backfill::start(fake.clone(), db.clone(), FAST);
    assert!(ended(&again).done);
    assert_eq!(kept(&db, 20), Vec::from_iter(0..20));
    remove(&db);
}

#[test]
fn the_days_budget_is_overshot_by_a_step_at_most_and_counts_each_byte_once() {
    let (fake, db) = (threads(100, 60_000), store());
    let pace = Pace {
        // A thousand bytes a thread, ten threads a step.
        daily_bytes: Some(25_000),
        ..FAST
    };
    let job = Backfill::start(fake.clone(), db.clone(), pace);
    until("the budget used", || {
        job.progress().stalled == Some(Stalled::DailyLimit)
    });
    let used: u64 = db.fill_bytes().unwrap().iter().map(|(_, b)| b).sum();
    assert_eq!(used, fake.downloaded.load(Ordering::SeqCst));
    assert!((25_000..=35_000).contains(&used), "{used}");
    // Woken or not, the day is waited out.
    job.wake();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(read(&fake).len() as u64 * 1_000, used);
    job.stop();
    ended(&job);
    remove(&db);
}

#[test]
fn a_window_made_shorter_during_a_download_keeps_nothing_older() {
    let (fake, db) = (threads(100, DAY), store());
    // Past the month: held while the window changes.
    let gate = fake.gate_thread("t45");
    let job = Backfill::start(fake.clone(), db.clone(), FAST);
    gate.wait_for(1);
    db.set_window(Window::OneMonth).unwrap();
    gate.open();
    assert!(ended(&job).done);
    let kept = kept(&db, 100);
    assert!((29..=32).contains(&kept.len()), "{kept:?}");
    assert_eq!(kept, Vec::from_iter(0..kept.len()));
    let (all, with) = db.counts().unwrap();
    assert_eq!((all, with), (kept.len() as u64, kept.len() as u64));
    remove(&db);
}

#[test]
fn a_thread_that_changed_during_its_download_is_read_again() {
    let (fake, db) = (threads(20, 60_000), store());
    let gate = fake.gate_thread("t4");
    let job = Backfill::start(fake.clone(), db.clone(), FAST);
    gate.wait_for(1);
    // A look for changes finds it with another snippet.
    for thread in fake.threads.lock().unwrap().iter_mut() {
        if thread.id == "t4" {
            thread.snippet = "Newer".into();
        }
    }
    *fake.changes.lock().unwrap() = Changes {
        latest: "2".into(),
        threads: vec!["t4".into()],
        ..Default::default()
    };
    sync(&*fake, &db, &[]).unwrap();
    gate.open();
    assert!(ended(&job).done);
    assert_eq!(kept(&db, 20), Vec::from_iter(0..20));
    assert_eq!(db.thread("t4").unwrap().unwrap().snippet, "Newer");
    assert_eq!(read(&fake).iter().filter(|n| **n == 4).count(), 2);
    remove(&db);
}

#[test]
fn a_thread_gone_from_the_server_is_passed_over_and_asked_for_once_a_run() {
    let (fake, db) = (threads(30, 60_000), store());
    fake.answers_every_thread.store(true, Ordering::SeqCst);
    fake.fail_thread("t2", Failure::Gone, usize::MAX);
    let job = Backfill::start(fake.clone(), db.clone(), FAST);
    assert!(ended(&job).done);
    assert_eq!(kept(&db, 30).len(), 29);
    assert_eq!(sorted(read(&fake)), Vec::from_iter(0..30), "each once");
    remove(&db);
}

// ---------------------------------------------------------------- bugs there today

/// `Busy` says nothing of the thread: the account's other requests had every place.
#[test]
fn a_busy_account_has_no_thread_passed_over() {
    // JMAP answers so for every thread of a step, Gmail's API for the first.
    for every in [true, false] {
        let (fake, db) = (threads(30, 60_000), store());
        fake.answers_every_thread.store(every, Ordering::SeqCst);
        for n in 0..10 {
            fake.fail_thread(&format!("t{n}"), Failure::Busy, 1);
        }
        let job = Backfill::start(fake.clone(), db.clone(), FAST);
        let done = ended(&job);
        assert_eq!(kept(&db, 30), Vec::from_iter(0..30), "every: {every}");
        assert_eq!(done.without_messages, 0);
        remove(&db);
    }
}

/// A whole step's threads gone from the server (a folder deleted elsewhere) are not the end:
/// older ones are still to be had.
#[test]
fn a_step_of_threads_all_gone_does_not_end_the_fill() {
    let (fake, db) = (threads(30, 60_000), store());
    let gone = (0..10).map(|n| format!("t{n}"));
    fake.empty_threads.lock().unwrap().extend(gone);
    let job = Backfill::start(fake.clone(), db.clone(), FAST);
    ended(&job);
    assert_eq!(kept(&db, 30), Vec::from_iter(10..30));
    remove(&db);
}

/// Keeps every thread as a store from before the sender checks has it, and says so: its
/// messages from "Kept before", with no `proof` but for the thread "proven".
fn kept_before(fake: &Fake, db: &MailStore, ids: &[String]) {
    for id in ids {
        let mut messages = fake.thread(id).unwrap();
        messages[0].from.name = "Kept before".into();
        if id == "proven" {
            messages[0].proof = crate::mail::Proof::Sender;
        }
        assert!(db.keep_thread(id, messages).unwrap());
    }
    db.write(|tx| {
        packed::as_before(tx)?;
        tx.execute(
            "DELETE FROM state WHERE key = ?1",
            params![INBOX_PROOF_READ],
        )?;
        Ok(())
    })
    .unwrap();
}

/// Those of `ids` that still show what was kept before. None may be without messages.
fn still_before(db: &MailStore, ids: &[String]) -> Vec<String> {
    let before = |id: &&String| {
        let row = db.thread(id).unwrap().unwrap();
        assert!(row.loaded, "{id} lost its messages");
        row.header.from.name == "Kept before"
    };
    ids.iter().filter(before).cloned().collect()
}

/// Twelve inbox threads, `t0` the newest, then one with its sender checks and one filed,
/// all kept with their messages.
fn inbox_kept() -> (Arc<Fake>, Arc<MailStore>, Vec<String>) {
    let fake = threads(12, 60_000);
    fake.fill_threads.store(5, Ordering::SeqCst);
    let now = now_ms();
    fake.add(Fake::thread("proven", &["INBOX"], now - 3 * DAY));
    fake.add(Fake::thread("filed", &["Receipts"], now - 4 * DAY));
    let db = store();
    while backfill_step(&*fake, &db).unwrap() == Step::More {}
    let mut ids: Vec<String> = (0..12).map(|n| format!("t{n}")).collect();
    ids.extend(["proven".into(), "filed".into()]);
    (fake, db, ids)
}

#[test]
fn inbox_mail_kept_before_its_sender_checks_is_read_again_once_in_place() {
    let (fake, db, ids) = inbox_kept();
    // A new store has nothing from before.
    let read = fake.threads_read().len();
    assert_eq!(backfill_step(&*fake, &db).unwrap(), Step::Done);
    assert_eq!(fake.threads_read().len(), read);
    kept_before(&fake, &db, &ids);
    // Offline, everything kept stays as it is.
    fake.offline.store(true, Ordering::SeqCst);
    assert!(backfill_step(&*fake, &db).is_err());
    assert_eq!(still_before(&db, &ids), ids);
    fake.offline.store(false, Ordering::SeqCst);
    // The newest first, a few at a time.
    assert_eq!(backfill_step(&*fake, &db).unwrap(), Step::More);
    assert_eq!(still_before(&db, &ids), ids[5..]);
    // One gone from the server meanwhile keeps what it has, and holds up nothing.
    fake.threads.lock().unwrap().retain(|t| t.id != "t6");
    while backfill_step(&*fake, &db).unwrap() == Step::More {}
    assert_eq!(still_before(&db, &ids), ["t6", "proven", "filed"]);
    // Once only, though these messages have no checks written down.
    let read = fake.threads_read().len();
    assert_eq!(backfill_step(&*fake, &db).unwrap(), Step::Done);
    assert_eq!(fake.threads_read().len(), read);
    remove(&db);
}

#[test]
fn every_kind_of_fill_reads_the_inboxs_older_mail_again() {
    for start in [
        Backfill::start,
        Backfill::start_adaptive,
        Backfill::start_eager,
    ] {
        let (fake, db, ids) = inbox_kept();
        kept_before(&fake, &db, &ids);
        let job = start(fake.clone(), db.clone(), FAST);
        ended(&job);
        assert_eq!(still_before(&db, &ids), ["proven", "filed"]);
        remove(&db);
    }
}
