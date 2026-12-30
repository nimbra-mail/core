use std::sync::atomic::Ordering;

use super::*;
use crate::mail::{SHARED, SignedOut};
use crate::testing::Fake;

/// The shared mailbox's id.
const TEAM: &str = "a1b2c3";
/// An IMAP folder's label as the account's own and the shared mailbox's both have it: an
/// `INBOX` they each have, or a folder named alike.
const FOLDER: &str = "f494e424f58";

/// The account's own mail and a shared mailbox's, each with a thread `T1` (the same
/// message in both) under a folder whose label is the same in both, and in the Inbox.
fn account() -> (Arc<Fake>, Arc<Fake>, Delegated) {
    let own = Fake::new("me@example.com");
    let team = Fake::new("support@example.com");
    for fake in [&own, &team] {
        fake.add(Fake::thread("T1", &["INBOX", FOLDER, "UNREAD"], 10));
        fake.labels
            .lock()
            .unwrap()
            .push(Label::new(FOLDER, "Clients"));
    }
    own.add(Fake::thread("T2", &["INBOX"], 20));
    let delegated = Delegated::new(
        own.clone(),
        vec![Share {
            id: TEAM.into(),
            address: "support@example.com".into(),
            client: team.clone(),
        }],
    );
    (own, team, delegated)
}

fn ids(rows: &[Summary]) -> Vec<&str> {
    rows.iter().map(|row| row.id.as_str()).collect()
}

#[test]
fn a_shared_mailboxs_ids_are_its_own_and_never_the_accounts() {
    let (own, team, delegated) = account();
    let labels = delegated.labels().unwrap();
    let label_ids: Vec<&str> = labels.iter().map(|l| l.id.as_str()).collect();
    let theirs = format!("{TEAM};{FOLDER}");
    assert_eq!(label_ids, [FOLDER, theirs.as_str()]);
    // The same folder in each lists its own mailbox's thread, under its own id.
    let (mine, _) = delegated
        .threads_page(View::Label(0), Some(FOLDER), 50, None)
        .unwrap();
    assert_eq!(ids(&mine), ["T1"]);
    let (shared, _) = delegated
        .threads_page(View::Label(1), Some(&theirs), 50, None)
        .unwrap();
    assert_eq!(ids(&shared), [format!("{TEAM};T1")]);
    assert!(shared[0].labels.contains(&theirs));
    assert!(shared[0].labels.iter().any(|l| l == SHARED));
    assert!(!shared[0].labels.iter().any(|l| l == FOLDER));
    // Read back, each id reaches its own mailbox, as its client knows it.
    let row = delegated.summary(&format!("{TEAM};T1"), false).unwrap();
    assert_eq!(row.id, format!("{TEAM};T1"));
    delegated
        .change(&format!("{TEAM};T1"), Change::Star)
        .unwrap();
    assert_eq!(team.asked(), [("T1".to_string(), "Star".to_string())]);
    assert!(own.asked().is_empty());
    delegated.change("T1", Change::MarkRead).unwrap();
    assert_eq!(own.asked(), [("T1".to_string(), "MarkRead".to_string())]);
    // A message row's both parts, and a message's key, carry it too.
    let thread = delegated.thread(&format!("{TEAM};T1")).unwrap();
    assert_eq!(thread[0].key, format!("{TEAM};T1-1"));
    let named = |thread: &str, key: &str| delegated.message_row_of(thread, key, "<a@x>");
    assert_eq!(
        named(&format!("{TEAM};T1"), &thread[0].key),
        Some(format!("m:{TEAM};T1:{TEAM};T1-1"))
    );
    assert_eq!(named("T1", "T1-1").as_deref(), Some("m:T1:T1-1"));
    assert_eq!(named("d4e5f6;T1", "d4e5f6;T1-1"), None);
    // One of a shared mailbox no longer read is gone, not the account's own.
    let error = delegated.summary("d4e5f6;T1", false).err().unwrap();
    assert!(crate::mail::is_gone(&error), "{error:#}");
}

