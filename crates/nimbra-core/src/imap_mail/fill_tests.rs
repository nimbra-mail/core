//! The background fill (`mailstore::Backfill`) over IMAP, end to end: a client against the
//! scripted server (`dove`), which holds up, cuts short or refuses what a test names. What
//! is checked is what the store has in the end and what the server was asked, not how the
//! fill goes about it.

use std::collections::{BTreeMap, HashSet};

use super::dove::{Asked, Does, Dove, DoveRunning, Setup};
use super::exchange_tests::Mail;
use super::*;
use crate::mailstore::{Backfill, MailStore, Pace, Progress, Stalled, Window};

/// What asks for whole messages.
const BODIES: &str = "BODY.PEEK[]";

/// Next to no pauses.
const FAST: Pace = Pace {
    pause: Duration::from_millis(1),
    longest_wait: Duration::from_millis(20),
    daily_bytes: None,
};

/// Message `name` at `uid`, `minutes` ago, answering `answers`. Its text says its name, so
/// that a body kept for another message shows.
fn letter(uid: u32, name: &str, minutes: i64, answers: Option<&str>, more: &str) -> Mail {
    let at = chrono::Utc::now() - chrono::Duration::minutes(minutes);
    let mut mail = Mail::new(uid, true, "", "", "", "");
    let answers = answers.map_or(String::new(), |to| {
        format!("In-Reply-To: <{to}@x>\r\nReferences: <{to}@x>\r\n")
    });
    mail.internal_date = at.format("%d-%b-%Y %H:%M:%S +0000").to_string();
    mail.raw = format!(
        "From: Bea <bea@example.org>\r\nTo: ana@example.com\r\nSubject: About {name}\r\n\
         Date: {}\r\nMessage-ID: <{name}@x>\r\n{answers}MIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=\"us-ascii\"\r\n\r\nText of ({name}).\r\n{more}",
        at.format("%a, %d %b %Y %H:%M:%S +0000")
    );
    mail
}

/// `count` conversations, `m0` the newest, ten minutes apart, in the inbox; every other one
/// answered from Sent (`r0`, `r2`…).
fn conversations(count: u32) -> Vec<(&'static str, Vec<Mail>)> {
    let ago = |n: u32| i64::from(n) * 10 + 10;
    let inbox = (0..count).rev().zip(1..);
    let sent = (0..count).rev().filter(|n| n % 2 == 0).zip(1..);
    vec![
        (
            "INBOX",
            inbox
                .map(|(n, uid)| letter(uid, &format!("m{n}"), ago(n), None, ""))
                .collect(),
        ),
        (
            "Sent",
            sent.map(|(n, uid)| {
                let to = format!("m{n}");
                letter(uid, &format!("r{n}"), ago(n) - 5, Some(&to), "")
            })
            .collect(),
        ),
    ]
}

/// The messages kept of the conversation `m{n}` starts, each Message-ID with the name its
/// text says; `None` while it is kept without them.
fn kept(db: &MailStore, n: u32) -> Option<Vec<(String, String)>> {
    let row = db.thread(&thread_id(&format!("<m{n}@x>"))).unwrap()?;
    if !row.loaded {
        return None;
    }
    let name = |blocks: &dyn std::fmt::Debug| {
        let text = format!("{blocks:?}");
        let from = text.find("Text of (").expect("a letter's text") + "Text of (".len();
        text[from..].split(')').next().unwrap().to_string()
    };
    let mut messages: Vec<(String, String)> = row
        .earlier
        .iter()
        .map(|m| (m.header.message_id.clone(), name(&m.blocks)))
        .collect();
    messages.push((row.header.message_id.clone(), name(&row.body)));
    messages.sort();
    Some(messages)
}

/// What `kept` says of a conversation of `conversations` kept whole and right.
fn whole(n: u32) -> Option<Vec<(String, String)>> {
    let names = [
        Some(format!("m{n}")),
        n.is_multiple_of(2).then(|| format!("r{n}")),
    ];
    let named = |name: String| (format!("<{name}@x>"), name);
    Some(names.into_iter().flatten().map(named).collect())
}

