use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::super::fake::{self, Fake, ME, message};
use super::super::{Client, parse_session};
use super::*;
use crate::mail::{Change, Provider, Role, SHARED};
use crate::store::Store;

/// A server where the account has team@lab.test shared with it as `b`, its mail numbered
/// as the account's own is: one message each in the Inbox, both `T9`, message `M10`, both
/// recent (in the mail store's window).
fn shared_inbox() -> (Fake, Client) {
    let now = chrono::Utc::now().timestamp();
    let fake = Fake::start();
    fake.share("b", "team@lab.test");
    fake.deliver(
        &message("own@x.test", "Ana <ana@x.test>", ME, "Mine", "", "Hello me"),
        "inbox",
        &[],
        now - 2_000,
    );
    fake.deliver_to(
        "b",
        &message(
            "team@x.test",
            "Ben <ben@x.test>",
            "team@lab.test",
            "Quote request",
            "",
            "Hello team",
        ),
        "inbox",
        &[],
        now - 1_000,
    );
    let client = fake.client();
    (fake, client)
}

fn ids(rows: &[Summary]) -> Vec<&str> {
    rows.iter().map(|row| row.id.as_str()).collect()
}

/// A Stalwart session (as recorded): alice's own account `c`, the team's `b` (it may send)
/// and bob's `d` (it may not), and others that are not shared mail.
fn stalwart_session() -> Value {
    json!({
        "capabilities": { super::super::CORE: {}, MAIL: {} },
        "accounts": {
            "c": { "name": "alice@lab.test", "isPersonal": true,
                "accountCapabilities": { MAIL: {}, super::super::SUBMISSION: {} } },
            "b": { "name": "team@lab.test", "isPersonal": false, "isReadOnly": false,
                "accountCapabilities": { MAIL: {}, super::super::SUBMISSION: {} } },
            "d": { "name": "bob@lab.test", "isPersonal": false, "isReadOnly": false,
                "accountCapabilities": { MAIL: {} } },
            "e": { "name": "calendars only", "isPersonal": false, "accountCapabilities": {} },
            "f;x": { "name": "bad id", "isPersonal": false, "accountCapabilities": { MAIL: {} } },
            "colleague@company.com": { "name": "not an id", "isPersonal": false,
                "accountCapabilities": { MAIL: {} } },
            "g": { "name": "evil\nname", "isPersonal": false,
                "accountCapabilities": { MAIL: {} } },
        },
        "primaryAccounts": { MAIL: "c" },
        "username": "alice@lab.test",
        "apiUrl": "https://lab.test/jmap/",
        "downloadUrl": "https://lab.test/download/{accountId}/{blobId}/{name}?accept={type}",
        "uploadUrl": "https://lab.test/upload/{accountId}/",
        "state": "c0960",
    })
}

#[test]
fn the_session_lists_the_shared_mail_accounts() {
    let session = parse_session(&stalwart_session()).unwrap();
    assert_eq!(session.account_id, "c");
    let shared: Vec<(&str, &str)> = session
        .shared
        .iter()
        .map(|a| (a.id.as_str(), a.name.as_str()))
        .collect();
    // Not the own account, not one without mail, not an id that is not one (RFC 8620 1.2,
    // as the account's own is checked: no `;`, `@` or `.`); a name cut to plain text.
    assert_eq!(
        shared,
        [
            ("b", "team@lab.test"),
            ("d", "bob@lab.test"),
            ("g", "evil name")
        ]
    );
    // At most 16, by id.
    let mut many = stalwart_session();
    for n in 0..40 {
        many["accounts"][format!("s{n:02}")] =
            json!({ "name": "x", "isPersonal": false, "accountCapabilities": { MAIL: {} } });
    }
    let session = parse_session(&many).unwrap();
    assert_eq!(session.shared.len(), 16);
    assert_eq!(session.shared[0].id, "b");
    // A server with no shared account: none.
    let mut alone = stalwart_session();
    alone["accounts"] = json!({ "c": alone["accounts"]["c"].clone() });
    assert!(parse_session(&alone).unwrap().shared.is_empty());
}

