//! No message is lost, doubled or hidden, whatever the server refuses or the connection
//! drops.
use std::sync::Arc;

use super::fake::{Fake, ME, Trouble, message};
use super::*;
use crate::mail::{Bin, Change, Outgoing, Provider, View};
use crate::store::Store;

fn letter(subject: &str) -> Outgoing {
    Outgoing {
        to: "ana@x.test".into(),
        subject: subject.into(),
        body: "Hello there".into(),
        ..Outgoing::default()
    }
}

/// How many messages are in the mailbox with this role.
fn in_role(fake: &Fake, role: &str) -> usize {
    let model = fake.model();
    let id = model.role(role);
    model
        .emails
        .values()
        .filter(|m| m.mailboxes.contains(&id))
        .count()
}

/// A question in the inbox and the user's own answer in Sent: (thread, question, answer).
fn question(fake: &Fake) -> (String, String, String) {
    let q = message("q1@x.test", "Ana <ana@x.test>", ME, "Q", "", "?");
    let q = fake.deliver(&q, "inbox", &["$seen"], 1_000);
    let a = message(
        "q2@x.test",
        ME,
        "ana@x.test",
        "Re: Q",
        "In-Reply-To: <q1@x.test>\r\n",
        "!",
    );
    let a = fake.deliver(&a, "sent", &["$seen"], 2_000);
    let thread = fake.model().emails[&q].thread.clone();
    (thread, q, a)
}

fn boxes(fake: &Fake, id: &str) -> Vec<String> {
    let model = fake.model();
    let Some(mail) = model.emails.get(id) else {
        return vec!["DESTROYED".into()];
    };
    let mut names: Vec<String> = mail
        .mailboxes
        .iter()
        .map(|id| {
            model
                .mailboxes
                .iter()
                .find(|b| &b.id == id)
                .unwrap()
                .name
                .clone()
        })
        .collect();
    names.sort();
    names
}

#[test]
fn deleting_a_label_keeps_mail_past_the_servers_query_limit() {
    let fake = Fake::start();
    let client = fake.client();
    let work = client.create_label("Work").unwrap();
    let mailbox = work.id.strip_prefix("jmap-").unwrap().to_string();
    for n in 0..5 {
        let raw = message(&format!("w{n}@x.test"), "x@x.test", ME, "W", "", ".");
        fake.model().add(
            raw.as_bytes(),
            std::slice::from_ref(&mailbox),
            &[],
            1_000 + n,
        );
    }
    fake.model().max_query = Some(2);
    client.delete_label(&work.id).unwrap();
    assert_eq!(
        fake.model().emails.len(),
        5,
        "every message is still on the server"
    );
}

#[test]
fn deleting_a_label_keeps_mail_that_came_meanwhile() {
    let fake = Fake::start();
    let client = fake.client();
    let work = client.create_label("Work").unwrap();
    let mailbox = work.id.strip_prefix("jmap-").unwrap().to_string();
    let raw = message("w0@x.test", "x@x.test", ME, "W", "", ".");
    fake.model().add(raw.as_bytes(), &[mailbox], &[], 1_000);
    // The first request is the mailboxes, the second reads the label's messages.
    fake.model().after_request = Some(|model| {
        model.after_request = Some(|model| {
            let work = model
                .mailboxes
                .iter()
                .find(|b| b.name == "Work")
                .unwrap()
                .id
                .clone();
            let raw = message("w1@x.test", "x@x.test", ME, "Filtered here", "", ".");
            model.add(raw.as_bytes(), &[work], &[], 2_000);
        });
    });
    client.delete_label(&work.id).unwrap();
    assert_eq!(
        fake.model().emails.len(),
        2,
        "the new message is still on the server"
    );
}

#[test]
fn restore_after_a_lost_answer_puts_mail_back_where_it_was() {
    let fake = Fake::start();
    let (thread, q, a) = question(&fake);
    let client = fake.client();
    let work = client.create_label("Work").unwrap();
    client.relabel(&thread, &[&work.id], &["INBOX"]).unwrap();
    let before = (boxes(&fake, &q), boxes(&fake, &a));
    fake.model().after_request = Some(|model| model.trouble = Some(Trouble::DropAnswer));
    let error = client.change(&thread, Change::Trash).unwrap_err();
    assert!(error.is::<crate::mail::Offline>(), "queued: {error:#}");
    client.change(&thread, Change::Trash).unwrap();
    client.change(&thread, Change::Untrash).unwrap();
    assert_eq!((boxes(&fake, &q), boxes(&fake, &a)), before);
}