#[track_caller]
fn all_kept(db: &MailStore, count: u32) {
    for n in 0..count {
        assert_eq!(kept(db, n), whole(n), "conversation {n}");
    }
    assert_eq!(db.counts().unwrap(), (u64::from(count), u64::from(count)));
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

/// Leaves a fill that must do nothing the time to do something wrong. A right one passes
/// however long this is.
fn a_while() {
    std::thread::sleep(Duration::from_millis(100));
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

fn dove(count: u32) -> (DoveRunning, Arc<Client>, Arc<MailStore>) {
    let dove = Dove::start(Setup::default(), conversations(count));
    let client = Arc::new(dove.client());
    (dove, client, store())
}

/// Lines of 57 bytes, 76 characters each in base64.
const FILE_LINES: usize = 7_000;

/// `letter` with a file of about half a megabyte: `Slim`'s part of the fill.
fn letter_with_a_file(uid: u32, name: &str, minutes: i64) -> Mail {
    let mut mail = letter(uid, name, minutes, None, "");
    let file = vec!["QUJD".repeat(19); FILE_LINES].join("\r\n");
    let plain = "Content-Type: text/plain; charset=\"us-ascii\"\r\n\r\n";
    let (header, text) = mail.raw.split_once(plain).unwrap();
    mail.raw = format!(
        "{header}Content-Type: multipart/mixed; boundary=\"cut-here\"\r\n\r\n\
         --cut-here\r\n{plain}{text}\r\n\
         --cut-here\r\nContent-Type: application/pdf\r\n\
         Content-Transfer-Encoding: base64\r\n\
         Content-Disposition: attachment; filename=\"{name}.pdf\"\r\n\r\n{file}\r\n\
         --cut-here--\r\n"
    );
    assert!(mail.raw.len() > SLIM_FROM);
    mail
}

/// The text and the one file kept of `m0`, a `letter_with_a_file`.
#[track_caller]
fn kept_with_its_file(db: &MailStore) {
    assert_eq!(kept(db, 0), Some(vec![("<m0@x>".into(), "m0".into())]));
    let row = db.thread(&thread_id("<m0@x>")).unwrap().unwrap();
    let files: Vec<_> = row
        .header
        .attachments
        .iter()
        .map(|f| (f.name.as_str(), f.mime.as_str(), f.size))
        .collect();
    let size = FILE_LINES as u64 * 57;
    assert_eq!(files, [("m0.pdf", "application/pdf", size)]);
}

#[test]
fn a_large_message_keeps_its_text_and_its_files_name_and_size_without_the_file() {
    let inbox = vec![letter_with_a_file(1, "m0", 10)];
    let dove = Dove::start(Setup::default(), vec![("INBOX", inbox)]);
    let (client, db) = (Arc::new(dove.client()), store());
    let job = Backfill::start(client.clone(), db.clone(), FAST);
    assert!(ended(&job).done);
    kept_with_its_file(&db);
    // Neither whole nor as a part.
    let log = dove.log();
    assert_eq!(dove.bodies_asked(), []);
    assert!(log.iter().any(|a| a.command.contains("BODY.PEEK[2.MIME]")));
    assert!(!log.iter().any(|a| a.command.contains("BODY.PEEK[2]")));
    // The file comes when it is opened.
    let row = db.thread(&thread_id("<m0@x>")).unwrap().unwrap();
    let file = &row.header.attachments[0];
    let file = client
        .download(&file.message_id, &file.attachment_id)
        .unwrap();
    assert_eq!(file, b"ABC".repeat(FILE_LINES * 19));
    remove(&db);
}

/// What a server may do to the outline of a message, or to its parts: such a message is
/// fetched whole, and none is passed over.
#[test]
fn a_large_message_without_a_usable_structure_is_kept_whole() {
    let no_boundary = Does::Rewrite("(\"BOUNDARY\" \"cut-here\")", "NIL");
    let another_part = Does::Rewrite(" BODY[2.MIME] ", " BODY[3.MIME] ");
    for (what, on, does) in [
        ("no boundary", "BODYSTRUCTURE", no_boundary),
        ("refused", "(UID BODYSTRUCTURE)", Does::No("Not that one.")),
        ("a part not given", "BODY.PEEK[2.MIME]", another_part),
    ] {
        let inbox = vec![letter_with_a_file(1, "m0", 10)];
        let dove = Dove::start(Setup::default(), vec![("INBOX", inbox)]);
        let (client, db) = (Arc::new(dove.client()), store());
        dove.rule(on, usize::MAX, does);
        let job = Backfill::start(client, db.clone(), FAST);
        let done = ended(&job);
        assert!(done.done && done.stalled.is_none(), "{what}: {done:?}");
        kept_with_its_file(&db);
        let whole = requests(&dove);
        let whole: Vec<_> = whole.iter().map(|a| a.sent.whole.clone()).collect();
        assert_eq!(whole, [[1]], "{what}: whole, once");
        let ruled = dove.log().iter().any(|a| a.command.contains(on));
        assert!(ruled, "{what}: never asked");
        remove(&db);
    }
}

// ---------------------------------------------------------------- what the fill must keep

/// Large enough for several requests of one folder, whatever the engine asks for in one.
const MANY: u32 = 700;

/// The requests for whole messages, in order.
fn requests(dove: &Dove) -> Vec<Asked> {
    let mut log = dove.log();
    log.retain(|asked| !asked.bodies().is_empty());
    log
}

#[test]
fn every_message_is_kept_once_with_its_own_text_newest_first() {
    let (dove, client, db) = dove(MANY);
    let job = Backfill::start(client, db.clone(), FAST);
    let done = ended(&job);
    assert!(done.done && done.stalled.is_none(), "{done:?}");
    all_kept(&db, MANY);
    // Every message's body fetched once, from the one folder it is in.
    let asked = dove.bodies_asked();
    let once: HashSet<_> = asked.iter().collect();
    let messages = (MANY + MANY / 2) as usize;
    assert_eq!((asked.len(), once.len()), (messages, messages));
    // In each folder nothing is asked for before what is newer there: UIDs count up to the
    // newest. (From one folder to another there is no order within a step.)
    let requests = requests(&dove);
    for (folder, newest) in [("INBOX", MANY), ("Sent", MANY / 2)] {
        let asked: Vec<Vec<u32>> = requests
            .iter()
            .filter(|asked| asked.folder.as_deref() == Some(folder))
            .map(Asked::bodies)
            .collect();
        assert!(
            folder != "INBOX" || asked.len() >= 3,
            "{} requests",
            asked.len()
        );
        let mut before = newest + 1;
        for uids in asked {
            let (oldest, newest) = (*uids.iter().min().unwrap(), *uids.iter().max().unwrap());
            assert_eq!(newest, before - 1, "{folder}: a newer one was left");
            before = oldest;
        }
    }
    remove(&db);
}

#[test]
fn a_paused_fill_asks_for_no_more_mail_until_resumed() {
    let (dove, client, db) = dove(120);
    let gate = dove.gate(BODIES);
    let job = Backfill::start(client, db.clone(), FAST);
    gate.wait_for(1);
    job.pause();
    let asked = dove.log().len();
    gate.open();
    until("the end of the step", || {
        job.progress().step_since.is_none()
    });
    a_while();
    let paused = job.progress();
    assert!(paused.running && paused.paused && !paused.done);
    assert_eq!(paused.stalled, None, "a pause is no failure");
    assert_eq!(dove.log().len(), asked, "{:?}", &dove.log()[asked..]);
    job.resume();
    assert!(ended(&job).done);
    all_kept(&db, 120);
    remove(&db);
}

#[test]
fn a_connection_dropped_in_the_middle_of_a_message_loses_and_doubles_nothing() {
    let (dove, client, db) = dove(MANY);
    // Each is asked for again before the next drop: one lost connection at a time. In the
    // first message, after some whole ones, and in the last.
    for (skip, whole) in [(0, 0), (2, 3), (4, usize::MAX)] {
        dove.rule_after(skip, BODIES, 1, Does::DropInside(whole));
    }
    let job = Backfill::start(client, db.clone(), FAST);
    let done = ended(&job);
    assert!(done.done, "{done:?}");
    all_kept(&db, MANY);
    let requests = requests(&dove);
    let cut: Vec<usize> = (0..requests.len())
        .filter(|n| requests[*n].sent.cut.is_some())
        .collect();
    assert_eq!(cut, [0, 2, 4], "each drop was inside a message");
    assert!(requests[0].sent.whole.is_empty());
    assert_eq!(requests[2].sent.whole.len(), 3);
    // Of an answer that came to its end nothing is asked for again, and all of it is.
    let mut answered = HashSet::new();
    for asked in &requests {
        for uid in asked.bodies() {
            let message = (asked.folder.clone(), uid);
            assert!(!answered.contains(&message), "{message:?} asked for again");
            if asked.sent.cut.is_none() {
                answered.insert(message);
            }
        }
    }
    assert_eq!(answered.len() as u32, MANY + MANY / 2);
    remove(&db);
}

#[test]
fn a_fill_offline_for_a_while_goes_on_and_passes_nothing_over() {
    let (dove, client, db) = dove(60);
    // More than one step's two tries: the step fails.
    dove.rule(BODIES, 6, Does::DropAfter(700));
    let job = Backfill::start(client, db.clone(), FAST);
    let done = ended(&job);
    assert!(done.done, "{done:?}");
    all_kept(&db, 60);
    remove(&db);
}

#[test]
fn signing_out_in_the_middle_of_a_download_leaves_nothing_behind() {
    let (dove, client, db) = dove(60);
    let gate = dove.gate(BODIES);
    let job = Backfill::start(client, db.clone(), FAST);
    gate.wait_for(1);
    let folder = db.path().parent().unwrap().to_path_buf();
    let (made, _) = dove.connections();
    let asked = dove.log().len();
    // As the apps do, all of it while the server has yet to answer: none of it waits.
    job.stop();
    db.close();
    std::fs::remove_dir_all(&folder).unwrap();
    assert!(job.progress().running, "the download is still under way");
    gate.open();
    let last = ended(&job);
    assert!(!last.done, "{last:?}");
    a_while();
    assert!(!folder.exists(), "the mail was written again");
    assert_eq!(dove.connections().0, made, "signed in again");
    assert_eq!(dove.log().len(), asked, "{:?}", &dove.log()[asked..]);
}

#[test]
fn the_days_budget_counts_every_byte_of_mail_once() {
    let (dove, client, db) = dove(120);
    let pace = Pace {
        daily_bytes: Some(u64::MAX / 2),
        ..FAST
    };
    let job = Backfill::start(client.clone(), db.clone(), pace);
    assert!(ended(&job).done);
    let mail: usize = conversations(120)
        .iter()
        .flat_map(|(_, mail)| mail)
        .map(|m| m.raw.len())
        .sum();
    let by_hour = db.fill_bytes().unwrap();
    let counted: u64 = by_hour.iter().map(|(_, bytes)| bytes).sum();
    assert_eq!((counted, client.downloaded()), (mail as u64, mail as u64));
    assert!(dove.body_bytes() >= counted);
    remove(&db);
}

#[test]
fn a_message_opens_while_the_fill_waits_for_its_download() {
    let (dove, client, db) = dove(60);
    let gate = dove.gate(BODIES);
    let job = Backfill::start(client.clone(), db.clone(), FAST);
    gate.wait_for(1);
    let held = dove.log().last().unwrap().connection;
    let asked = dove.log().len();
    // The oldest, which the fill has not asked for yet.
    let opened = client.thread(&thread_id("<m59@x>")).unwrap();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0].message_id, "<m59@x>");
    let since = dove.log().split_off(asked);
    assert!(!since.is_empty() && since.iter().all(|a| a.connection != held));
    gate.open();
    assert!(ended(&job).done);
    all_kept(&db, 60);
    remove(&db);
}