#[test]
fn a_long_account_id_goes_by_a_short_key_of_its_own() {
    // Short ids are their own key; longer ones (a UUID, up to RFC 8620's 255) a digest,
    // one longer than a short id can be, so the two never meet.
    assert_eq!(key("b"), "b");
    assert_eq!(key("Abc-_123"), "Abc-_123");
    let uuid = "0f8c2b1e-6a7d-4c3e-9b5a-1d2e3f4a5b6c";
    let long = "x".repeat(255);
    for id in [uuid, long.as_str()] {
        let k = key(id);
        assert_eq!(k.len(), MOST_KEY + 1);
        assert!(k.starts_with('_') && is_id(&k), "{k}");
        assert_eq!(k, key(id), "stable");
    }
    assert_ne!(key(uuid), key(&long));
    let mut session = stalwart_session();
    session["accounts"][uuid] =
        json!({ "name": "uuid", "isPersonal": false, "accountCapabilities": { MAIL: {} } });
    session["accounts"][&long] =
        json!({ "name": "long", "isPersonal": false, "accountCapabilities": { MAIL: {} } });
    let shared = parse_session(&session).unwrap().shared;
    assert!(shared.iter().any(|a| a.id == uuid && a.key == key(uuid)));
    assert!(shared.iter().any(|a| a.id == long && a.key == key(&long)));

    // On the server: requests name the account's id, ids go by its key, and a label's
    // store record keeps a UUID mailbox id whole.
    let fake = Fake::start();
    fake.share(uuid, "team@lab.test");
    fake.deliver_to(
        uuid,
        &message(
            "t@x.test",
            "Ben <ben@x.test>",
            "team@lab.test",
            "Hi",
            "",
            "Hello",
        ),
        "inbox",
        &[],
        chrono::Utc::now().timestamp(),
    );
    let client = fake.client();
    let k = key(uuid);
    let inbox = client
        .labels()
        .unwrap()
        .into_iter()
        .find(|l| {
            l.shared
                .as_ref()
                .is_some_and(|s| s.role == Some(Role::Inbox))
        })
        .unwrap();
    assert_eq!(inbox.id, format!("{k};jmap-P1"));
    assert_eq!(inbox.shared.unwrap().group, k);
    let record = crate::listing::record(View::Label(0), Some(&format!("{k};jmap-{uuid}")));
    assert_eq!(record, format!("label-{k}jmap-{uuid}"));
    let (rows, _) =
        Provider::threads_page(&client, View::Label(0), Some(&inbox.id), 10, None).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].id.starts_with(&format!("{k};T")), "{}", rows[0].id);
    client.change(&rows[0].id, Change::Archive).unwrap();
    let mut model = fake.model();
    let team = model.of(uuid).unwrap();
    assert!(
        team.emails
            .values()
            .all(|m| m.mailboxes.iter().eq(["P2"].iter()))
    );
}

#[test]
fn a_shared_account_that_fails_leaves_the_accounts_own_working() {
    let (fake, client) = shared_inbox();
    let start = client.profile().unwrap().1;
    let labels = client.labels().unwrap();
    let inbox = "INBOX".to_string();
    let theirs = labels
        .iter()
        .find(|l| l.id == "b;jmap-P1")
        .unwrap()
        .id
        .clone();
    fake.model().of("b").unwrap().failing = true;
    // New mail of the account's own is still found, and the shared account's point kept.
    fake.deliver(
        &message("new@x.test", "Cy <cy@x.test>", ME, "New", "", "Hi"),
        "inbox",
        &[],
        chrono::Utc::now().timestamp(),
    );
    let changes = client.history(&start).unwrap();
    assert_eq!(changes.new_unread_inbox.len(), 1);
    assert_eq!(
        Points::read(&changes.latest).shared["b"],
        Points::read(&start).shared["b"]
    );
    // Counts, labels, the first listing and the point now: the account's own, and the
    // shared account's labels as last read.
    let counts = client.counts(&[inbox.clone(), theirs.clone()]);
    assert_eq!(counts[&inbox].0, 2);
    assert!(!counts.contains_key(&theirs));
    let labels = client.labels().unwrap();
    assert!(labels.iter().any(|l| l.id == theirs));
    let snapshot = client.listing_snapshot().unwrap().unwrap();
    assert!(snapshot.counts.contains_key(&inbox));
    assert!(client.profile().is_ok());
    // Back: it goes on from its point, and its change is found.
    fake.model().of("b").unwrap().failing = false;
    fake.deliver_to(
        "b",
        &message(
            "n@x.test",
            "Di <di@x.test>",
            "team@lab.test",
            "More",
            "",
            "Hi",
        ),
        "inbox",
        &[],
        chrono::Utc::now().timestamp(),
    );
    let after = client.history(&changes.latest).unwrap();
    assert!(
        after.threads.iter().any(|t| t.starts_with("b;")),
        "{:?}",
        after.threads
    );
    assert!(after.new_unread_inbox.is_empty());
}

