//! How one step of the background fill goes about it over IMAP: how much it asks the
//! server, what it keeps when it is cut short, and what the change feed says of the mail
//! indexed on the way. Against the scripted server (`dove`); `fill_tests` has the fill end
//! to end.

use super::dove::{Does, Dove, DoveRunning, Setup};
use super::exchange_tests::Mail;
use super::*;
use crate::mailstore::{MailStore, Window};

const SIZES: &str = "(UID RFC822.SIZE)";
const ROWS: &str = "BODY.PEEK[TEXT]<0.2048>";

/// Message `name` at `uid`, `minutes` ago, answering `answers`.
fn letter(uid: u32, name: &str, minutes: u32, answers: Option<&str>) -> Mail {
    let at = chrono::Utc::now() - chrono::Duration::minutes(minutes.into());
    let mut mail = Mail::new(uid, false, "", "", "", "");
    let answers = answers.map_or(String::new(), |to| {
        format!("In-Reply-To: <{to}@x>\r\nReferences: <{to}@x>\r\n")
    });
    mail.internal_date = at.format("%d-%b-%Y %H:%M:%S +0000").to_string();
    mail.raw = format!(
        "From: Bea <bea@example.org>\r\nTo: ana@example.com\r\nSubject: About {name}\r\n\
         Date: {}\r\nMessage-ID: <{name}@x>\r\n{answers}\r\nText of ({name}).\r\n",
        at.format("%a, %d %b %Y %H:%M:%S +0000")
    );
    mail
}

/// `count` conversations, `m0` the newest, ten minutes apart, in the inbox, each answered
/// from Sent (`r0`, `r1`…) `later` minutes after.
fn answered(count: u32, later: u32) -> (DoveRunning, Client, Arc<MailStore>) {
    let ago = |n: u32| later + n * 10 + 10;
    let oldest_first = || (0..count).rev().zip(1..);
    let inbox = oldest_first().map(|(n, uid)| letter(uid, &format!("m{n}"), ago(n), None));
    let sent = oldest_first().map(|(n, uid)| {
        letter(
            uid,
            &format!("r{n}"),
            ago(n) - later,
            Some(&format!("m{n}")),
        )
    });
    let drafts = vec![letter(1, "draft", 5, None)];
    let mail = vec![
        ("INBOX", inbox.collect()),
        ("Sent", sent.collect()),
        ("Drafts", drafts),
    ];
    let dove = Dove::start(Setup::default(), mail);
    let client = dove.client();
    let db = MailStore::temp();
    db.set_window(Window::Everything).unwrap();
    client.keep_listed_in(&db);
    (dove, client, db)
}

fn remove(db: &MailStore) {
    db.close();
    std::fs::remove_dir_all(db.path().parent().unwrap()).ok();
}

fn id(n: u32) -> String {
    thread_id(&format!("<m{n}@x>"))
}

/// A page of All Mail, as the fill asks for it.
fn page(client: &Client, from: Option<&str>) -> (Vec<Summary>, Option<String>) {
    crate::quota::background(|| client.threads_page(View::AllMail, None, 500, from)).unwrap()
}

/// The first page listed, and a thread fetched: every folder a step looks in is indexed.
fn settled_in(client: &Client) {
    page(client, None);
    let first = crate::quota::background(|| client.threads(&[id(0)]));
    assert_eq!(came(&first), [true]);
}

/// The commands sent since `from` with `what` in them.
fn asked(dove: &Dove, from: usize, what: &str) -> usize {
    let log = dove.log();
    log[from..]
        .iter()
        .filter(|asked| asked.command.contains(what))
        .count()
}

/// Whether each thread's messages came, both of them.
fn came(threads: &[Result<Vec<Message>>]) -> Vec<bool> {
    threads
        .iter()
        .map(|thread| thread.as_ref().is_ok_and(|messages| messages.len() == 2))
        .collect()
}

#[test]
fn a_step_asks_for_each_folders_messages_together_and_never_their_sizes() {
    let (dove, client, db) = answered(200, 5);
    settled_in(&client);
    let ids: Vec<String> = (0..200).map(id).collect();
    let from = dove.log().len();
    let all = crate::quota::background(|| client.threads(&ids));
    assert!(came(&all).iter().all(|came| *came) && all.len() == 200);
    assert_eq!(asked(&dove, from, BODIES), 2);
    assert_eq!(asked(&dove, from, SIZES), 0, "known since they were listed");
    assert!(dove.log().len() - from <= 4, "{:?}", &dove.log()[from..]);
    remove(&db);
}