/// Exchange limits the connections a user holds, so a shared mailbox has one alone, for
/// what comes in the background too. The fill lists none of its mail (All Mail leaves
/// shared folders out), so its conversations are asked for here as the fill asks.
#[test]
fn a_shared_mailbox_keeps_to_one_connection_in_the_background_too() {
    let dove = Dove::start(Setup::default(), conversations(60));
    let client = Arc::new(Client::shared_mailbox(
        "team".into(),
        "team@example.com".into(),
        &dove.servers(),
        Credential::Password("pass".into()),
    ));
    let db = store();
    let done = ended(&Backfill::start(client.clone(), db.clone(), FAST));
    assert!(done.done && done.threads == 0, "{done:?}");
    remove(&db);

    let labels = client.labels().unwrap();
    let inbox = labels
        .iter()
        .find(|l| l.shared.as_ref().and_then(|s| s.role) == Some(crate::mail::Role::Inbox));
    let inbox = inbox.unwrap().id.clone();
    let (rows, _) = client
        .threads_page(View::Label(0), Some(&inbox), 60, None)
        .unwrap();
    let ids: Vec<String> = rows.into_iter().map(|row| row.id).collect();
    assert_eq!(ids.len(), 60);
    let gate = dove.gate(BODIES);
    let ahead = {
        let (client, ids) = (client.clone(), ids.clone());
        std::thread::spawn(move || crate::quota::background(|| client.threads(&ids)))
    };
    gate.wait_for(1);
    // Someone opens one meanwhile, which waits for the connection.
    let opening = std::thread::spawn(move || client.thread(&ids[59]).unwrap().len());
    a_while();
    gate.open();
    let ahead = ahead.join().unwrap();
    assert_eq!(ahead.len(), 60);
    assert!(
        ahead
            .iter()
            .all(|t| t.as_ref().is_ok_and(|t| !t.is_empty()))
    );
    assert_eq!(opening.join().unwrap(), 1);
    assert_eq!(dove.connections(), (1, 1));
}