#[test]
fn mail_sent_without_a_sent_mailbox_is_no_draft() {
    let fake = Fake::start();
    {
        let mut model = fake.model();
        model
            .mailboxes
            .retain(|b| b.role.as_deref() != Some("sent"));
        model.strict_boxes = true;
    }
    fake.client().send_message(&letter("Hi")).unwrap();
    assert_eq!(fake.model().submissions.len(), 1);
    assert_eq!(
        in_role(&fake, "drafts"),
        0,
        "a message that went is not left as a draft"
    );
}

#[test]
fn a_scheduled_send_that_met_a_404_is_still_scheduled() {
    let fake = Fake::start();
    let client = fake.client();
    let draft = client.save_draft(None, &letter("Later")).unwrap();
    let store = Store::temp();
    let item = crate::scheduled::Scheduled {
        draft_id: draft.id.clone(),
        at_ms: 1,
        subject: "Later".into(),
        account: None,
    };
    crate::scheduled::add(&store, item).unwrap();
    fake.model().trouble = Some(Trouble::Status(404));
    crate::scheduled::send_with_report(&store, &client, &draft.id);
    assert_eq!(in_role(&fake, "drafts"), 1, "the draft is there");
    assert_eq!(
        crate::scheduled::list(&store).len(),
        1,
        "so it is still to be sent"
    );
}

#[test]
fn a_refused_delete_beside_a_message_already_gone_is_an_error() {
    let fake = Fake::start();
    let (_, q, a) = question(&fake);
    let client = fake.client();
    fake.model().emails.remove(&q);
    fake.model().refuse_destroy.insert(a.clone());
    let result = client.destroy(&[q, a]);
    assert!(result.is_err(), "one of them was refused");
}

#[test]
fn a_deleted_message_stays_deleted_when_done_is_undone() {
    let fake = Fake::start();
    let (thread, q, a) = question(&fake);
    let client = fake.client();
    let extra = message(
        "q3@x.test",
        "Ana <ana@x.test>",
        ME,
        "Re: Q",
        "In-Reply-To: <q1@x.test>\r\n",
        "3",
    );
    let extra = fake.deliver(&extra, "inbox", &["$seen"], 3_000);
    let row = crate::mail::message_row_id(&thread, &extra);
    client.change(&row, Change::Trash).unwrap();
    client.change(&thread, Change::Archive).unwrap();
    client.change(&thread, Change::Unarchive).unwrap();
    assert_eq!(boxes(&fake, &q), ["Inbox"]);
    assert_eq!(boxes(&fake, &a), ["Sent"]);
    assert_eq!(boxes(&fake, &extra), ["Trash"]);
    client.change(&row, Change::Untrash).unwrap();
    assert_eq!(boxes(&fake, &extra), ["Inbox"]);
}

/// What stays deleted is still marked read and starred with its conversation.
#[test]
fn a_deleted_message_is_read_and_starred_with_its_conversation() {
    let fake = Fake::start();
    let (thread, q, a) = question(&fake);
    let client = fake.client();
    let row = crate::mail::message_row_id(&thread, &q);
    client.change(&row, Change::Trash).unwrap();
    client.change(&thread, Change::MarkUnread).unwrap();
    client.change(&thread, Change::Star).unwrap();
    let has = |id: &str, keyword: &str| fake.model().emails[id].keywords.contains(keyword);
    assert!(!has(&q, "$seen") && has(&q, "$flagged"));
    client.change(&thread, Change::MarkRead).unwrap();
    client.change(&thread, Change::Unstar).unwrap();
    assert!(has(&q, "$seen") && !has(&q, "$flagged"));
    assert_eq!(boxes(&fake, &q), ["Trash"]);
    assert_eq!(boxes(&fake, &a), ["Sent"]);
}

/// A message in Trash and in another mailbox too (another app put it there) only leaves
/// Trash; one of the conversation outside Trash is not touched.
#[test]
fn what_is_deleted_for_good_is_what_is_in_trash_alone() {
    for empty in [false, true] {
        let fake = Fake::start();
        let (thread, q, a) = question(&fake);
        let client = fake.client();
        client.change(&thread, Change::Trash).unwrap();
        let reply = message(
            "q3@x.test",
            "Ana <ana@x.test>",
            ME,
            "Re: Q",
            "In-Reply-To: <q1@x.test>\r\n",
            "3",
        );
        let reply = fake.deliver(&reply, "inbox", &[], 3_000);
        let inbox = fake.model().role("inbox");
        fake.model()
            .emails
            .get_mut(&a)
            .unwrap()
            .mailboxes
            .insert(inbox);
        if empty {
            client.empty_bin(Bin::Trash).unwrap();
        } else {
            client.delete_thread(&thread).unwrap();
        }
        assert_eq!(boxes(&fake, &q), ["DESTROYED"]);
        assert_eq!(boxes(&fake, &a), ["Inbox"]);
        assert_eq!(boxes(&fake, &reply), ["Inbox"]);
    }
}

