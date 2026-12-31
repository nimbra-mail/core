//! A message put into a mailbox from another account (`Provider::import_message`), against
//! the scripted server (`fake.rs`).

use super::super::fake::{Fake, ME, Model, Trouble, message};
use super::super::mapping::LABEL_PREFIX;
use super::super::*;
use crate::mail::{Carried, NoMessageId, NotKept, OtherMailbox, Provider};

/// A message as another account had it.
fn raw() -> String {
    message(
        "q1@far.test",
        "Cy <cy@far.test>",
        "you@far.test",
        "Quote",
        "",
        "As agreed.",
    )
}

/// Read and starred, received at a moment of its own.
fn was() -> Carried {
    Carried {
        unread: false,
        starred: true,
        received_ms: Some(1_700_000_000_000),
    }
}

/// A server, its client and the label of a folder "Work" on it.
fn work() -> (Fake, Client, String) {
    let fake = Fake::start();
    let client = fake.client();
    let work = client.create_label("Work").unwrap().id;
    // The mailboxes are known from here on: the next request is the import's own.
    client.labels().unwrap();
    (fake, client, work)
}

/// The ids of the messages in the mailbox of `label`, in the order they came.
fn held(fake: &Fake, label: &str) -> Vec<String> {
    let mailbox = label.strip_prefix(LABEL_PREFIX).unwrap_or(label);
    let model = fake.model();
    let mut there: Vec<(u64, String)> = (model.emails.values())
        .filter(|mail| mail.mailboxes.contains(mailbox))
        .map(|mail| (mail.id[1..].parse().unwrap(), mail.id.clone()))
        .collect();
    there.sort();
    there.into_iter().map(|(_, id)| id).collect()
}

/// The number of `Email/import` calls made so far.
fn imports(fake: &Fake) -> usize {
    let requests = fake.requests();
    let calls = requests.iter().filter_map(|calls| calls.as_array());
    calls
        .flatten()
        .filter(|call| call[0] == "Email/import")
        .count()
}

#[test]
fn a_message_is_put_in_the_folder_with_what_it_keeps() {
    let (fake, client, work) = work();
    let row = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    let there = held(&fake, &work);
    assert_eq!(there.len(), 1);
    let model = fake.model();
    let mail = &model.emails[&there[0]];
    assert_eq!(mail.raw, raw().as_bytes());
    assert!(mail.keywords.contains("$seen") && mail.keywords.contains("$flagged"));
    assert_eq!(mail.received, 1_700_000_000);
    assert_eq!(mail.mailboxes.len(), 1);
    assert_eq!(row, crate::mail::message_row_id(&mail.thread, &mail.id));
}

#[test]
fn an_unread_message_without_a_star_stays_so_and_is_dated_now_without_a_date() {
    let (fake, client, work) = work();
    let state = Carried::default();
    let unread = Carried {
        unread: true,
        ..state
    };
    client
        .import_message(raw().as_bytes(), &work, &unread)
        .unwrap();
    let there = held(&fake, &work);
    let model = fake.model();
    let mail = &model.emails[&there[0]];
    assert!(mail.keywords.is_empty(), "{:?}", mail.keywords);
    assert!(mail.received >= 2_000_000_000);
}

#[test]
fn asked_twice_it_is_there_once() {
    let (fake, client, work) = work();
    let first = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    let again = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    assert_eq!(first, again);
    assert_eq!(held(&fake, &work).len(), 1);
    assert_eq!(imports(&fake), 1);
    // In another folder it is another copy: the one in Work is left alone.
    client
        .import_message(raw().as_bytes(), "INBOX", &was())
        .unwrap();
    assert_eq!(held(&fake, &work).len(), 1);
    let inbox = fake.model().role("inbox");
    assert_eq!(held(&fake, &inbox).len(), 1);
}

#[test]
fn it_is_found_where_the_server_does_not_search_the_message_id() {
    let (fake, client, work) = work();
    fake.model().no_message_id_search = true;
    let first = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    let again = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    assert_eq!(first, again);
    assert_eq!(held(&fake, &work).len(), 1);
}

#[test]
fn another_message_with_the_same_message_id_does_not_count_as_there() {
    let (fake, client, work) = work();
    let other = message(
        "q1@far.test",
        "Cy <cy@far.test>",
        "you@far.test",
        "Quote",
        "",
        "Something else.",
    );
    client
        .import_message(other.as_bytes(), &work, &was())
        .unwrap();
    client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    assert_eq!(held(&fake, &work).len(), 2);
    // Nor one whose Message-ID only has this one inside it.
    let near = raw().replace("q1@far.test", "xq1@far.test");
    client
        .import_message(near.as_bytes(), &work, &was())
        .unwrap();
    assert_eq!(held(&fake, &work).len(), 3);
}

#[test]
fn an_answer_that_never_came_is_looked_for_and_not_sent_again() {
    let (fake, client, work) = work();
    // The look in the folder, then the import carried out and its answer lost.
    fn lose_next(model: &mut Model) {
        model.trouble = Some(Trouble::DropAnswer);
    }
    fake.model().after_request = Some(lose_next);
    let row = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    assert_eq!(held(&fake, &work).len(), 1);
    assert_eq!(
        client
            .import_message(raw().as_bytes(), &work, &was())
            .unwrap(),
        row
    );
    assert_eq!(imports(&fake), 1);
}

