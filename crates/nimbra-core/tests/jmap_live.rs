//! A check against a real JMAP account, run by hand (`--ignored`; an integration test, as
//! the crate's own test build reaches no network), with its API token in
//! `NIMBRA_JMAP_TOKEN` (never in a file) and its address in `NIMBRA_JMAP_EMAIL`. It sends one
//! message, to the account itself, with a subject of its own, and changes only that
//! message and a label it makes for it, then deletes both.

use std::time::{Duration, Instant};

use nimbra_core::jmap::{Client, Server, check_login, discover};
use nimbra_core::mail::{Change, Outgoing, Provider, View};

const FASTMAIL_SESSION: &str = "https://api.fastmail.com/jmap/session";

const DEFAULT_EMAIL: &str = "team@doccupine.com";

fn step(what: &str) {
    eprintln!("live: {what}");
}

#[test]
#[ignore = "needs a real account: NIMBRA_JMAP_TOKEN"]
fn a_real_account_reads_sends_and_changes_its_own_message() {
    let Ok(token) = std::env::var("NIMBRA_JMAP_TOKEN") else {
        eprintln!("live: NIMBRA_JMAP_TOKEN is not set; skipped");
        return;
    };
    let email = std::env::var("NIMBRA_JMAP_EMAIL").unwrap_or_else(|_| DEFAULT_EMAIL.into());

    let found = discover(&email).unwrap().expect("a session");
    step(&format!(
        "discovered {} (fastmail: {})",
        found.session_url, found.fastmail
    ));
    assert_eq!(found.session_url, FASTMAIL_SESSION);
    let server: Server = check_login(&email, &found.session_url, &token).unwrap();
    step("login checked");

    let client = Client::new("live".into(), email.clone(), server, token);
    let (address, point) = client.profile().unwrap();
    assert!(address.eq_ignore_ascii_case(&email));
    step(&format!("session read, state {point}"));

    let (done, _) = client.threads_page(View::Done, None, 10, None).unwrap();
    step(&format!("listed Archive (Done): {} threads", done.len()));
    let (inbox, _) = client.threads_page(View::Inbox, None, 10, None).unwrap();
    step(&format!("listed Inbox: {} threads", inbox.len()));
    if let Some(row) = done.first().or(inbox.first()) {
        let messages = client.thread(&row.id).unwrap();
        assert!(!messages.is_empty());
        step(&format!("read a thread of {} messages", messages.len()));
    }
    let labels = client.labels().unwrap();
    step(&format!("{} labels", labels.len()));
    let aliases = client.send_as().unwrap();
    step(&format!("{} other identities", aliases.len()));

    // The stream, started before the message goes (and anything it says meanwhile let by).
    client.wait_for_change(Duration::from_millis(1500));

    let stamp = chrono::Utc::now().format("%Y%m%d%H%M%S%3f");
    let subject = format!("Nimbra JMAP live check {stamp}");
    client
        .send_message(&Outgoing {
            to: email.clone(),
            subject: subject.clone(),
            body: "A check of Nimbra's JMAP support. It deletes itself.".into(),
            ..Outgoing::default()
        })
        .unwrap();
    step(&format!("sent “{subject}”"));

    let woke = client.wait_for_change(Duration::from_secs(60));
    step(&format!("event stream woke: {woke}"));

    // Arrived: the change feed names it as new unread mail in the inbox.
    let started = Instant::now();
    let mut thread = None;
    let mut from = point.clone();
    while thread.is_none() && started.elapsed() < Duration::from_secs(120) {
        let changes = client.history(&from).unwrap();
        from = changes.latest.clone();
        for id in &changes.new_unread_inbox {
            if client
                .summary(id, false)
                .is_ok_and(|row| row.subject == subject)
            {
                thread = Some(id.clone());
            }
        }
        if thread.is_none() {
            std::thread::sleep(Duration::from_secs(3));
        }
    }
    let thread = thread.expect("the message arrived in the inbox");
    step(&format!(
        "arrived as new unread inbox mail, thread {thread}"
    ));
    let row = client.summary(&thread, false).unwrap();
    assert!(row.unread && row.labels.contains(&"INBOX".to_string()));

    client.change(&thread, Change::Star).unwrap();
    assert!(client.summary(&thread, false).unwrap().starred);
    step("starred");

    let label = client
        .create_label(&format!("Nimbra live check {stamp}"))
        .unwrap();
    client.add_label(&thread, &label.id).unwrap();
    assert!(
        client
            .summary(&thread, false)
            .unwrap()
            .labels
            .contains(&label.id)
    );
    client.remove_label(&thread, &label.id).unwrap();
    client.delete_label(&label.id).unwrap();
    assert!(!client.labels().unwrap().iter().any(|l| l.id == label.id));
    step("labelled (a label made, added, removed and deleted)");

    client.change(&thread, Change::Archive).unwrap();
    let row = client.summary(&thread, false).unwrap();
    assert!(!row.labels.contains(&"INBOX".to_string()));
    step(&format!("archived: {:?}", row.labels));

    client.change(&thread, Change::Trash).unwrap();
    let row = client.summary(&thread, false).unwrap();
    assert!(row.labels.contains(&"TRASH".to_string()));
    step("trashed");

    client.delete_thread(&thread).unwrap();
    assert!(client.summary(&thread, false).is_err());
    step("deleted for good");
}