/// An index kept by a version that did not keep the sizes is taken up as it is.
#[test]
fn sizes_an_older_index_lacks_are_asked_for_once() {
    let (dove, client, db) = answered(20, 5);
    page(&client, None);
    let mut state = client.state.lock().unwrap();
    for entry in state
        .folders
        .values_mut()
        .flat_map(|k| k.messages.values_mut())
    {
        assert!(entry.size.is_some());
        entry.size = None;
    }
    let old = serde_json::to_string(&*state).unwrap();
    assert!(!old.contains("\"size\""));
    *state = serde_json::from_str(&old).unwrap();
    assert_eq!(state.format, INDEX_FORMAT);
    drop(state);
    let ids: Vec<String> = (0..20).map(id).collect();
    for sizes in [2, 0] {
        let from = dove.log().len();
        let all = crate::quota::background(|| client.threads(&ids));
        assert!(came(&all).iter().all(|came| *came));
        assert_eq!(asked(&dove, from, SIZES), sizes, "one a folder, then none");
        assert_eq!(asked(&dove, from, BODIES), 2);
    }
    remove(&db);
}

/// A folder numbered anew once the step read its UIDs, and looked at again by the app
/// meanwhile: those UIDs name other messages now.
#[test]
fn a_folder_renumbered_during_a_step_never_gives_another_message() {
    let (dove, client, db) = answered(20, 5);
    page(&client, None);
    let ids: Vec<String> = (0..20).map(id).collect();
    let gate = dove.gate(BODIES);
    std::thread::scope(|scope| {
        let step = scope.spawn(|| crate::quota::background(|| client.threads(&ids)));
        gate.wait_for(1);
        // The inbox's messages are on their way; Sent's are next.
        let mut held = dove.log();
        held.retain(|asked| !asked.bodies().is_empty());
        let folders: Vec<_> = held.iter().map(|asked| asked.folder.as_deref()).collect();
        assert_eq!(folders, [Some("INBOX")], "which folder is asked first");
        let mut sent: Vec<Mail> = (0..20)
            .map(|n| letter(n + 1, &format!("r{n}"), n * 10 + 10, Some(&format!("m{n}"))))
            .collect();
        sent.sort_by_key(|mail| mail.uid);
        dove.renumber("Sent", 900, sent);
        client
            .with(true, |c| {
                client.sync_folder(c, &Folder::own("Sent", Role::Sent))
            })
            .unwrap();
        let known = client.state.lock().unwrap().folders["Sent"].uid_validity;
        assert_eq!(known, 900, "the app knows the new numbers");
        gate.open();
        for (n, thread) in step.join().unwrap().into_iter().enumerate() {
            match thread {
                Err(error) => assert!(
                    crate::mail::is_gone(&error),
                    "thread {n} failed with other than gone: {error:#}"
                ),
                Ok(messages) => {
                    for message in messages {
                        let own = [format!("<m{n}@x>"), format!("<r{n}@x>")];
                        assert!(
                            own.contains(&message.message_id),
                            "FOREIGN MESSAGE: thread {n} was given {}",
                            message.message_id
                        );
                    }
                }
            }
        }
    });
    // The next step has them, by their new numbers.
    let all = crate::quota::background(|| client.threads(&ids));
    let failed: Vec<String> = all
        .iter()
        .enumerate()
        .filter_map(|(n, thread)| match thread {
            Ok(messages) if messages.len() == 2 => None,
            Ok(messages) => Some(format!("{n}: {} messages", messages.len())),
            Err(error) => Some(format!("{n}: {error:#}")),
        })
        .collect();
    assert_eq!(failed, Vec::<String>::new(), "the next step is incomplete");
    remove(&db);
}