#[test]
fn an_import_the_server_failed_is_not_there_and_says_so() {
    let (fake, client, work) = work();
    fn fail_next(model: &mut Model) {
        model.trouble = Some(Trouble::Status(503));
    }
    fake.model().after_request = Some(fail_next);
    let failed = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap_err();
    assert!(failed.is::<crate::mail::MayHaveArrived>(), "{failed:#}");
    assert!(held(&fake, &work).is_empty());
    // Refused, as by a server over its quota: nothing is there, and it can be asked again.
    fake.model().refuse_import = Some("overQuota");
    assert!(
        client
            .import_message(raw().as_bytes(), &work, &was())
            .is_err()
    );
    assert!(held(&fake, &work).is_empty());
    client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    assert_eq!(held(&fake, &work).len(), 1);
}

#[test]
fn what_cannot_be_put_there_is_refused_before_anything_is_sent() {
    let (fake, client, work) = work();
    let no_id = raw().replace("Message-ID: <q1@far.test>\r\n", "");
    let failed = client
        .import_message(no_id.as_bytes(), &work, &was())
        .unwrap_err();
    assert!(failed.is::<NoMessageId>(), "{failed:#}");
    // A folder that is not there (any more), and what is no folder.
    for label in [format!("{LABEL_PREFIX}P99"), "UNREAD".to_string()] {
        assert!(
            client
                .import_message(raw().as_bytes(), &label, &was())
                .is_err()
        );
    }
    // A shared account's folder: not the account's own.
    fake.share("b", "team@lab.test");
    let shared = client.labels().unwrap();
    let theirs = (shared.iter())
        .find(|label| crate::scoping::split(&label.id).is_some())
        .expect("a shared account's label");
    let failed = client
        .import_message(raw().as_bytes(), &theirs.id, &was())
        .unwrap_err();
    assert!(failed.is::<OtherMailbox>(), "{failed:#}");
    assert_eq!(imports(&fake), 0);
    assert!(held(&fake, &work).is_empty());
}

#[test]
fn a_message_the_server_keeps_once_is_put_in_the_folder_too() {
    let (fake, client, work) = work();
    fake.model().one_copy = true;
    let inbox = fake.model().role("inbox");
    let trash = fake.model().role("trash");
    // In the inbox already: it gets the folder beside it, and stays as it is.
    let kept = fake.deliver(&raw(), "inbox", &[], 1_000);
    let row = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    assert_eq!(held(&fake, &work), std::slice::from_ref(&kept));
    assert_eq!(held(&fake, &inbox), std::slice::from_ref(&kept));
    assert!(fake.model().emails[&kept].keywords.is_empty());
    assert!(row.ends_with(&format!(":{kept}")), "{row}");
    // In Trash: it comes out of it.
    let other = raw().replace("q1@far.test", "q2@far.test");
    let binned = fake.deliver(&other, "trash", &["$seen"], 2_000);
    client
        .import_message(other.as_bytes(), &work, &was())
        .unwrap();
    assert_eq!(held(&fake, &work), [kept, binned]);
    assert!(held(&fake, &trash).is_empty());
}

#[test]
fn where_a_message_is_in_one_mailbox_only_the_one_kept_is_moved() {
    let fake = Fake::start();
    fake.model().max_mailboxes = Some(1);
    fake.model().one_copy = true;
    let client = fake.client();
    let work = client.create_label("Work").unwrap().id;
    let inbox = fake.model().role("inbox");
    let kept = fake.deliver(&raw(), "inbox", &[], 1_000);
    client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    assert_eq!(held(&fake, &work), [kept]);
    assert!(held(&fake, &inbox).is_empty());
}

#[test]
fn a_message_the_server_put_elsewhere_is_not_said_to_be_there() {
    let (fake, client, work) = work();
    // After the look in the folder comes the import: what it made goes to Trash at once.
    fn then_bin(model: &mut Model) {
        model.after_request = Some(|model| {
            let trash = model.role("trash");
            let newest = (model.emails.values())
                .max_by_key(|mail| mail.id[1..].parse::<u64>().unwrap())
                .map(|mail| mail.id.clone())
                .unwrap();
            let mail = model.emails.get_mut(&newest).unwrap();
            mail.mailboxes = [trash].into_iter().collect();
        });
    }
    fake.model().after_request = Some(then_bin);
    let failed = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap_err();
    assert!(failed.is::<NotKept>(), "{failed:#}");
}

#[test]
fn a_reply_joins_its_conversation_and_none_of_it_is_new_mail() {
    let fake = Fake::start();
    let client = fake.client();
    let (_, point) = client.profile().unwrap();
    let unread = Carried {
        unread: true,
        ..Carried::default()
    };
    let first = client
        .import_message(raw().as_bytes(), "INBOX", &unread)
        .unwrap();
    let reply = message(
        "q2@far.test",
        "Cy <cy@far.test>",
        "you@far.test",
        "Re: Quote",
        "In-Reply-To: <q1@far.test>\r\nReferences: <q1@far.test>\r\n",
        "And the rest.",
    );
    let second = client
        .import_message(reply.as_bytes(), "INBOX", &unread)
        .unwrap();
    let thread = crate::mail::thread_of_row(&first).to_string();
    assert_eq!(crate::mail::thread_of_row(&second), thread);
    // The conversation is told as changed, but not as mail that arrived.
    let changes = client.history(&point).unwrap();
    assert_eq!(changes.threads, [thread]);
    assert!(changes.new_unread_inbox.is_empty());
    assert!(changes.new_unread_elsewhere.is_empty());
    // Mail that does arrive afterwards is told.
    let news = fake.deliver(
        &message("n1@x.test", "Ana <ana@x.test>", ME, "News", "", "Hi"),
        "inbox",
        &[],
        9_000,
    );
    let changes = client.history(&changes.latest).unwrap();
    assert_eq!(
        changes.new_unread_inbox,
        [fake.model().emails[&news].thread.clone()]
    );
}