#[test]
fn a_server_that_allows_two_connections_is_filled_within_them() {
    let (dove, client, db) = dove(120);
    dove.limit_connections(2, "[LIMIT] Too many simultaneous connections");
    // The app's own, open first.
    client.threads_page(View::Inbox, None, 20, None).unwrap();
    let job = Backfill::start(client.clone(), db.clone(), FAST);
    let done = ended(&job);
    assert!(done.done, "{done:?}");
    all_kept(&db, 120);
    assert!(!client.refusals.holding());
    assert!(dove.connections().1 <= 2);
    remove(&db);
}

#[test]
fn a_server_at_its_limit_of_connections_is_asked_again_later() {
    let (dove, client, db) = dove(60);
    dove.limit_connections(1, "[LIMIT] Too many simultaneous connections");
    client.threads_page(View::Inbox, None, 20, None).unwrap();
    let job = Backfill::start(client.clone(), db.clone(), FAST);
    until("the refusal", || job.progress().stalled.is_some());
    assert_eq!(job.progress().stalled, Some(Stalled::SlowDown));
    assert!(!client.refusals.holding());
    dove.limit_connections(usize::MAX, "");
    assert!(ended(&job).done);
    all_kept(&db, 60);
    remove(&db);
}

/// The server ends each connection as it is asked for messages (it is shutting down, say),
/// until it is itself again. The IMAP library reads its BYE as the connection lost, so the
/// fill waits as when offline.
#[test]
fn a_server_ending_connections_passes_no_conversation_over() {
    let (dove, client, db) = dove(20);
    dove.rule(BODIES, usize::MAX, Does::Bye("Server shutting down."));
    let job = Backfill::start(client, db.clone(), FAST);
    until("the first failed step", || {
        let now = job.progress();
        !now.running || now.stalled.is_some()
    });
    assert_eq!(job.progress().stalled, Some(Stalled::Offline));
    dove.forget_rules();
    let done = ended(&job);
    assert_eq!(done.without_messages, 0, "{done:?}");
    all_kept(&db, 20);
    remove(&db);
}

