//! A check of shared mailboxes against a JMAP server with them, run by hand (`--ignored`):
//! Stalwart, as the shared-mailbox lab sets it up (alice@lab.test, with the group
//! team@lab.test and bob@lab.test's shared folders). Its session at `NIMBRA_LAB_SESSION`
//! over HTTPS (the client takes nothing else; a test server's CA in `NIMBRA_TEST_CA`, in a
//! development build). The lab's Stalwart gives plain `http://127.0.0.1:18081` URLs, so it
//! is reached through an HTTPS proxy in front of it that rewrites them (by default
//! `https://localhost:18444`). Alice's password in `NIMBRA_LAB_PASSWORD` (never in a file).
//! It moves one of team's messages to its Trash and back, and to its Clients folder and
//! back.

use nimbra_core::jmap::{Client, check_password_or_token};
use nimbra_core::mail::{Change, Label, Provider, Role, Summary, View};

const EMAIL: &str = "alice@lab.test";
const SESSION: &str = "https://localhost:18444/jmap/session";

fn step(what: &str) {
    eprintln!("lab: {what}");
}

/// The shared folders of the group named `name`.
fn folders<'a>(labels: &'a [Label], name: &str) -> Vec<&'a Label> {
    labels
        .iter()
        .filter(|l| l.shared.as_ref().is_some_and(|s| s.name == name))
        .collect()
}

fn with_role<'a>(folders: &[&'a Label], role: Role) -> Option<&'a Label> {
    folders
        .iter()
        .copied()
        .find(|l| l.shared.as_ref().and_then(|s| s.role) == Some(role))
}

/// A folder's threads, as the app lists it.
fn listed(client: &Client, label: &Label) -> Vec<Summary> {
    Provider::threads_page(client, View::Label(0), Some(&label.id), 100, None)
        .unwrap()
        .0
}

fn holds(client: &Client, label: &Label, thread: &str) -> bool {
    listed(client, label).iter().any(|row| row.id == thread)
}

#[test]
#[ignore = "needs the shared-mailbox lab: NIMBRA_LAB_PASSWORD"]
fn shared_mailboxes_on_a_real_server() {
    let Ok(password) = std::env::var("NIMBRA_LAB_PASSWORD") else {
        eprintln!("lab: NIMBRA_LAB_PASSWORD is not set; skipped");
        return;
    };
    let session = std::env::var("NIMBRA_LAB_SESSION").unwrap_or_else(|_| SESSION.into());
    let server = check_password_or_token(EMAIL, &session, &password).unwrap();
    let client = Client::new("lab".into(), EMAIL.into(), server, password);

    // The group and bob's share, each a shared mailbox with its folders' roles.
    let labels = Provider::labels(&client).unwrap();
    let team = folders(&labels, "team@lab.test");
    let bob = folders(&labels, "bob@lab.test");
    let roles = |folders: &[&Label]| -> Vec<Role> {
        folders
            .iter()
            .filter_map(|l| l.shared.as_ref().and_then(|s| s.role))
            .collect()
    };
    step(&format!(
        "team: {} folders, roles {:?}",
        team.len(),
        roles(&team)
    ));
    step(&format!(
        "bob: {} folders, roles {:?}",
        bob.len(),
        roles(&bob)
    ));
    for role in [
        Role::Inbox,
        Role::Sent,
        Role::Drafts,
        Role::Trash,
        Role::Spam,
        Role::Archive,
    ] {
        assert!(with_role(&team, role).is_some(), "team has no {role:?}");
    }
    assert_eq!(roles(&bob), [Role::Inbox]);
    assert!(bob.iter().any(|l| l.name == "Projects"));
    let group = |folders: &[&Label]| folders[0].shared.as_ref().unwrap().group.clone();
    assert_ne!(group(&team), group(&bob));

    let own_inbox = || Provider::counts(&client, &["INBOX".to_string()]);
    let before = own_inbox();
    step(&format!("own Inbox count {:?}", before.get("INBOX")));

    // Trash in team: to team's Trash, and back to team's Inbox.
    let inbox = with_role(&team, Role::Inbox).unwrap();
    let trash = with_role(&team, Role::Trash).unwrap();
    let archive = with_role(&team, Role::Archive).unwrap();
    let rows = listed(&client, inbox);
    let thread = rows.first().expect("a message in team's Inbox").id.clone();
    assert!(thread.contains(';'), "{thread}");
    client.change(&thread, Change::Trash).unwrap();
    assert!(holds(&client, trash, &thread));
    assert!(!holds(&client, inbox, &thread));
    step("trashed in team: in team's Trash");
    client.change(&thread, Change::Untrash).unwrap();
    assert!(holds(&client, inbox, &thread));
    assert!(!holds(&client, trash, &thread));
    step("untrashed: back in team's Inbox");

    // bob's share has no Trash: refused, nothing moved.
    let bob_inbox = with_role(&bob, Role::Inbox).unwrap();
    let theirs = listed(&client, bob_inbox)
        .first()
        .expect("a message in bob's Inbox")
        .id
        .clone();
    let refused = client.change(&theirs, Change::Trash).unwrap_err();
    assert_eq!(refused.to_string(), "This mailbox has no Trash.");
    assert!(holds(&client, bob_inbox, &theirs));
    step("Trash in bob's share refused");

    // A move out of team's Inbox to its Clients folder, as the app makes it: into the
    // folder, then archived out of the Inbox. In Clients, not in team's Archive.
    let clients = team.iter().find(|l| l.name == "Clients").unwrap();
    client.relabel(&thread, &[&clients.id], &[]).unwrap();
    client.change(&thread, Change::Archive).unwrap();
    assert!(holds(&client, clients, &thread));
    assert!(!holds(&client, inbox, &thread));
    assert!(!holds(&client, archive, &thread));
    step("moved to team's Clients, not its Archive");
    // And back.
    client.relabel(&thread, &["INBOX"], &[&clients.id]).unwrap();
    assert!(holds(&client, inbox, &thread));
    assert!(!holds(&client, clients, &thread));
    step("moved back to team's Inbox");

    // The account's own Inbox count is as it was.
    let after = own_inbox();
    assert_eq!(before.get("INBOX"), after.get("INBOX"));
    step("own Inbox count unchanged");
}