#[test]
fn rows_of_a_shared_account_that_fails_are_not_said_gone() {
    let (fake, client) = shared_inbox();
    fake.model().of("b").unwrap().failing = true;
    // Asked for on their own (not by a sync): its failure is said, never "gone".
    assert!(
        client
            .summaries(&["T9".into(), "b;T9".into()], false)
            .is_err()
    );
    assert!(client.summaries(&["T9".into()], false).unwrap()[0].is_some());
}

#[test]
fn a_shared_account_whose_rows_cannot_be_read_keeps_them_and_catches_up() {
    use crate::mailstore::{self, MailStore};
    let (fake, client) = shared_inbox();
    let db = MailStore::temp();
    let now = chrono::Utc::now().timestamp();
    let kept = |view: View, label: Option<&str>| -> Vec<(String, String)> {
        db.page(view, label, None, 10)
            .unwrap()
            .rows
            .into_iter()
            .map(|r| (r.id.unwrap_or_default(), r.subject))
            .collect()
    };
    let team = Some("b;jmap-P1");
    mailstore::page(&client, &db, View::Inbox, None, None, 50).unwrap();
    mailstore::page(&client, &db, View::Label(0), team, None, 50).unwrap();
    let before = kept(View::Label(0), team);
    assert_eq!(before, [("b;T9".into(), "Quote request".into())]);
    // New mail in both; the team's changes are told, its rows cannot be read.
    fake.deliver(
        &message("n@x.test", "Cy <cy@x.test>", ME, "New", "", "Hi"),
        "inbox",
        &[],
        now,
    );
    fake.deliver_to(
        "b",
        &message(
            "t@x.test",
            "Di <di@x.test>",
            "team@lab.test",
            "Order",
            "",
            "Hi",
        ),
        "inbox",
        &[],
        now,
    );
    fake.model().of("b").unwrap().failing_reads = true;
    let synced = mailstore::sync(&client, &db, &[]).unwrap();
    // The account's own goes on; the team's rows are kept as they were, none said gone.
    assert!(synced.gone.is_empty(), "{:?}", synced.gone);
    assert_eq!(kept(View::Inbox, None)[0].1, "New");
    assert_eq!(kept(View::Label(0), team), before);
    // Again while it fails: the same.
    mailstore::sync(&client, &db, &[]).unwrap();
    assert_eq!(kept(View::Label(0), team), before);
    // Readable again: the next round brings its changes, from where it was.
    fake.model().of("b").unwrap().failing_reads = false;
    mailstore::sync(&client, &db, &[]).unwrap();
    let subjects: Vec<String> = kept(View::Label(0), team)
        .into_iter()
        .map(|r| r.1)
        .collect();
    assert_eq!(subjects, ["Order", "Quote request"]);
    assert_eq!(kept(View::Inbox, None).len(), 2);
    db.close();
}

#[test]
fn a_shared_account_not_found_for_a_moment_comes_back() {
    let (fake, client) = shared_inbox();
    let store = Arc::new(Store::temp());
    client.keep_rows_in(&store);
    let start = client.profile().unwrap().1;
    // Its thread known (listed, so in its index).
    Provider::threads_page(&client, View::Label(0), Some("b;jmap-P1"), 10, None).unwrap();
    let start = client.history(&start).unwrap().latest;
    fake.model().of("b").unwrap().missing = true;
    // Not found: its threads are said gone, and the sync reads them so (without asking
    // the account again), while the account's own goes on.
    let changes = client.history(&start).unwrap();
    assert_eq!(changes.threads, ["b;T9"]);
    let rows = client.summaries(&changes.threads, false).unwrap();
    assert!(rows[0].is_none());
    // Found again, the session still listing it: its ids are its own again, and the
    // change feed takes it up from its state then.
    fake.model().of("b").unwrap().missing = false;
    assert_eq!(
        client.summary("b;T9", false).unwrap().subject,
        "Quote request"
    );
    let changes = client.history(&changes.latest).unwrap();
    assert!(Points::read(&changes.latest).shared.contains_key("b"));
}