/// A folder numbered anew while its messages are on their way, before the client looks at it
/// again: nothing wrong is kept, and the next run has it all.
#[test]
fn a_folder_renumbered_during_a_download_is_kept_right_by_the_next_run() {
    let (dove, client, db) = dove(60);
    let gate = dove.gate(BODIES);
    let job = Backfill::start(client.clone(), db.clone(), FAST);
    gate.wait_for(1);
    let mut inbox = conversations(60).remove(0).1;
    number_the_other_way(&mut inbox);
    dove.renumber("INBOX", 900, inbox);
    gate.open();
    ended(&job);
    never_anothers(&db, 60);
    filled_by_another_run(&client, &db, 60);
    remove(&db);
}

/// The faster fill has it all by itself, in the same run.
#[test]
fn a_folder_renumbered_during_the_faster_fill_is_asked_for_again() {
    let (dove, client, db) = dove(60);
    let gate = dove.gate(BODIES);
    let job = Backfill::start_eager(client, db.clone(), FAST);
    gate.wait_for(1);
    let mut inbox = conversations(60).remove(0).1;
    number_the_other_way(&mut inbox);
    dove.renumber("INBOX", 900, inbox);
    gate.open();
    assert!(ended(&job).done);
    all_kept(&db, 60);
    remove(&db);
}

/// Each UID names another message.
fn number_the_other_way(mail: &mut [Mail]) {
    let count = mail.len() as u32;
    for mail in mail.iter_mut() {
        mail.uid = count + 1 - mail.uid;
    }
    mail.sort_by_key(|m| m.uid);
}

/// No conversation is kept with a message that is not its own.
#[track_caller]
fn never_anothers(db: &MailStore, count: u32) {
    let wrong: Vec<_> = (0..count)
        .filter_map(|n| Some((n, kept(db, n)?)))
        .filter(|(n, kept)| Some(kept) != whole(*n).as_ref())
        .collect();
    assert!(wrong.is_empty(), "{} wrong: {wrong:?}", wrong.len());
}

/// A conversation's row is listed by its newest message before its oldest is found. The sync
/// after the fill, which puts such a row right, leaves its text on the device: nothing would
/// fetch it again.
#[test]
fn a_row_listed_before_its_oldest_message_keeps_its_text_after_the_first_sync() {
    const OLDEST: u32 = 1_499;
    let mut mail = conversations(OLDEST + 1);
    let to = format!("m{OLDEST}");
    mail[1].1 = vec![letter(1, "late", 1, Some(&to), "")];
    let dove = Dove::start(Setup::default(), mail);
    let (client, db) = (Arc::new(dove.client()), store());
    let job = Backfill::start_eager(client.clone(), db.clone(), FAST);
    let done = ended(&job);
    assert!(done.done, "{done:?}");
    let id = thread_id(&format!("<{to}@x>"));
    let count = || db.thread(&id).unwrap().unwrap().message_count;
    let before = count();
    let synced = crate::mailstore::sync(&*client, &db, &[]).unwrap();
    let names = [to.as_str(), "late"].map(|n| (format!("<{n}@x>"), n.to_string()));
    let mut names = names.to_vec();
    names.sort();
    assert_eq!(kept(&db, OLDEST), Some(names));
    assert_eq!((before, count()), (2, 2));
    // The fill's own look at the feed took nothing from the app's.
    assert!(synced.changed.contains(&id));
    let every = u64::from(OLDEST) + 1;
    assert_eq!(db.counts().unwrap(), (every, every));
    remove(&db);
}

/// The app looks for changes, then fills again.
#[track_caller]
fn filled_by_another_run(client: &Arc<Client>, db: &Arc<MailStore>, count: u32) {
    crate::mailstore::sync(&**client, db, &[]).unwrap();
    let again = Backfill::start(client.clone(), db.clone(), FAST);
    assert!(ended(&again).done);
    all_kept(db, count);
}

