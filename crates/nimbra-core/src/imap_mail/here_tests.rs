//! Tags kept on this device (`here`), end to end: a client against the scripted server of
//! `dove`, here without `\*` in the inbox's PERMANENTFLAGS, as Exchange's.

use super::dove::{Dove, DoveRunning, Setup};
use super::exchange_tests::Mail;
use super::*;

fn mail(uid: u32, subject: &str) -> Mail {
    Mail::new(
        uid,
        true,
        "Bea <bea@example.org>",
        "ana@example.com",
        subject,
        "Hello.",
    )
}

/// A server that keeps no keywords of a client's own, though another program's are there.
fn exchange() -> DoveRunning {
    let mut plans = mail(1, "Plans");
    plans.keywords = vec!["Work".into()];
    Dove::start(
        Setup {
            may_create: false,
            ..Setup::default()
        },
        vec![
            ("INBOX", vec![plans, mail(2, "News")]),
            ("Archive", vec![mail(3, "Old plans")]),
            ("Work", vec![]),
        ],
    )
}

fn rows(client: &Client, view: View, label: Option<&str>) -> HashMap<String, Summary> {
    let (rows, _) = client.threads_page(view, label, 50, None).unwrap();
    rows.into_iter().map(|r| (r.subject.clone(), r)).collect()
}

fn inbox(client: &Client) -> HashMap<String, Summary> {
    rows(client, View::Inbox, None)
}

/// The subjects a tag's mailbox lists.
fn tagged(client: &Client, tag: &Label) -> Vec<String> {
    let mut subjects: Vec<String> = rows(client, View::Label(0), Some(&tag.id))
        .into_keys()
        .collect();
    subjects.sort();
    subjects
}

fn tags(client: &Client) -> Vec<String> {
    let labels = client.labels().unwrap();
    let tags = labels.into_iter().filter(Label::is_tag);
    tags.map(|l| l.name).collect()
}

/// Whether a keyword was sent (a STORE of no system flag).
fn stored(dove: &Dove) -> bool {
    let sent = dove.take_commands();
    sent.iter()
        .any(|c| c.contains("STORE") && !c.contains('\\'))
}

/// Made, listed, put on, found, renamed and deleted as a server's tag, and nothing of it is
/// sent. Another program's keyword is no tag.
#[test]
fn a_server_without_star_has_its_tags_kept_here() {
    let dove = exchange();
    let client = dove.client();
    let row = inbox(&client)["Plans"].clone();
    assert!(client.keeps_tags() && client.tags_only_here());
    assert!(tags(&client).is_empty());
    assert!(row.labels.iter().all(|l| tag_of_label(l).is_err()));

    let later = client.create_tag("Later on").unwrap();
    let again = client.create_tag("later ON").unwrap();
    assert_eq!(
        (again.id, again.name),
        (later.id.clone(), later.name.clone())
    );
    assert_eq!(tags(&client), ["Later on"]);
    client.relabel(&row.id, &[&later.id], &[]).unwrap();
    assert!(inbox(&client)["Plans"].labels.contains(&later.id));
    assert!(!inbox(&client)["News"].labels.contains(&later.id));
    assert_eq!(tagged(&client, &later), ["Plans"]);
    let counts = client.counts(std::slice::from_ref(&later.id));
    assert_eq!(counts[&later.id].1, 1);
    let found = rows(&client, View::Search, Some("label:\"Later on\""));
    assert_eq!(found.into_keys().collect::<Vec<_>>(), ["Plans"]);

    client.rename_label(&later.id, "Soon").unwrap();
    let soon = client.create_tag("Soon").unwrap();
    assert_eq!(tags(&client), ["Soon"]);
    assert_eq!(tagged(&client, &soon), ["Plans"]);
    client.relabel(&row.id, &[], &[&soon.id]).unwrap();
    assert!(!inbox(&client)["Plans"].labels.contains(&soon.id));
    client.relabel(&row.id, &[&soon.id], &[]).unwrap();
    client.delete_label(&soon.id).unwrap();
    assert!(tags(&client).is_empty());
    assert!(!inbox(&client)["Plans"].labels.contains(&soon.id));
    assert!(!stored(&dove));
}