#[test]
fn a_move_or_label_across_mailboxes_is_refused() {
    let (own, team, delegated) = account();
    let theirs = format!("{TEAM};{FOLDER}");
    let refused = |result: Result<()>| {
        let error = result.unwrap_err();
        assert!(error.is::<OtherMailbox>(), "{error:#}");
    };
    // The account's own folder on a shared thread, the shared folder on the account's.
    refused(delegated.relabel(&format!("{TEAM};T1"), &[FOLDER], &["INBOX"]));
    refused(delegated.add_label("T1", &theirs));
    // Its own folder and the labels every mailbox has go to it as it knows them.
    delegated
        .relabel(&format!("{TEAM};T1"), &[&theirs], &["INBOX"])
        .unwrap();
    assert_eq!(
        team.asked(),
        [(
            "T1".to_string(),
            format!("relabel +[{FOLDER:?}] -[\"INBOX\"]")
        )]
    );
    let results = delegated.relabel_many(&["T1".to_string(), format!("{TEAM};T1")], &[FOLDER], &[]);
    assert!(results[0].is_ok());
    assert!(results[1].as_ref().unwrap_err().is::<OtherMailbox>());
    assert_eq!(own.asked().len(), 1);
}

#[test]
fn a_shared_mailboxs_rows_stay_out_of_the_inbox_and_its_counts() {
    let (own, team, delegated) = account();
    team.add(Fake::thread("T3", &["INBOX", "UNREAD"], 30));
    let (inbox, _) = delegated.threads_page(View::Inbox, None, 50, None).unwrap();
    assert_eq!(ids(&inbox), ["T2", "T1"]);
    // Even as it is kept, a row of the shared mailbox's Inbox belongs in no Inbox of the
    // account's.
    let shared = delegated.summary(&format!("{TEAM};T3"), false).unwrap();
    assert!(shared.labels.iter().any(|l| l == "INBOX"));
    assert!(!View::Inbox.takes(&shared, None));
    assert_eq!(View::Inbox.holds(&shared.labels, None), Some(false));
    // The account's Inbox counts the account's own alone; the shared mailbox's labels
    // are counted by its client, under their own ids.
    let counts = delegated.counts(&["INBOX".to_string(), format!("{TEAM};{FOLDER}")]);
    assert_eq!(counts["INBOX"], (1, 2));
    assert_eq!(counts[&format!("{TEAM};{FOLDER}")], (1, 1));
    assert_eq!(own.counts_asked.load(Ordering::SeqCst), 1);
    assert_eq!(team.counts_asked.load(Ordering::SeqCst), 1);
    assert!(!crate::listing::counts_due(
        &delegated,
        &["INBOX".to_string()]
    ));
}

#[test]
fn the_change_feed_holds_every_mailboxs_point() {
    let (own, team, delegated) = account();
    *own.latest.lock().unwrap() = "5".into();
    *team.latest.lock().unwrap() = "9".into();
    let (email, start) = delegated.profile().unwrap();
    assert_eq!(email, "me@example.com");
    let points = Points::read(&start);
    assert_eq!(points.own, "5");
    assert_eq!(points.shared[TEAM], "9");
    *own.changes.lock().unwrap() = Changes {
        latest: "6".into(),
        threads: vec!["T2".into()],
        new_unread_inbox: vec!["T2".into()],
        ..Changes::default()
    };
    *team.changes.lock().unwrap() = Changes {
        latest: "11".into(),
        threads: vec!["T1".into()],
        new_unread_inbox: vec!["T1".into()],
        new_unread_elsewhere: vec!["T1".into()],
    };
    let changes = delegated.history(&start).unwrap();
    assert_eq!(changes.threads, ["T2".to_string(), format!("{TEAM};T1")]);
    // A shared mailbox's new mail never notifies.
    assert_eq!(changes.new_unread_inbox, ["T2"]);
    assert!(changes.new_unread_elsewhere.is_empty());
    let latest = Points::read(&changes.latest);
    assert_eq!(latest.own, "6");
    assert_eq!(latest.shared[TEAM], "11");
    // A point from before there were shared mailboxes is the account's own: the shared
    // mailbox starts from its point now.
    let changes = delegated.history("6").unwrap();
    assert!(changes.threads.is_empty());
    assert_eq!(Points::read(&changes.latest).shared[TEAM], "11");
    // A shared mailbox that cannot be reached keeps its point; the account's own goes on.
    team.offline.store(true, Ordering::SeqCst);
    *own.changes.lock().unwrap() = Changes {
        latest: "7".into(),
        threads: vec!["T2".into()],
        ..Changes::default()
    };
    let changes = delegated.history(&latest.text()).unwrap();
    assert_eq!(changes.threads, ["T2"]);
    let kept = Points::read(&changes.latest);
    assert_eq!(kept.own, "7");
    assert_eq!(kept.shared[TEAM], "11");
    // Too far back in a shared mailbox: every mailbox is listed afresh.
    team.offline.store(false, Ordering::SeqCst);
    let mut expired = kept;
    expired
        .shared
        .insert(TEAM.into(), crate::testing::EXPIRED.into());
    let error = delegated.history(&expired.text()).unwrap_err();
    assert!(error.is::<HistoryExpired>());
}