/// Opening a conversation goes by the numbers its UIDs were read with, too.
#[test]
fn a_conversations_copies_carry_the_numbers_they_were_read_with() {
    let (dove, client, db) = answered(3, 5);
    page(&client, None);
    let folders = client.known_folders().unwrap();
    let (copies, numbers) = client.numbered_copies_in(&folders, &id(0));
    let renumbered = vec![letter(3, "other", 10, None)];
    dove.renumber("INBOX", 900, renumbered.clone());
    dove.renumber("Sent", 900, renumbered);
    for folder in [
        Folder::own("INBOX", Role::Inbox),
        Folder::own("Sent", Role::Sent),
    ] {
        client
            .with(true, |c| client.sync_folder(c, &folder))
            .unwrap();
    }
    let error = client.read_copies(copies, &numbers).err().unwrap();
    assert!(crate::mail::is_gone(&error), "{error:#}");
    remove(&db);
}

/// More messages than one request takes (`UIDS_AT_ONCE`), paused after the first: what came
/// is given, and is not lost to the pause.
#[test]
fn a_paused_step_gives_the_threads_that_came() {
    // Of the first 100, both messages come with the first request of each folder.
    let (dove, client, db) = answered(300, 5);
    let (rows, _) = page(&client, None);
    assert_eq!(rows.len(), 300);
    let ids: Vec<String> = (0..300).map(id).collect();
    let hold = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // INBOX in two requests, then Sent in two: held at Sent's second.
    let gate = crate::testing::Gate::new();
    dove.rule_after(3, BODIES, 1, super::dove::Does::Gate(gate.clone()));
    let before = client.downloaded();
    let all = std::thread::scope(|scope| {
        let step = scope.spawn(|| crate::quota::background_unless(&hold, || client.threads(&ids)));
        gate.wait_for(1);
        hold.store(true, Ordering::SeqCst);
        // Its connection goes, so that the request is asked again, and is not.
        dove.rule(BODIES, 0, super::dove::Does::DropBefore);
        gate.open();
        step.join().unwrap()
    });
    assert_eq!(all.len(), 300);
    assert!(
        came(&all).iter().all(|came| *came),
        "a request sent finishes"
    );

    // Held from the start of the second folder.
    hold.store(false, Ordering::SeqCst);
    let gate = dove.gate(BODIES);
    let asked_before = dove.bodies_asked().len();
    let all = std::thread::scope(|scope| {
        let step = scope.spawn(|| crate::quota::background_unless(&hold, || client.threads(&ids)));
        gate.wait_for(1);
        hold.store(true, Ordering::SeqCst);
        gate.open();
        step.join().unwrap()
    });
    assert_eq!(
        dove.bodies_asked().len() - asked_before,
        UIDS_AT_ONCE,
        "no more asked for"
    );
    assert!(
        all.iter()
            .all(|t| t.as_ref().is_err_and(|e| e.is::<crate::quota::Held>()))
    );
    assert!(client.downloaded() > before, "what came is counted");
    remove(&db);
}

/// The connection lost for good in the middle: the threads whose messages had come are
/// given, and only the others fail, each as offline.
#[test]
fn a_step_cut_off_gives_the_threads_that_came() {
    let (dove, client, db) = answered(300, 5);
    page(&client, None);
    let ids: Vec<String> = (0..300).map(id).collect();
    // Sent's second request, both times it is tried.
    dove.rule_after(3, BODIES, 2, super::dove::Does::DropAfter(700));
    let all = crate::quota::background(|| client.threads(&ids));
    let came = came(&all);
    let count = came.iter().filter(|came| **came).count();
    assert_eq!(count, UIDS_AT_ONCE, "those of its first");
    for thread in all.iter().filter(|thread| thread.is_err()) {
        assert!(thread.as_ref().is_err_and(|e| e.is::<Offline>()));
    }
    // None was asked for twice but those that did not come.
    let twice = dove.bodies_asked().len() - 600;
    assert_eq!(twice, 300 - UIDS_AT_ONCE);
    remove(&db);
}

/// What came of an answer cut off counts as downloaded: the server counts it.
#[test]
fn an_answer_cut_off_counts_as_downloaded() {
    let (dove, client, db) = answered(20, 5);
    settled_in(&client);
    let ids: Vec<String> = (0..20).map(id).collect();
    let took = || {
        let before = client.downloaded();
        let all = crate::quota::background(|| client.threads(&ids));
        assert!(came(&all).iter().all(|came| *came));
        client.downloaded() - before
    };
    let mail = took();
    dove.rule(BODIES, 1, super::dove::Does::DropAfter(700));
    assert_eq!(took(), mail + 700);
    remove(&db);
}