#[test]
fn a_queued_change_the_server_was_too_ill_for_waits() {
    let fake = Fake::start();
    let (thread, q, _) = question(&fake);
    let client = fake.client();
    client.profile().unwrap();
    let changes = vec![(thread, crate::outbox::Action::Change(Change::Archive))];
    // `profile` answers, the next request meets a 503.
    fake.model().after_request = Some(|model| model.trouble = Some(Trouble::Status(503)));
    let done = crate::outbox::catch_up(&client, &changes, &[], &mut Default::default()).unwrap();
    assert_eq!(boxes(&fake, &q), ["Inbox"], "not made");
    assert_eq!(done.changes, 0, "so it stays queued");
}

#[test]
fn a_message_that_went_is_not_said_refused_when_only_its_filing_failed() {
    let fake = Fake::start();
    fake.model().fail_filing = true;
    let result = fake.client().send_message(&letter("Hi"));
    assert_eq!(fake.model().submissions.len(), 1, "it went");
    if let Err(error) = &result {
        assert_ne!(
            crate::outbox::failed(error),
            crate::outbox::Failed::Refused,
            "{error:#}"
        );
    }
}

#[test]
fn a_feed_cut_short_still_names_what_was_deleted() {
    let fake = Fake::start();
    let (thread, q, a) = question(&fake);
    let client = fake.client();
    client.threads_page(View::Inbox, None, 10, None).unwrap();
    let (_, point) = client.profile().unwrap();
    let raw = message("n@x.test", "x@x.test", ME, "N", "", ".");
    {
        let mut model = fake.model();
        for id in [q, a] {
            model.emails.remove(&id);
            model.changed_for_test(&id, "destroyed");
        }
        model.max_get = 2;
    }
    let client2 = client;
    fake.deliver(&raw, "inbox", &[], 3_000);
    *client2.session.lock().unwrap() = None;
    client2.session().unwrap();
    fake.model().after_request = Some(|model| model.trouble = Some(Trouble::Status(503)));
    assert!(client2.history(&point).is_err());
    let changes = client2.history(&point).unwrap();
    assert!(changes.threads.contains(&thread), "{:?}", changes.threads);
}

#[test]
fn a_restart_after_trash_still_knows_where_mail_was() {
    let fake = Fake::start();
    let (thread, q, a) = question(&fake);
    let before = (boxes(&fake, &q), boxes(&fake, &a));
    let store = Arc::new(Store::temp());
    let first = fake.client();
    first.keep_rows_in(&store);
    first.change(&thread, Change::Trash).unwrap();
    drop(first);
    let next = fake.client();
    next.keep_rows_in(&store);
    next.change(&thread, Change::Untrash).unwrap();
    assert_eq!((boxes(&fake, &q), boxes(&fake, &a)), before);
}

#[test]
fn mail_archived_offline_is_in_the_list_when_the_server_never_archived_it() {
    use crate::mailstore::{self, MailStore};
    let fake = Fake::start();
    let now = chrono::Utc::now().timestamp();
    let raw = message("z@x.test", "Ana <ana@x.test>", ME, "Z", "", ".");
    let id = fake.deliver(&raw, "inbox", &[], now);
    let thread = fake.model().emails[&id].thread.clone();
    let client = fake.client();
    let db = MailStore::temp();
    let listed = |client: &Client| {
        mailstore::page(client, &db, View::Inbox, None, None, 50)
            .unwrap()
            .rows
            .len()
    };
    assert_eq!(listed(&client), 1);
    // Done while offline: out of the kept list, and queued.
    db.relabel(&thread, &[], &["INBOX"]).unwrap();
    let changes = vec![(thread, crate::outbox::Action::Change(Change::Archive))];
    fake.model().after_request = Some(|model| model.trouble = Some(Trouble::Status(503)));
    let done = crate::outbox::catch_up(&client, &changes, &[], &mut Default::default()).unwrap();
    mailstore::sync(&client, &db, &[]).unwrap();
    assert_eq!(boxes(&fake, &id), ["Inbox"]);
    assert!(
        done.changes == 0 || listed(&client) == 1,
        "in the server's inbox, not listed, not queued"
    );
}