#[test]
fn a_shared_draft_keeps_a_file_of_the_accounts_own_from_the_accounts_own() {
    let (fake, client) = shared_inbox();
    let draft = fake.deliver_to(
        "b",
        &message("d@x.test", "team@lab.test", "ana@x.test", "Draft", "", "Hi"),
        "drafts",
        &["$draft", "$seen"],
        3_000,
    );
    // The account's own message `M10`, forwarded as a file: `M10` is a message of the
    // shared account's too.
    let mine = client.download("M10", crate::mail::ORIGINAL).unwrap();
    let theirs = client.download("b;M10", crate::mail::ORIGINAL).unwrap();
    assert_ne!(mine, theirs);
    let outgoing = Outgoing {
        to: "ana@x.test".into(),
        subject: "Fwd".into(),
        kept: vec![
            crate::mail::Attachment::original("M10", "Mine"),
            crate::mail::Attachment::original("b;M10", "Theirs"),
        ],
        ..Outgoing::default()
    };
    let saved = client
        .save_draft(Some(&format!("b;{draft}")), &outgoing)
        .unwrap();
    assert!(saved.id.starts_with("b;"), "{}", saved.id);
    let files = client.draft(&saved.id).unwrap().attachments;
    // Each file as it was (but for the line break a message part ends with).
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim_end().to_string();
    let mut attached: Vec<String> = files
        .iter()
        .map(|file| {
            text(
                &client
                    .download(&file.message_id, &file.attachment_id)
                    .unwrap(),
            )
        })
        .collect();
    attached.sort();
    let mut wanted = [text(&mine), text(&theirs)];
    wanted.sort();
    assert_eq!(attached, wanted);
}

#[test]
fn a_label_no_longer_shared_lists_as_gone() {
    let (fake, client) = shared_inbox();
    let start = client.profile().unwrap().1;
    fake.unshare("b");
    client.history(&start).unwrap();
    let Err(error) = Provider::threads_page(&client, View::Label(0), Some("b;jmap-P1"), 10, None)
    else {
        panic!("listed a label no longer shared");
    };
    assert!(format!("{error:#}").contains("label"), "{error:#}");
}

#[test]
fn counts_of_a_shared_account_that_fails_are_not_settled() {
    let (fake, client) = shared_inbox();
    let asked: Vec<String> = vec!["INBOX".into(), "b;jmap-P1".into(), "nothing".into()];
    fake.model().of("b").unwrap().failing = true;
    let counts = client.counts(&asked);
    assert!(counts.contains_key("INBOX") && !counts.contains_key("b;jmap-P1"));
    let clock = Provider::count_clock(&client).unwrap();
    let due = |id: &str| clock.due(&[id.to_string()], Duration::from_secs(60));
    assert!(!due("INBOX") && !due("nothing"));
    assert!(due("b;jmap-P1"));
}

#[test]
fn ids_that_collide_across_accounts_stay_apart() {
    let (fake, client) = shared_inbox();
    // The shared account's folders, with their roles, beside the account's own labels.
    let labels = client.labels().unwrap();
    let inbox = labels
        .iter()
        .find(|l| {
            l.shared
                .as_ref()
                .is_some_and(|s| s.role == Some(Role::Inbox))
        })
        .unwrap();
    assert_eq!(inbox.id, "b;jmap-P1");
    let place = inbox.shared.as_ref().unwrap();
    assert_eq!(
        (place.group.as_str(), place.name.as_str()),
        ("b", "team@lab.test")
    );
    let clients = labels.iter().find(|l| l.name == "Clients").unwrap();
    assert_eq!(clients.shared.as_ref().unwrap().role, None);
    assert!(
        labels
            .iter()
            .all(|l| l.shared.is_some() == l.id.starts_with("b;"))
    );
    // The account's Inbox has its own message alone.
    let (own, _) = client.threads_page(View::Inbox, None, 10, None).unwrap();
    assert_eq!(ids(&own), ["T9"]);
    assert!(!own[0].labels.iter().any(|l| l == SHARED));
    // The shared Inbox has the team's, the same ids on the server, kept apart here.
    let (theirs, _) = client
        .threads_page(View::Label(0), Some("b;jmap-P1"), 10, None)
        .unwrap();
    assert_eq!(ids(&theirs), ["b;T9"]);
    assert_eq!(theirs[0].subject, "Quote request");
    assert_eq!(theirs[0].labels, ["b;jmap-P1", "UNREAD", SHARED]);
    assert_eq!(
        theirs[0].message_labels,
        [vec!["b;jmap-P1", "UNREAD", SHARED]]
    );
    let (rows, _) =
        Provider::messages_page(&client, View::Label(0), Some("b;jmap-P1"), 10, None).unwrap();
    assert_eq!(ids(&rows), ["m:b;T9:b;M10"]);
    // Each read from its own account.
    assert_eq!(client.thread("T9").unwrap()[0].snippet, "Hello me");
    let read = client.thread("b;T9").unwrap();
    assert_eq!(read[0].key, "b;M10");
    assert_eq!(read[0].bin, None);
    assert_eq!(client.message("m:b;T9:b;M10").unwrap().key, "b;M10");
    assert_eq!(
        client.summary("b;T9", false).unwrap().subject,
        "Quote request"
    );
    let summaries = client
        .summaries(&["T9".into(), "b;T9".into()], false)
        .unwrap();
    assert_eq!(summaries[0].as_ref().unwrap().subject, "Mine");
    assert_eq!(summaries[1].as_ref().unwrap().id, "b;T9");
    // Its raw message is downloaded with its own account's id in the URL.
    let raw = client.download("b;M10", crate::mail::ORIGINAL).unwrap();
    assert!(String::from_utf8_lossy(&raw).contains("Hello team"));
    let asked = fake.model().asked.clone();
    assert!(
        asked
            .iter()
            .any(|(_, _, path)| path.starts_with("/jmap/download/b/")),
        "{asked:?}"
    );
    // An id whose account part is not a shared account's is the account's own.
    assert!(client.thread("x;T9").is_err());
    // Every request for the shared account named it.
    for request in fake.requests() {
        for call in request.as_array().unwrap() {
            let account = call[1]["accountId"].as_str().unwrap();
            assert!(account == fake::ACCOUNT || account == "b", "{call}");
        }
    }
}