#[test]
fn a_refused_shared_mailbox_leaves_the_accounts_own_mail_working() {
    let own = Fake::new("me@example.com");
    own.add(Fake::thread("T2", &["INBOX"], 20));
    own.labels
        .lock()
        .unwrap()
        .push(Label::new(FOLDER, "Clients"));
    let servers = crate::microsoft::servers("me@example.com");
    let refusing = crate::imap_mail::Client::shared_mailbox(
        TEAM.into(),
        "support@example.com".into(),
        &servers,
        crate::imap_mail::Credential::Password("unused".into()),
    );
    // Refused a moment ago: nothing is asked of the server until the wait ends.
    refusing.refuse_for_now();
    let delegated = Delegated::new(
        own.clone(),
        vec![Share {
            id: TEAM.into(),
            address: "support@example.com".into(),
            client: Arc::new(refusing),
        }],
    );
    let (email, start) = delegated.profile().unwrap();
    assert_eq!(email, "me@example.com");
    assert!(Points::read(&start).shared.is_empty());
    let labels = delegated.labels().unwrap();
    assert_eq!(labels.len(), 1);
    let (inbox, _) = delegated.threads_page(View::Inbox, None, 50, None).unwrap();
    assert_eq!(ids(&inbox), ["T2"]);
    *own.changes.lock().unwrap() = Changes {
        latest: "2".into(),
        threads: vec!["T2".into()],
        ..Changes::default()
    };
    assert_eq!(delegated.history(&start).unwrap().threads, ["T2"]);
    assert!(delegated.counts(&[format!("{TEAM};{FOLDER}")]).is_empty());
    // Opening the shared mailbox says why, and never signs the account out.
    let error = delegated
        .threads_page(View::Label(1), Some(&format!("{TEAM};{FOLDER}")), 50, None)
        .err()
        .unwrap();
    assert_eq!(
        error
            .downcast_ref::<Unavailable>()
            .map(|u| u.address.as_str()),
        Some("support@example.com")
    );
    assert!(!error.chain().any(|e| e.is::<SignedOut>()));
    assert!(error.to_string().starts_with(
        "Microsoft didn't let you open support@example.com. Check that you have Full Access"
    ));
    assert!(!error.to_string().contains('\u{2014}'));
}

#[test]
fn sending_and_search_stay_the_accounts_own() {
    let (own, team, delegated) = account();
    let outgoing = Outgoing {
        to: "ana@example.com".into(),
        subject: "Hi".into(),
        ..Outgoing::default()
    };
    delegated.send_message(&outgoing).unwrap();
    let saved = delegated.save_draft(None, &outgoing).unwrap();
    assert!(split(&saved.id).is_none());
    assert_eq!(own.sent.lock().unwrap().len(), 1);
    assert!(team.sent.lock().unwrap().is_empty());
    let label = delegated.create_label("New").unwrap();
    assert!(split(&label.id).is_none());
    assert_eq!(own.labels.lock().unwrap().len(), 2);
    // A draft kept in the shared mailbox is saved there, and sent from the account's own.
    let kept = team.save_draft(None, &outgoing).unwrap();
    let theirs = format!("{TEAM};{}", kept.id);
    let again = delegated.save_draft(Some(&theirs), &outgoing).unwrap();
    assert_eq!(again.id, theirs);
    delegated.send_saved_draft(&theirs).unwrap();
    assert_eq!(own.sent.lock().unwrap().len(), 2);
    assert!(team.sent.lock().unwrap().is_empty());
    assert!(team.drafts.lock().unwrap().is_empty());
    // A file of a shared mailbox's message is downloaded and attached anew.
    let forwarded = Outgoing {
        kept: vec![crate::mail::Attachment {
            message_id: format!("{TEAM};T1-1"),
            attachment_id: "1".into(),
            name: "a.pdf".into(),
            mime: "application/pdf".into(),
            size: 4,
            rfc_message_id: None,
        }],
        ..outgoing
    };
    delegated.send_message(&forwarded).unwrap();
    let sent = own.sent.lock().unwrap();
    let last = sent.last().unwrap();
    assert!(last.kept.is_empty());
    assert_eq!(last.files[0].bytes, b"file");
    assert_eq!(
        delegated.search_count("Subject").unwrap().unwrap().results,
        2
    );
}