// ---------------------------------------------------------------- bugs there today

/// The app looks at a folder numbered anew after the fill read its UIDs and before it asks
/// for their messages: paired with the new UIDVALIDITY, they name other messages.
#[test]
fn a_renumbered_folder_never_gives_another_messages_body() {
    let (dove, client, db) = dove(60);
    // INBOX's messages are on their way, and Sent's come after them.
    let gate = dove.gate(BODIES);
    let job = Backfill::start(client.clone(), db.clone(), FAST);
    gate.wait_for(1);
    let asked = requests(&dove);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].folder.as_deref(), Some("INBOX"));
    let mut sent = conversations(60).remove(1).1;
    number_the_other_way(&mut sent);
    dove.renumber("Sent", 900, sent);
    // Someone opens Sent, on the app's own connection.
    client.threads_page(View::Sent, None, 20, None).unwrap();
    let known = client.state.lock().unwrap().folders["Sent"].uid_validity;
    assert_eq!(known, 900, "the app knows the new numbers");
    gate.open();
    ended(&job);
    never_anothers(&db, 60);
    filled_by_another_run(&client, &db, 60);
    remove(&db);
}

/// A search opens spare connections. One refused is the server's limit, not the password's:
/// the account's other connections, opened later, still sign in.
#[test]
fn a_spare_connection_refused_does_not_sign_the_account_out() {
    let (dove, client, db) = dove(20);
    client.threads_page(View::Inbox, None, 20, None).unwrap();
    dove.limit_connections(1, "Login refused.");
    let (found, _) = client
        .threads_page(View::Search, Some("Text"), 20, None)
        .unwrap();
    assert!(!found.is_empty(), "the search does without them");
    assert!(dove.connections().0 > 1, "spare connections were tried");
    dove.limit_connections(usize::MAX, "");
    let job = Backfill::start(client.clone(), db.clone(), FAST);
    let done = ended(&job);
    assert_eq!(done.stalled, None, "{done:?}");
    all_kept(&db, 20);
    assert!(!client.refusals.holding());
    remove(&db);
}

/// Cyrus says its limit in words of its own, with no response code (imapd.c, `checklimits`;
/// what is in the brackets here is made up).
#[test]
fn cyruss_limit_of_connections_is_not_a_refused_password() {
    let (dove, client, db) = dove(20);
    dove.limit_connections(1, "Too many open connections (1 of 1)");
    client.threads_page(View::Inbox, None, 20, None).unwrap();
    let job = Backfill::start(client.clone(), db.clone(), FAST);
    until("the refusal", || job.progress().stalled.is_some());
    assert_eq!(job.progress().stalled, Some(Stalled::SlowDown));
    assert!(!client.refusals.holding());
    dove.limit_connections(usize::MAX, "");
    assert!(ended(&job).done);
    all_kept(&db, 20);
    remove(&db);
}

/// A server's daily limit is on what it sends: mail sent again after a drop, and the part of
/// an answer that was cut off, count too.
#[test]
fn mail_downloaded_again_after_a_drop_counts_towards_the_day_again() {
    let filler = format!("{}\r\n", "x".repeat(70)).repeat(200 * 1024 / 72);
    let inbox: Vec<Mail> = (0..30)
        .rev()
        .zip(1..)
        .map(|(n, uid)| letter(uid, &format!("m{n}"), n * 10 + 10, None, &filler))
        .collect();
    let mail: u64 = inbox.iter().map(|m| m.raw.len() as u64).sum();
    let dove = Dove::start(Setup::default(), vec![("INBOX", inbox)]);
    let (client, db) = (Arc::new(dove.client()), store());
    dove.rule_after(1, BODIES, 1, Does::DropInside(1));
    let pace = Pace {
        daily_bytes: Some(u64::MAX / 2),
        ..FAST
    };
    let job = Backfill::start(client, db.clone(), pace);
    assert!(ended(&job).done);
    assert_eq!(db.counts().unwrap(), (30, 30));
    let requests = requests(&dove);
    assert!(requests[1].sent.cut.is_some());
    let sent: u64 = requests.iter().map(|asked| asked.sent.bytes).sum();
    assert!(
        sent > mail + 200 * 1024,
        "a message and a half, at least, went twice"
    );
    let by_hour = db.fill_bytes().unwrap();
    let counted: u64 = by_hour.iter().map(|(_, bytes)| bytes).sum();
    // What IMAP writes around the messages may count or not.
    assert!(
        (sent..=dove.body_bytes()).contains(&counted),
        "{counted} counted of {sent} bytes of mail sent"
    );
    remove(&db);
}

// ---------------------------------------------------------------- the scripted server