#[test]
fn the_mail_store_keeps_both_accounts_rows_apart() {
    use crate::mailstore::{self, MailStore};
    let (_fake, client) = shared_inbox();
    let db = MailStore::temp();
    let listed = |view: View, label: Option<&str>| -> Vec<String> {
        mailstore::page(&client, &db, view, label, None, 50)
            .unwrap()
            .rows
            .iter()
            .filter_map(|r| r.id.clone())
            .collect()
    };
    assert_eq!(listed(View::Inbox, None), ["T9"]);
    assert_eq!(listed(View::Label(0), Some("b;jmap-P1")), ["b;T9"]);
    assert_eq!(listed(View::AllMail, None), ["T9"]);
    // As kept: each in its own mailbox, with its own subject.
    let kept = |view: View, label: Option<&str>| -> Vec<(String, String)> {
        db.page(view, label, None, 10)
            .unwrap()
            .rows
            .into_iter()
            .map(|r| (r.id.unwrap_or_default(), r.subject))
            .collect()
    };
    assert_eq!(kept(View::Inbox, None), [("T9".into(), "Mine".into())]);
    assert_eq!(
        kept(View::Label(0), Some("b;jmap-P1")),
        [("b;T9".into(), "Quote request".into())]
    );
    db.close();
}

#[test]
fn archive_trash_and_moves_stay_in_the_shared_account() {
    let (fake, client) = shared_inbox();
    let at = |account: &str| -> Vec<String> {
        let mut model = fake.model();
        let model = model.of(account).unwrap();
        model.emails["M10"].mailboxes.iter().cloned().collect()
    };
    // Trash and Archive are its own (P7 and P2), never the account's.
    client.change("b;T9", Change::Trash).unwrap();
    assert_eq!(at("b"), ["P7"]);
    assert_eq!(at(fake::ACCOUNT), ["P1"]);
    let (trash, _) = client
        .threads_page(View::Label(0), Some("b;jmap-P7"), 10, None)
        .unwrap();
    assert_eq!(ids(&trash), ["b;T9"]);
    assert!(
        client
            .threads_page(View::Trash, None, 10, None)
            .unwrap()
            .0
            .is_empty()
    );
    client.change("b;T9", Change::Untrash).unwrap();
    assert_eq!(at("b"), ["P1"]);
    client.change_many(&["b;T9".into()], Change::Archive)[0]
        .as_ref()
        .unwrap();
    assert_eq!(at("b"), ["P2"]);
    // A move between its own folders.
    client
        .relabel("b;T9", &["b;jmap-P4"], &["b;jmap-P2"])
        .unwrap();
    assert_eq!(at("b"), ["P4"]);
    assert_eq!(at(fake::ACCOUNT), ["P1"]);
}