/// A tag follows its message: archived here, moved by another client, after a restart, with
/// the index made afresh, and where that does not reach the message.
#[test]
fn a_tag_kept_here_stays_on_its_message() {
    let dove = exchange();
    let store = Arc::new(Store::temp());
    let client = dove.client();
    client.keep_rows_in(&store);
    let rows = inbox(&client);
    let later = client.create_tag("Later").unwrap();
    for subject in ["Plans", "News"] {
        let id = &rows[subject].id;
        client.relabel(id, &[&later.id], &[]).unwrap();
    }
    client.relabel(&rows["News"].id, &[], &["INBOX"]).unwrap();
    assert_eq!(tagged(&client, &later), ["News", "Plans"]);

    // Another client moves one.
    let mut plans = dove.mail("INBOX").remove(0);
    let left = dove.folders.lock().unwrap().insert("INBOX".into(), vec![]);
    assert_eq!(left.unwrap().len(), 1);
    plans.uid = 9;
    dove.receive("Work", plans);
    inbox(&client);
    assert_eq!(tagged(&client, &later), ["News", "Plans"]);

    client.forget_rows();
    assert_eq!(tagged(&client, &later), ["News", "Plans"]);

    store.remove(INDEX);
    let restarted = dove.client();
    restarted.keep_rows_in(&store);
    inbox(&restarted);
    assert!(restarted.tags_only_here());
    assert_eq!(tagged(&restarted, &later), ["News", "Plans"]);

    // Indexed from its newer messages only: searched for by Message-ID.
    let mut state = restarted.state.lock().unwrap();
    let work = state.folders.get_mut("Work").unwrap();
    work.messages.clear();
    work.complete = false;
    drop(state);
    assert_eq!(tagged(&restarted, &later), ["News", "Plans"]);
    assert!(!stored(&dove));
}

/// An import's tags are on the rows of a connection that is open.
#[test]
fn tags_an_import_brings_show_at_once() {
    let dove = exchange();
    let store = Arc::new(Store::temp());
    let client = dove.client();
    client.keep_rows_in(&store);
    inbox(&client);
    let id = {
        let state = client.state.lock().unwrap();
        state.folders["INBOX"].messages[&1].message_id.clone()
    };
    let later = crate::backup::TagBackup {
        name: "Later".into(),
        messages: vec![id],
    };
    add_tags(&store, &[later]).unwrap();
    client.tags_restored();
    assert_eq!(tags(&client), ["Later"]);
    let tag = client.create_tag("Later").unwrap();
    assert!(inbox(&client)["Plans"].labels.contains(&tag.id));
}

/// A server that takes keywords later: the tags kept here stay so and are not written to
/// it, and with the last one deleted the server's are read.
#[test]
fn tags_kept_here_stay_here_when_the_server_takes_keywords() {
    let dove = exchange();
    let client = dove.client();
    let row = inbox(&client)["News"].clone();
    let later = client.create_tag("Later").unwrap();
    client.relabel(&row.id, &[&later.id], &[]).unwrap();

    let may_create = |may| {
        let mut state = client.state.lock().unwrap();
        state.change_here(|state| state.keywords_ok = Some(may))
    };
    assert!(!may_create(true));
    assert!(client.tags_only_here());
    assert_eq!(tags(&client), ["Later"]);
    assert!(!stored(&dove));

    client.delete_label(&later.id).unwrap();
    assert!(client.keeps_tags() && !client.tags_only_here());
    let unread = |known: &Indexed| !known.keywords_read;
    assert!(client.state.lock().unwrap().folders.values().all(unread));
    assert!(!tags(&client).iter().any(|name| name == "Later"));
    assert!(!inbox(&client)["News"].labels.contains(&later.id));
}