/// The rules the tests above lean on do what they say.
#[test]
fn the_scripted_server_does_as_its_rules_say() {
    let dove = Dove::start(Setup::default(), conversations(4));
    let client = dove.client();
    let noop = || client.with(false, |c| Ok(c.session.noop()?));
    noop().unwrap();
    let wait = Duration::from_millis(30);
    dove.rule("NOOP", 1, Does::Delay(wait));
    let began = Instant::now();
    noop().unwrap();
    assert!(began.elapsed() >= wait);
    // Refused, on a connection that goes on.
    dove.rule("NOOP", 1, Does::No("Not now."));
    assert!(refused(&noop().unwrap_err()));
    noop().unwrap();
    assert_eq!(dove.connections(), (1, 1));
    // Ended, with and without a word.
    for does in [
        Does::Bye("Going down."),
        Does::DropBefore,
        Does::DropAfter(3),
    ] {
        dove.rule_after(1, "NOOP", 1, does);
        noop().unwrap();
        assert!(noop().is_err());
        noop().unwrap();
    }
    assert_eq!(dove.connections(), (4, 1));
    let log = dove.log();
    let on = |n: usize| log.iter().filter(|a| a.connection == n).count();
    assert!((1..=4).all(|n| on(n) > 0));
    assert!(log.iter().any(|a| a.command == "LOGIN"));
    // Asked for whole, by set.
    client.threads_page(View::Inbox, None, 20, None).unwrap();
    client.thread(&thread_id("<m0@x>")).unwrap();
    let names: BTreeMap<String, usize> =
        dove.bodies_asked()
            .into_iter()
            .fold(BTreeMap::new(), |mut names, (folder, _)| {
                *names.entry(folder).or_default() += 1;
                names
            });
    assert_eq!(names, [("INBOX".into(), 1), ("Sent".into(), 1)].into());
    assert!(dove.body_bytes() > 0);
}

// ------------------------------------------------- a server that answers other than it should

/// What asks for messages by their place in a folder (`newest_uids`, `uids_before`).
const PLACES: &str = " UID";

/// Asked for the messages before the oldest one known, it gives that one alone.
#[test]
fn a_folder_whose_older_messages_are_not_given_by_place_is_filled_all_the_same() {
    let (dove, client, db) = dove(MANY);
    dove.rule(PLACES, usize::MAX, Does::Last);
    let job = Backfill::start_eager(client, db.clone(), FAST);
    assert!(ended(&job).done);
    all_kept(&db, MANY);
    remove(&db);
}

/// The same batch by batch, each smaller than what is left: none is asked for on and on.
#[test]
fn each_batch_goes_further_back_when_older_messages_are_not_given_by_place() {
    let (dove, client, db) = dove(MANY);
    let folder = Folder::own("INBOX", Role::Inbox);
    client
        .with(true, |c| client.sync_folder(c, &folder))
        .unwrap();
    dove.rule(PLACES, usize::MAX, Does::Last);
    let (folders, mut older) = ([folder], HashMap::new());
    let mut batches = 0;
    let mut next = || {
        client.ahead_batch.store(AHEAD_LEAST, Ordering::Relaxed);
        crate::quota::background(|| client.index_next(&folders, i64::MIN, &mut older)).unwrap()
    };
    while next() {
        batches += 1;
        assert!(batches < 50, "without end");
    }
    let state = client.state.lock().unwrap();
    assert_eq!(state.folders["INBOX"].messages.len(), MANY as usize);
    drop(state);
    remove(&db);
}

/// Nor does it find any by UID: there is no more to ask for, and what is indexed is kept.
#[test]
fn a_fill_ends_when_older_messages_are_never_given() {
    let (dove, client, db) = dove(MANY);
    for (name, role) in [("INBOX", Role::Inbox), ("Sent", Role::Sent)] {
        let folder = Folder::own(name, role);
        client
            .with(true, |c| client.sync_folder(c, &folder))
            .unwrap();
    }
    dove.rule(PLACES, usize::MAX, Does::Last);
    dove.rule("UID SEARCH UID 1:", usize::MAX, Does::Says("* SEARCH\r\n"));
    let job = Backfill::start_eager(client, db.clone(), FAST);
    assert!(ended(&job).done);
    for n in 0..FIRST as u32 {
        assert_eq!(kept(&db, n), whole(n), "conversation {n}");
    }
    let searched = |a: &Asked| a.command.starts_with("UID SEARCH UID 1:");
    assert_eq!(dove.log().iter().filter(|a| searched(a)).count(), 2);
    remove(&db);
}