#[test]
fn a_move_out_of_an_inbox_lands_in_its_folder_alone_in_both_accounts() {
    // The app's Move to out of an inbox: into the folder, then archived out of the inbox.
    let (fake, client) = shared_inbox();
    let mine = client.create_label("Clients").unwrap();
    let at = |account: &str| -> Vec<String> {
        let mut model = fake.model();
        let model = model.of(account).unwrap();
        model.emails["M10"].mailboxes.iter().cloned().collect()
    };
    let own = mine.id.trim_start_matches("jmap-").to_string();
    for (thread, folder, account, lands) in [
        ("T9", mine.id.as_str(), fake::ACCOUNT, own.as_str()),
        ("b;T9", "b;jmap-P4", "b", "P4"),
    ] {
        client.relabel(thread, &[folder], &[]).unwrap();
        client.change(thread, Change::Archive).unwrap();
        // In the folder only: not the inbox, not the Archive.
        assert_eq!(at(account), [lands], "{account}");
        client.relabel(thread, &["INBOX"], &[folder]).unwrap();
        assert_eq!(at(account), ["P1"], "{account}");
    }
}

#[test]
fn moves_across_accounts_are_refused() {
    let (fake, client) = shared_inbox();
    fake.share("d", "bob@lab.test");
    let label = client.create_label("Mine").unwrap();
    let across = |result: Result<()>| {
        let error = result.unwrap_err();
        assert!(error.is::<OtherMailbox>(), "{error:#}");
    };
    across(client.relabel("b;T9", &[&label.id], &[]));
    across(client.relabel("T9", &["b;jmap-P4"], &[]));
    across(client.add_label("b;T9", "d;jmap-P4"));
    // Many at once: only the threads it is refused for fail.
    let results = client.relabel_many(&["T9".into(), "b;T9".into()], &[&label.id], &[]);
    assert!(results[0].is_ok());
    across(results.into_iter().nth(1).unwrap());
    // Nothing moved in the shared account, and no id of the account's own was sent to it
    // (Stalwart would take its mailbox `P…` for the shared account's of the same id).
    let mut model = fake.model();
    let team = model.of("b").unwrap();
    assert_eq!(
        team.emails["M10"].mailboxes.iter().collect::<Vec<_>>(),
        ["P1"]
    );
    let mine = label.id.trim_start_matches("jmap-").to_string();
    for request in &model.requests {
        for call in request.as_array().unwrap() {
            if call[1]["accountId"] == "b" {
                assert!(!call[1].to_string().contains(&mine), "{call}");
            }
        }
    }
}

#[test]
fn a_shared_account_without_a_role_mailbox_refuses_it() {
    let (fake, client) = shared_inbox();
    // As bob's share: an Inbox and nothing else of the roles.
    fake.model()
        .of("b")
        .unwrap()
        .mailboxes
        .retain(|m| matches!(m.role.as_deref(), None | Some("inbox")));
    for (change, said) in [
        (Change::Trash, "This mailbox has no Trash."),
        (Change::Spam, "This mailbox has no Spam."),
        (Change::Archive, "This mailbox has no Archive."),
    ] {
        let error = client.change("b;T9", change).unwrap_err();
        assert_eq!(error.to_string(), said);
    }
    // Never the account's own Trash or Archive, and no Archive made in the shared one.
    let mut model = fake.model();
    assert_eq!(
        model.emails["M10"].mailboxes.iter().collect::<Vec<_>>(),
        ["P1"]
    );
    let team = model.of("b").unwrap();
    assert_eq!(
        team.emails["M10"].mailboxes.iter().collect::<Vec<_>>(),
        ["P1"]
    );
    assert_eq!(team.mailboxes.len(), 2);
}

#[test]
fn a_refusal_of_a_read_only_share_is_told() {
    let (fake, client) = shared_inbox();
    fake.model()
        .of("b")
        .unwrap()
        .refuse_update
        .insert("M10".into(), "forbidden".into());
    let error = client.change("b;T9", Change::MarkRead).unwrap_err();
    assert!(super::super::refused_for(&error, "forbidden"), "{error:#}");
    // The account's own is not held up by it.
    client.change("T9", Change::MarkRead).unwrap();
}

#[test]
fn a_draft_in_a_shared_account_is_sent_from_the_accounts_own() {
    let (fake, client) = shared_inbox();
    let draft = fake.deliver_to(
        "b",
        &message(
            "d@x.test",
            "team@example.com",
            "ana@x.test",
            "Draft",
            "",
            "Hi",
        ),
        "drafts",
        &["$draft", "$seen"],
        3_000,
    );
    let id = format!("b;{draft}");
    assert_eq!(client.draft(&id).unwrap().id, id);
    client.send_saved_draft(&id).unwrap();
    let mut model = fake.model();
    // Submitted by the account's own, from the address the draft was written from...
    assert_eq!(model.submissions.len(), 1);
    assert_eq!(model.submissions[0]["spec"]["identityId"], "I2");
    // ...and gone from the shared Drafts.
    assert!(!model.of("b").unwrap().emails.contains_key(&draft));
}