#[test]
fn a_shared_mailbox_no_longer_read_leaves_its_store_and_its_threads_go() {
    let (_, _, delegated) = account();
    let store = Arc::new(Store::temp());
    // Kept by a shared mailbox since removed, and by the one still read.
    let removed = store.within("d4e5f6").unwrap();
    crate::imap_mail::keep_index_of(&removed, &["t1", "t2"]);
    store.within(TEAM).unwrap();
    delegated.keep_rows_in(&store);
    assert_eq!(store.within_ids(), [TEAM]);
    let changes = delegated.history("1").unwrap();
    assert_eq!(changes.threads, ["d4e5f6;t1", "d4e5f6;t2"]);
    // Gone from then on, and said once.
    let rows = delegated
        .summaries(&["d4e5f6;t1".to_string()], false)
        .unwrap();
    assert!(rows.len() == 1 && rows[0].is_none());
    assert!(delegated.history("1").unwrap().threads.is_empty());
}

/// The fill's threads (`Provider::threads`) go to each mailbox together, and come back in
/// the order asked for, up to where one stopped.
#[test]
fn the_fills_threads_are_each_mailboxs_own_in_order() {
    let (own, _team, delegated) = account();
    own.fill_threads.store(7, Ordering::SeqCst);
    assert_eq!(delegated.fill_threads(), 7, "as the account's own client");
    let shared = format!("{TEAM};T1");
    let ask = |ids: &[&str]| {
        let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
        delegated.threads(&ids)
    };
    let key = |thread: &Result<Vec<Message>>| thread.as_ref().unwrap()[0].key.clone();
    let all = ask(&["T2", &shared, "d4e5f6;T1", "T1"]);
    assert_eq!(all.len(), 4);
    assert_eq!(key(&all[0]), "T2-1");
    assert_eq!(key(&all[1]), format!("{TEAM};T1-1"));
    assert!(all[2].as_ref().is_err_and(crate::mail::is_gone));
    assert_eq!(key(&all[3]), "T1-1");
    // The account's own stops at a thread that fails: the rest are for the next step.
    own.fail_thread("T2", crate::testing::Failure::Offline, 1);
    let cut = ask(&["T1", "T2", &shared, "T1"]);
    assert_eq!(cut.len(), 3);
    assert!(cut[0].is_ok() && cut[1].is_err() && cut[2].is_ok());
}

/// A message from another account goes into the account's own folders only: a shared
/// mailbox's folder is refused, and neither mailbox gets it.
#[test]
fn a_message_from_another_account_is_refused_for_a_shared_mailboxs_folder() {
    let (own, team, delegated) = account();
    let raw = b"Message-ID: <moved@example.org>\r\n\r\nText\r\n";
    let state = crate::mail::Carried::default();
    let theirs = format!("{TEAM};{FOLDER}");
    let error = delegated
        .import_message(raw, &theirs, &state)
        .expect_err("refused");
    assert!(error.is::<OtherMailbox>(), "{error:#}");
    assert!(
        delegated
            .import_message(raw, &format!("nobody;{FOLDER}"), &state)
            .is_err()
    );
    assert!(own.imported.lock().unwrap().is_empty());
    assert!(team.imported.lock().unwrap().is_empty());
    delegated.import_message(raw, FOLDER, &state).unwrap();
    assert_eq!(own.imported.lock().unwrap().len(), 1);
    assert!(team.imported.lock().unwrap().is_empty());
}