/// After its first page the fill indexes ahead, and lists what is there: no command a page.
#[test]
fn the_pages_after_the_second_need_no_network() {
    let (dove, client, db) = answered(1800, 5);
    let (first, next) = page(&client, None);
    let (second, next) = page(&client, next.as_deref());
    // Indexing ahead ends by the clock (`AHEAD_FOR`): on a slow machine it takes more goes.
    let folders = client.known_folders().unwrap();
    let shown: Vec<Folder> = folders
        .into_iter()
        .filter(|folder| matches!(folder.role, Role::Inbox | Role::Sent))
        .collect();
    while client
        .state
        .lock()
        .unwrap()
        .folders
        .values()
        .any(|k| !k.whole())
    {
        let ahead = || client.index_ahead(&shown, i64::MIN, &mut false);
        crate::quota::background(ahead).unwrap();
    }
    let from = dove.log().len();
    let (third, next) = page(&client, next.as_deref());
    let (fourth, next) = page(&client, next.as_deref());
    assert_eq!(dove.log().len(), from, "{:?}", &dove.log()[from..]);
    assert_eq!(next, None);
    let rows = [first, second, third, fourth].concat();
    let listed: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    let newest_first: Vec<String> = (0..1800).map(id).collect();
    assert_eq!(listed, newest_first);
    assert!(rows.iter().all(|row| row.message_count == 2));
    // Nothing given was changed by what was found after it: nothing to tell.
    let told = client.state.lock().unwrap().log.len();
    assert!(told <= 500, "{told} told of 1800");
    remove(&db);
}

/// A reply found further back than the page its conversation was listed on: the row given
/// counts one more, and the feed says so.
#[test]
fn a_reply_found_after_its_row_was_given_is_told() {
    let (_dove, client, db) = answered(700, 5);
    // The inbox alone, listed all the way: rows of one message each.
    let mut rows = Vec::new();
    let mut next = None;
    loop {
        let (page, more) = client
            .threads_page(View::Inbox, None, 200, next.as_deref())
            .unwrap();
        rows.extend(page);
        if more.is_none() {
            break;
        }
        next = more;
    }
    assert_eq!(rows.len(), 700);
    let short: HashSet<String> = rows
        .iter()
        .filter(|row| row.message_count == 1)
        .map(|row| row.id.clone())
        .collect();
    assert!(short.len() > 500);
    let since = client.state.lock().unwrap().point().to_string();
    let (_, next) = page(&client, None);
    page(&client, next.as_deref());
    let told: HashSet<String> = client
        .history(&since)
        .unwrap()
        .threads
        .into_iter()
        .collect();
    let missed = short.difference(&told).count();
    assert_eq!(missed, 0, "rows left with the wrong count");
    remove(&db);
}

/// What changes in a folder while older messages of it are on their way stands.
#[test]
fn a_message_read_while_older_ones_are_indexed_stays_read() {
    let (dove, client, db) = answered(300, 5);
    let inbox = Folder::own("INBOX", Role::Inbox);
    client.threads_page(View::Inbox, None, 50, None).unwrap();
    let seen = |client: &Client| {
        let state = client.state.lock().unwrap();
        let known = &state.folders["INBOX"];
        (known.messages.len(), known.messages[&300].seen)
    };
    assert_eq!(seen(&client), (FIRST, false));
    let gate = dove.gate(ROWS);
    std::thread::scope(|scope| {
        let older = scope.spawn(|| {
            crate::quota::background(|| client.with(true, |c| client.extend_folder(c, &inbox)))
        });
        gate.wait_for(1);
        let read = Relabel::of(&id(0), &[], &["UNREAD"]);
        assert_eq!(client.state.lock().unwrap().seen_now(&[read]).len(), 1);
        gate.open();
        assert!(older.join().unwrap().unwrap());
    });
    assert_eq!(seen(&client), (FIRST + MORE, true));
    remove(&db);
}