#[test]
fn a_shared_draft_discarded_elsewhere_is_never_sent() {
    let (fake, client) = shared_inbox();
    let draft = fake.deliver_to(
        "b",
        &message(
            "d@x.test",
            "team@example.com",
            "ana@x.test",
            "Draft",
            "",
            "Hi",
        ),
        "drafts",
        &["$draft", "$seen"],
        3_000,
    );
    let id = format!("b;{draft}");
    let outgoing = crate::mail::Outgoing::from(&client.draft(&id).unwrap());
    fake.model().of("b").unwrap().emails.remove(&draft);
    let error = client.send_draft(&id, &outgoing).unwrap_err();
    assert!(error.is::<crate::mail::DraftGone>(), "{error:#}");
    let error = client.send_saved_draft(&id).unwrap_err();
    assert!(error.is::<crate::mail::DraftGone>(), "{error:#}");
    assert!(fake.model().submissions.is_empty());
}

#[test]
fn counts_badge_and_notifications_leave_shared_mail_out() {
    let (fake, client) = shared_inbox();
    let start = client.profile().unwrap().1;
    fake.deliver_to(
        "b",
        &message(
            "team2@x.test",
            "Cleo <c@x.test>",
            "team@lab.test",
            "Order",
            "",
            "More",
        ),
        "inbox",
        &[],
        4_000,
    );
    fake.model().of("b").unwrap().add(
        message(
            "team3@x.test",
            "Dan <d@x.test>",
            "team@lab.test",
            "Filed",
            "",
            "Away",
        )
        .as_bytes(),
        &["P4".into()],
        &[],
        4_500,
    );
    fake.deliver_to(
        "b",
        &message(
            "team4@x.test",
            "team@lab.test",
            "e@x.test",
            "Draft",
            "",
            "Hi",
        ),
        "drafts",
        &["$draft", "$seen"],
        5_000,
    );
    let changes = client.history(&start).unwrap();
    assert_eq!(changes.threads.len(), 3, "{changes:?}");
    assert!(changes.threads.iter().all(|t| t.starts_with("b;")));
    assert!(changes.new_unread_inbox.is_empty());
    assert!(changes.new_unread_elsewhere.is_empty());
    let counts = client.counts(&[
        "INBOX".into(),
        "b;jmap-P1".into(),
        "b;jmap-P3".into(),
        "b;jmap-P4".into(),
    ]);
    assert_eq!(counts["INBOX"], (1, 0));
    assert_eq!(counts["b;jmap-P1"], (2, 0));
    // Its Drafts counts every thread, as the account's own does.
    assert_eq!(counts["b;jmap-P3"], (0, 1));
    assert_eq!(counts["b;jmap-P4"], (1, 0));
    // The unread filed in its folders is not the badge's.
    assert_eq!(client.unread_elsewhere().unwrap(), 0);
}

#[test]
fn the_change_feed_point_holds_every_account() {
    let (fake, client) = shared_inbox();
    let store = Arc::new(Store::temp());
    client.keep_rows_in(&store);
    // A point kept before there were shared accounts is the account's own alone: the
    // shared one starts from now, with nothing to say yet.
    let plain = client.email_state().unwrap();
    let changes = client.history(&plain).unwrap();
    assert!(changes.threads.is_empty(), "{changes:?}");
    let point = Points::read(&changes.latest);
    assert_eq!(point.own, plain);
    assert_eq!(point.shared.keys().collect::<Vec<_>>(), ["b"]);
    // A change there is said, its thread the shared account's.
    client
        .threads_page(View::Label(0), Some("b;jmap-P1"), 10, None)
        .unwrap();
    client.change("b;T9", Change::Star).unwrap();
    let changes = client.history(&changes.latest).unwrap();
    assert_eq!(changes.threads, ["b;T9"]);
    // A point too large to be one is expired.
    let error = client.history(&"x".repeat(MOST_POINT + 1)).unwrap_err();
    assert!(error.is::<HistoryExpired>());
    // A large one with accounts that are not shared (any more) is read, and they leave it.
    let mut large = Points::read(&changes.latest);
    for n in 0..8 {
        large.shared.insert(format!("old{n}"), "s".repeat(1000));
    }
    let large = large.text();
    assert!(large.len() > 8_000);
    let changes = client.history(&large).unwrap();
    assert!(changes.threads.is_empty(), "{changes:?}");
    assert_eq!(
        Points::read(&changes.latest)
            .shared
            .keys()
            .collect::<Vec<_>>(),
        ["b"]
    );
    // A new account shared: it joins from its state then.
    fake.share("d", "bob@lab.test");
    let mut latest = changes.latest;
    for _ in 0..2 {
        // The session is asked for again once an answer says it moved.
        latest = client.history(&latest).unwrap().latest;
    }
    assert_eq!(
        Points::read(&latest).shared.keys().collect::<Vec<_>>(),
        ["b", "d"]
    );
    // One no longer shared: its threads are said to change and are gone, its index too.
    assert!(
        store
            .load::<super::super::sync::Index>("jmap-index-b")
            .is_some()
    );
    fake.unshare("b");
    fake.unshare("d");
    // Said at once, though the session kept still lists them.
    let changes = client.history(&latest).unwrap();
    assert_eq!(changes.threads, ["b;T9"]);
    // None left: the account's own point alone, as before.
    assert_eq!(changes.latest, client.email_state().unwrap());
    assert!(client.summaries(&["b;T9".into()], false).unwrap()[0].is_none());
    assert!(client.thread("b;T9").is_err());
    assert!(
        store
            .load::<super::super::sync::Index>("jmap-index-b")
            .is_none()
    );
}