/// Nor when what it finds is not older: asked once, and what is indexed is kept.
#[test]
fn a_fill_ends_when_a_search_gives_messages_that_are_not_older() {
    let (dove, client, db) = dove(MANY);
    let folder = Folder::own("INBOX", Role::Inbox);
    client
        .with(true, |c| client.sync_folder(c, &folder))
        .unwrap();
    dove.rule(PLACES, usize::MAX, Does::Last);
    let newer = Does::Says("* SEARCH 690 699 700 5000\r\n");
    dove.rule("UID SEARCH UID 1:", usize::MAX, newer);
    let job = Backfill::start_eager(client, db.clone(), FAST);
    assert!(ended(&job).done);
    for n in (1..FIRST as u32).step_by(2) {
        assert_eq!(kept(&db, n), whole(n), "conversation {n}");
    }
    remove(&db);
}

/// Numbered anew each time it is opened: the fill waits between its tries.
#[test]
fn a_folder_numbered_anew_each_time_is_not_indexed_without_end() {
    let (dove, client, _db) = dove(MANY);
    let folder = Folder::own("INBOX", Role::Inbox);
    client
        .with(true, |c| client.sync_folder(c, &folder))
        .unwrap();
    let mail = dove.folders.lock().unwrap()["INBOX"].clone();
    dove.renumber("INBOX", 900, mail);
    client
        .with(true, |c| c.session.noop().map_err(Into::into))
        .unwrap();
    let folders = [folder];
    let next = || client.index_next(&folders, i64::MIN, &mut HashMap::new());
    client.background.lock().take();
    assert!(crate::quota::background(next).is_err());
    assert!(
        crate::quota::background(next).unwrap(),
        "its numbers are known now"
    );
}

/// `count` messages of about `size` bytes, a conversation each, in the inbox.
fn heavy(count: u32, size: usize) -> Vec<Mail> {
    let more = format!("{}\r\n", "x".repeat(76)).repeat(size / 78);
    let inbox = (0..count).rev().zip(1..);
    inbox
        .map(|(n, uid)| letter(uid, &format!("m{n}"), i64::from(n) * 10 + 10, None, &more))
        .collect()
}

fn kept_alone(db: &MailStore, n: u32) -> bool {
    kept(db, n) == Some(vec![(format!("<m{n}@x>"), format!("m{n}"))])
}

/// More than a step has, and far larger than the server says: they are asked for together
/// once, that answer is cut off, and each then comes by itself.
#[test]
fn messages_larger_than_the_server_says_are_not_asked_for_together_again() {
    let dove = Dove::start(Setup::default(), vec![("INBOX", heavy(60, 200_000))]);
    dove.rule("RFC822.SIZE", usize::MAX, Does::Sizes(Some(1)));
    let (mut client, db) = (dove.client(), store());
    client.answer_most = 1024 * 1024;
    let job = Backfill::start(Arc::new(client), db.clone(), FAST);
    assert!(ended(&job).done);
    assert!((0..60).all(|n| kept_alone(&db, n)));
    let asked = requests(&dove);
    let together = asked.iter().filter(|a| a.bodies().len() > 1).count();
    assert_eq!((together, asked.len()), (1, 61));
    remove(&db);
}

/// One message larger than an answer may be: it is passed over, and no other.
#[test]
fn a_message_too_large_to_read_is_passed_over_alone() {
    let mut inbox = heavy(20, 10_000);
    let n = 5;
    inbox[14] = heavy(n + 1, 3_000_000).swap_remove(0);
    inbox[14].uid = 15;
    let dove = Dove::start(Setup::default(), vec![("INBOX", inbox)]);
    dove.rule("RFC822.SIZE", usize::MAX, Does::Sizes(Some(1)));
    let (mut client, db) = (dove.client(), store());
    client.answer_most = 1024 * 1024;
    let job = Backfill::start(Arc::new(client), db.clone(), FAST);
    let end = ended(&job);
    assert_eq!(end.stalled, None, "not taken for offline");
    for other in (0..20).filter(|other| *other != n) {
        assert!(kept_alone(&db, other), "conversation {other}");
    }
    assert_eq!(kept(&db, n), None);
    let times = dove
        .bodies_asked()
        .iter()
        .filter(|(_, uid)| *uid == 15)
        .count();
    assert_eq!(times, 2, "with the others, and by itself");
    remove(&db);
}

/// One large message, as its server says it is, still comes whole.
#[test]
fn a_very_large_message_still_arrives() {
    let inbox = heavy(1, 30 * 1024 * 1024);
    let size = inbox[0].raw.len();
    let dove = Dove::start(Setup::default(), vec![("INBOX", inbox)]);
    dove.rule("(UID BODYSTRUCTURE)", usize::MAX, Does::No("Not that one."));
    let (client, db) = (Arc::new(dove.client()), store());
    let job = Backfill::start(client.clone(), db.clone(), FAST);
    assert!(ended(&job).done);
    assert!(kept_alone(&db, 0));
    assert!(client.downloaded() >= size as u64);
    assert_eq!(dove.bodies_asked().len(), 1);
    remove(&db);
}