#[test]
fn a_step_is_cut_by_bytes_and_shared_between_accounts() {
    assert_eq!(step_bytes(0), RAWS_A_STEP);
    assert_eq!(step_bytes(1), RAWS_A_STEP);
    assert_eq!(step_bytes(8), 4 * 1024 * 1024);
    assert_eq!(step_bytes(100), RAWS_AT_LEAST);
    let within = |threads: &[usize], most| super::within(threads.iter().copied(), most);
    assert_eq!(within(&[3, 3, 3, 3], 10), 3);
    assert_eq!(within(&[30, 3], 10), 1, "the first always");
    assert_eq!(within(&[0, 30, 3], 10), 1);
    assert_eq!(within(&[], 10), 0);
    let many: Vec<(u32, usize)> = (1..=600).map(|uid| (uid, 10)).collect();
    assert_eq!(one_request(&many, 5000), 250, "as many as servers take");
    assert_eq!(one_request(&many, 95), 9);
    assert_eq!(one_request(&[(1, 500), (2, 1)], 95), 1, "a large one alone");
}

/// Whoever waits for the connection waits about a second at most, down to 2 Mbit/s.
#[test]
fn requests_are_as_large_as_come_within_a_second() {
    let settle = |bytes_a_second: f64| {
        let mut most = REQUEST_FIRST;
        for _ in 0..10 {
            let took = Duration::from_secs_f64(most as f64 / bytes_a_second);
            most = next_request(most, most, took);
        }
        (most, most as f64 / bytes_a_second)
    };
    assert_eq!(settle(100e6).0, REQUEST_MOST);
    assert_eq!(settle(250e3).0, REQUEST_LEAST);
    for speed in [270e3, 1e6, 3e6, 10e6, 100e6] {
        assert!(settle(speed).1 <= 1.0, "{speed}");
    }
    // A step's few last messages say nothing of the line.
    let few = next_request(REQUEST_FIRST, 1000, Duration::from_millis(1));
    assert_eq!(few, REQUEST_FIRST);
}