#[test]
fn without_shared_accounts_the_point_is_the_accounts_own() {
    let fake = Fake::start();
    let client = fake.client();
    let (_, point) = client.profile().unwrap();
    assert_eq!(point, client.email_state().unwrap());
    let snapshot = client.listing_snapshot().unwrap().unwrap();
    assert_eq!(snapshot.history_id, point);
    assert!(snapshot.labels.iter().all(|l| l.shared.is_none()));
    assert_eq!(client.history(&point).unwrap().latest, point);
}

#[test]
fn a_first_listing_has_every_account() {
    let (_fake, client) = shared_inbox();
    let snapshot = client.listing_snapshot().unwrap().unwrap();
    let point = Points::read(&snapshot.history_id);
    assert_eq!(point.shared.keys().collect::<Vec<_>>(), ["b"]);
    assert!(snapshot.labels.iter().any(|l| l.id == "b;jmap-P1"));
    assert_eq!(snapshot.counts.get("b;jmap-P1"), Some(&(1, 0)));
    assert!(
        client
            .history(&snapshot.history_id)
            .unwrap()
            .threads
            .is_empty()
    );
}

#[test]
fn a_change_in_a_shared_account_wakes_the_app() {
    let (fake, client) = shared_inbox();
    client.profile().unwrap();
    // The stream's first event says where things are; a change after it wakes.
    assert!(!client.wait_for_change(Duration::from_millis(400)));
    let deliverer = {
        let model = fake.model.clone();
        let changed = fake.changed.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let mut model = model.lock().unwrap();
            let team = model.of("b").unwrap();
            let inbox = team.role("inbox");
            team.add(
                message("e1@x.test", "x@x.test", "team@lab.test", "Ping", "", "!").as_bytes(),
                &[inbox],
                &[],
                5,
            );
            drop(model);
            changed.notify_all();
        })
    };
    assert!(client.wait_for_change(Duration::from_secs(10)));
    deliverer.join().unwrap();
    // Stalwart's event names the shared account alone.
    let event = r#"{"@type":"StateChange","changed":{"b":{"Thread":"sb2","Mailbox":"sb2","EmailDelivery":"sb2","Email":"sb2"}}}"#;
    let mut known = HashMap::new();
    let accounts = ["c".to_string(), "b".to_string()];
    let first = super::super::events::changed_states(event, &accounts, &mut known, false);
    assert_eq!(first, Some(true));
    let only_own = ["c".to_string()];
    assert_eq!(
        super::super::events::changed_states(event, &only_own, &mut HashMap::new(), false),
        Some(false)
    );
}

#[test]
fn scoped_ids_read_back_only_for_their_own_account() {
    assert_eq!(scoped_row("b", "T9"), "b;T9");
    assert_eq!(scoped_row("b", "m:T9:M10"), "m:b;T9:b;M10");
    // A Mailflare thread id (a Message-ID, colons and all) keeps its shape.
    let thread = "a:b.c@x.test";
    let row = scoped_row("b", &crate::mail::message_row_id(thread, "M1"));
    assert_eq!(
        split_row(&row),
        Some(("b", crate::mail::message_row_id(thread, "M1")))
    );
    assert_eq!(split("b;jmap-P1"), Some(("b", "jmap-P1")));
    for plain in ["T9", "jmap-P1", ";x", "b;", "a.b;c", "m:b;T9:M10"] {
        assert!(split_row(plain).is_none(), "{plain}");
    }
}