/// Waits until `count` hold or wait for the client's background connection.
fn wait_in_line(client: &Client, count: u64) {
    let began = Instant::now();
    while client.background.asked() < count {
        assert!(began.elapsed() < Duration::from_secs(20), "never in line");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Reads a message of Drafts ahead of the reader while `fill` has a request (`held`)
/// under way, and checks it is what the server is asked for next.
fn read_ahead_goes_next(held: &str, fill: impl Fn(&Client, &[String]) + Sync) {
    let (dove, client, db) = answered(1800, 5);
    settled_in(&client);
    let ids: Vec<String> = (0..300).map(id).collect();
    let validity = client.state.lock().unwrap().folders["Drafts"].uid_validity;
    let key = message_key("Drafts", validity, 1);
    let gate = dove.gate(held);
    std::thread::scope(|scope| {
        let (client, fill, ids) = (&client, &fill, &ids);
        let filling = scope.spawn(move || fill(client, ids));
        gate.wait_for(1);
        let from = dove.log().len();
        let ahead = scope.spawn(move || crate::quota::background(|| client.raw(&key)));
        // The fill has it, and the read-ahead is next.
        wait_in_line(client, 2);
        gate.open();
        ahead.join().unwrap().ok();
        filling.join().unwrap();
        let log = dove.log();
        let next = log[from..]
            .iter()
            .map(|asked| &asked.command)
            .collect::<Vec<_>>();
        assert!(next[0].contains("Drafts"), "{next:?}");
        assert!(next.len() > 3, "the fill had more to ask for: {next:?}");
    });
    remove(&db);
}

/// The first page comes once there are enough messages for it, not the whole mailbox.
#[test]
fn the_fills_first_page_indexes_little_more_than_it_lists() {
    let (_dove, client, db) = answered(1800, 5);
    assert_eq!(page(&client, None).0.len(), 500);
    let state = client.state.lock().unwrap();
    let indexed: usize = state.folders.values().map(|k| k.messages.len()).sum();
    assert!((1000..=2000).contains(&indexed), "{indexed} of 3600");
    drop(state);
    remove(&db);
}

#[test]
fn reading_ahead_waits_for_one_request_of_the_fills_bodies() {
    read_ahead_goes_next(BODIES, |client, ids| {
        let all = crate::quota::background(|| client.threads(ids));
        assert_eq!(all.len(), 300);
    });
}

#[test]
fn reading_ahead_waits_for_one_request_of_the_fills_listing() {
    read_ahead_goes_next(ROWS, |client, _| {
        let from = PageFrom::after(&page(client, None).0[499], View::AllMail);
        page(client, Some(&from));
    });
}

/// Gmail and Microsoft limit what an account asks for: no more a step than before.
#[test]
fn gmail_and_microsoft_are_asked_for_no_more_a_step() {
    let on = |imap: &str, smtp: &str| {
        let servers = Servers {
            username: "ana@example.com".into(),
            imap: crate::servers::Server::new(imap, 993, Security::Tls),
            smtp: crate::servers::Server::new(smtp, 587, Security::StartTls),
        };
        let password = Credential::Password("pass".into());
        let client = Client::new("a1".into(), "ana@example.com".into(), servers, password);
        let freely = crate::quota::background(|| client.fills_freely());
        (client.fill_threads(), freely)
    };
    assert_eq!(on("imap.gmail.com", "smtp.gmail.com"), (50, false));
    assert_eq!(
        on("outlook.office365.com", "smtp.office365.com"),
        (10, false)
    );
    assert_eq!(on("imap.example.com", "smtp.example.com"), (500, true));
}

/// Indexes the inbox one batch further back, its older UIDs kept in `older` in between.
fn batch(client: &Client, older: &mut HashMap<String, Older>) -> bool {
    let inbox = [Folder::own("INBOX", Role::Inbox)];
    crate::quota::background(|| client.index_next(&inbox, i64::MIN, older)).unwrap()
}

/// The inbox's UIDs from 1 to `count` that are not indexed.
fn not_indexed(client: &Client, count: u32) -> Vec<u32> {
    let state = client.state.lock().unwrap();
    let known = &state.folders["INBOX"];
    assert!(known.whole());
    (1..=count)
        .filter(|uid| !known.messages.contains_key(uid))
        .collect()
}

/// The rows of a batch lost with the connection: the batch is asked for again, not passed
/// over.
#[test]
fn a_batch_whose_rows_were_lost_is_indexed_all_the_same() {
    let (dove, client, db) = answered(1800, 5);
    let inbox = Folder::own("INBOX", Role::Inbox);
    client
        .with(true, |c| client.sync_folder(c, &inbox))
        .unwrap();
    let mut older = HashMap::new();
    client.ahead_batch.store(UIDS_AT_ONCE, Ordering::Relaxed);
    assert!(batch(&client, &mut older));
    assert!(
        older["INBOX"].uids.len() > UIDS_AT_ONCE,
        "several batches known"
    );
    dove.rule(ROWS, 1, Does::DropAfter(700));
    while batch(&client, &mut older) {}
    assert_eq!(not_indexed(&client, 1800), Vec::<u32>::new());
    remove(&db);
}

/// The index forgotten between two batches, and begun again from the newest.
#[test]
fn an_index_begun_again_between_two_batches_has_no_gap() {
    let (_dove, client, db) = answered(1800, 5);
    let inbox = Folder::own("INBOX", Role::Inbox);
    let look = || {
        client
            .with(true, |c| client.sync_folder(c, &inbox))
            .unwrap()
    };
    look();
    let mut older = HashMap::new();
    client.ahead_batch.store(UIDS_AT_ONCE, Ordering::Relaxed);
    assert!(batch(&client, &mut older) && batch(&client, &mut older));
    assert!(!older["INBOX"].uids.is_empty());
    client.forget_rows();
    look();
    while batch(&client, &mut older) {}
    assert_eq!(not_indexed(&client, 1800), Vec::<u32>::new());
    remove(&db);
}

/// A folder numbered anew is told apart from mail that went, and is looked at with the next
/// look for changes, though it is one of those looked at now and then: the threads can then
/// be had.
#[test]
fn threads_of_a_renumbered_folder_are_said_so_and_come_after_the_next_look() {
    let filed = |n: u32| letter(20 - n, &format!("m{n}"), n * 10 + 10, None);
    let mail = vec![("Archive", (0..20).rev().map(filed).collect())];
    let dove = Dove::start(Setup::default(), mail);
    let client = dove.client();
    page(&client, None);
    let ids: Vec<String> = (0..20).map(id).collect();
    let threads = || crate::quota::background(|| client.threads(&ids));
    assert!(
        threads()
            .iter()
            .all(|t| t.as_ref().is_ok_and(|m| m.len() == 1))
    );
    let since = client.state.lock().unwrap().point().to_string();
    client.history(&since).unwrap();
    let mail = dove.folders.lock().unwrap()["Archive"].clone();
    dove.renumber("Archive", 900, mail);
    let told = |e: &anyhow::Error| e.is::<crate::mail::Renumbered>() && crate::mail::is_gone(e);
    assert!(threads().iter().all(|t| t.as_ref().is_err_and(told)));
    let one = crate::quota::background(|| client.thread(&ids[0]));
    assert!(one.is_err_and(|error| told(&error)), "read by itself");
    client.history(&since).unwrap();
    assert!(
        threads()
            .iter()
            .all(|t| t.as_ref().is_ok_and(|m| m.len() == 1))
    );
}

/// 40 conversations of one message each, of 500 kB, and what a step gives of them.
fn heavy(sizes: Option<u32>) -> (DoveRunning, Client, Vec<String>) {
    let inbox = (0..40).rev().zip(1..).map(|(n, uid)| {
        let mut mail = letter(uid, &format!("m{n}"), n * 10 + 10, None);
        mail.raw
            .push_str(&format!("{}\r\n", "x".repeat(98)).repeat(5_000));
        mail
    });
    let dove = Dove::start(Setup::default(), vec![("INBOX", inbox.collect())]);
    dove.rule("RFC822.SIZE", usize::MAX, Does::Sizes(sizes));
    let client = dove.client();
    client.threads_page(View::Inbox, None, 50, None).unwrap();
    (dove, client, (0..40).map(id).collect())
}

fn all_came(threads: &[Result<Vec<Message>>]) -> bool {
    let one = |thread: &Result<Vec<Message>>| thread.as_ref().is_ok_and(|m| m.len() == 1);
    !threads.is_empty() && threads.iter().all(one)
}

/// What came all the same is given; from then on a step goes by what comes.
#[test]
fn a_step_ends_by_what_came_when_the_sizes_said_are_too_small() {
    let (dove, client, ids) = heavy(Some(1));
    let all = crate::quota::background(|| client.threads(&ids));
    assert!(all_came(&all) && all.len() == 40);
    let from = dove.bodies_asked().len();
    let all = crate::quota::background(|| client.threads(&ids));
    let few = RAWS_A_STEP / 500_000 + 2;
    assert!(all_came(&all) && all.len() <= few, "{}", all.len());
    assert_eq!(dove.bodies_asked().len() - from, all.len());
}

#[test]
fn messages_of_no_known_size_count_as_large_ones() {
    let (dove, client, ids) = heavy(None);
    let all = crate::quota::background(|| client.threads(&ids));
    let few = RAWS_A_STEP / 500_000 + 2;
    assert!(all_came(&all) && all.len() <= few, "{}", all.len());
    assert_eq!(dove.bodies_asked().len(), all.len());
    let unknown = Wanted {
        folder: 0,
        uid: 1,
        size: None,
        slim: None,
    };
    assert_eq!(unknown.bytes(), SLIM_FROM);
}

/// 250 inbox messages with an HTML version, every preview owed.
fn owed() -> (DoveRunning, Client) {
    let inbox = (0..250).rev().zip(1..).map(|(n, uid)| {
        let mut mail = letter(uid, &format!("m{n}"), n * 10 + 10, None);
        let (header, _) = mail.raw.split_once("\r\n\r\n").unwrap();
        mail.raw = format!(
            "{header}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; \
             boundary=\"cut-here\"\r\n\r\n--cut-here\r\nContent-Type: text/html\r\n\r\n\
             <p>The words of message {n}.</p>\r\n--cut-here--\r\n"
        );
        mail
    });
    let dove = Dove::start(Setup::default(), vec![("INBOX", inbox.collect())]);
    let client = dove.client();
    let inbox = Folder::own("INBOX", Role::Inbox);
    client
        .with(true, |c| client.sync_folder(c, &inbox))
        .unwrap();
    while client
        .with(true, |c| client.extend_folder(c, &inbox))
        .unwrap()
    {}
    let mut state = client.state.lock().unwrap();
    let known = state.folders.get_mut("INBOX").unwrap();
    assert_eq!(known.messages.len(), 250);
    for entry in known.messages.values_mut() {
        entry.snippet = String::new();
        entry.preview_due = Some(Box::new(PreviewDue {
            alternative: false,
            html: Some(HtmlPart {
                section: "1".into(),
                head: "Content-Type: text/html; charset=\"utf-8\"\r\n".into(),
            }),
        }));
    }
    drop(state);
    (dove, client)
}

const HTML: &str = "BODY.PEEK[1]";

/// How many previews are still owed, and the newest message's.
fn owes(client: &Client) -> (usize, String) {
    let state = client.state.lock().unwrap();
    let messages = &state.folders["INBOX"].messages;
    let owed = messages
        .values()
        .filter(|e| e.preview_due.is_some())
        .count();
    (owed, messages[&250].snippet.clone())
}

/// While a download has the connection, a check waits its turn and makes the newest ones.
#[test]
fn owed_previews_are_made_between_a_downloads_requests() {
    let (_dove, client) = owed();
    std::thread::scope(|scope| {
        let downloading = client.background.lock();
        let check = scope.spawn(|| client.fill_previews());
        wait_in_line(&client, 2);
        drop(downloading);
        check.join().unwrap();
    });
    assert_eq!(owes(&client), (0, "The words of message 0.".into()));
}

/// The newest first, so many at a time, and whoever waits for the connection goes between.
#[test]
fn owed_previews_are_made_in_turns_with_the_connection_let_go_between() {
    let (dove, client) = owed();
    let gate = dove.gate(HTML);
    let from = dove.log().len();
    std::thread::scope(|scope| {
        let check = scope.spawn(|| client.fill_previews());
        gate.wait_for(1);
        let other = scope.spawn(|| {
            crate::quota::background(|| client.with(true, |c| Ok(c.session.noop().map(|_| ())?)))
        });
        wait_in_line(&client, 2);
        gate.open();
        other.join().unwrap().unwrap();
        check.join().unwrap();
    });
    let log = dove.log();
    let asked: Vec<&str> = log[from..]
        .iter()
        .map(|asked| asked.command.as_str())
        .filter(|command| command.contains(HTML) || *command == "NOOP")
        .map(|command| command.split(' ').nth(2).unwrap_or(command))
        .collect();
    assert_eq!(asked, ["151:250", "NOOP", "51:150", "1:50"]);
    assert_eq!(owes(&client).0, 0);
}

/// A connection lost for good in the middle of a turn: its previews stay owed, for the next
/// check to make. What the server refuses is not asked for at every check.
#[test]
fn previews_of_a_turn_the_connection_was_lost_in_stay_owed() {
    let (dove, client) = owed();
    dove.rule(HTML, 2, super::dove::Does::DropBefore);
    client.fill_previews();
    assert_eq!(owes(&client), (250, String::new()));
    client.fill_previews();
    assert_eq!(owes(&client), (0, "The words of message 0.".into()));

    let (dove, client) = owed();
    dove.rule(HTML, usize::MAX, super::dove::Does::No("not that"));
    client.fill_previews();
    assert!(owes(&client).0 < 250);
}

/// Previews made after the download ended: the rows have them, and no text goes.
#[test]
fn previews_made_after_the_download_cost_no_messages() {
    let (dove, client) = owed();
    let client = Arc::new(client);
    let each_due = |act: &mut dyn FnMut(u32, &mut Option<Box<PreviewDue>>)| {
        let mut state = client.state.lock().unwrap();
        let known = state.folders.get_mut("INBOX").unwrap();
        for (uid, entry) in known.messages.iter_mut() {
            act(*uid, &mut entry.preview_due);
        }
    };
    let mut due = HashMap::new();
    each_due(&mut |uid, owed| {
        due.insert(uid, owed.take());
    });
    let db = MailStore::temp();
    let pace = crate::mailstore::Pace::default();
    let job = crate::mailstore::Backfill::start_eager(client.clone(), db.clone(), pace);
    let started = Instant::now();
    while job.progress().running {
        assert!(started.elapsed() < Duration::from_secs(60), "it ends");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(db.counts().unwrap(), (250, 250));
    let snippet = || db.thread(&id(0)).unwrap().unwrap().snippet;
    assert_eq!(snippet(), "");
    each_due(&mut |uid, owed| *owed = due.remove(&uid).unwrap());
    let from = dove.log().len();
    let synced = crate::mailstore::sync(&*client, &db, &[]).unwrap();
    assert_eq!(synced.changed.len(), 250);
    assert_eq!(snippet(), "The words of message 0.");
    assert_eq!(db.counts().unwrap(), (250, 250));
    assert_eq!(asked(&dove, from, "BODY.PEEK[]"), 0);
    remove(&db);
}
