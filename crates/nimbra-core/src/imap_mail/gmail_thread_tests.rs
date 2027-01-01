//! Conversations on Gmail's servers are Gmail's own (X-GM-THRID).

use super::dove::{Does, Dove, DoveRunning, Setup};
use super::exchange_tests::Mail;
use super::*;

fn letter(uid: u32, name: &str, answers: Option<&str>) -> Mail {
    let mut mail = Mail::new(uid, false, "", "", "", "");
    let answers = answers.map_or(String::new(), |to| format!("References: <{to}@x>\r\n"));
    mail.raw = format!(
        "From: Bea <bea@example.org>\r\nTo: ana@example.com\r\nSubject: Same\r\n\
         Date: Mon, 14 Sep 2026 10:0{uid}:00 +0000\r\nMessage-ID: <{name}@x>\r\n{answers}\r\nHi.\r\n"
    );
    mail
}

fn folder(name: &str, role: Role) -> Folder {
    Folder {
        name: name.into(),
        role,
        shared: None,
    }
}

/// Gmail's answer about X-GM-THRID, from now on: these (UID, number).
fn numbered(dove: &Dove, numbers: &[(u32, u64)]) {
    let lines: String = numbers
        .iter()
        .map(|(uid, n)| format!("* {uid} FETCH (X-GM-THRID {n} UID {uid})\r\n"))
        .collect();
    dove.forget_rules();
    dove.rule("X-GM-THRID", usize::MAX, Does::Says(lines.leak()));
}

/// A client signed in to the scripted server, taken for Gmail's or not.
fn signed_in(inbox: Vec<Mail>, gmail: bool) -> (DoveRunning, Client, Connection) {
    let dove = Dove::start(Setup::default(), vec![("INBOX", inbox)]);
    let mut client = dove.client();
    let connection = client.open().unwrap();
    if gmail {
        client.servers = crate::servers::gmail("ana@gmail.com");
    }
    (dove, client, connection)
}

fn sync(client: &Client, connection: &mut Connection, name: &str) {
    let folder = folder(name, Role::Inbox);
    client
        .sync_folder_once(connection, &folder, false, Reach::Whole)
        .unwrap();
}

fn thread_of(client: &Client, uid: u32) -> String {
    let state = client.state.lock().unwrap();
    state.folders["INBOX"].messages[&uid].thread.clone()
}

#[test]
fn gmails_number_decides_what_is_one_conversation() {
    let mail = vec![
        letter(1, "a", None),
        letter(2, "b", None),
        letter(3, "c", Some("a")),
    ];
    let (dove, client, mut connection) = signed_in(mail, true);
    numbered(&dove, &[(1, 100), (2, 100), (3, 200)]);
    sync(&client, &mut connection, "INBOX");
    assert_eq!(thread_of(&client, 1), thread_id("<a@x>"));
    assert_eq!(thread_of(&client, 2), thread_of(&client, 1));
    assert_ne!(thread_of(&client, 3), thread_of(&client, 1));
}

#[test]
fn a_kept_index_is_regrouped_as_gmail_groups() {
    let mail = vec![
        letter(1, "a", None),
        letter(2, "b", None),
        letter(3, "c", None),
        letter(4, "d", Some("c")),
    ];
    let (dove, mut client, mut connection) = signed_in(mail, false);
    sync(&client, &mut connection, "INBOX");
    assert!(
        !dove
            .take_commands()
            .iter()
            .any(|c| c.contains("X-GM-THRID"))
    );
    let [a, b, c] = ["a", "b", "c"].map(|n| thread_id(&format!("<{n}@x>")));
    assert_eq!(thread_of(&client, 4), c);
    {
        // As an older version kept it, with a copy of b in another folder.
        let mut state = client.state.lock().unwrap();
        let known = state.folders.get_mut("INBOX").unwrap();
        known.gmail_threads_read = false;
        let copy = known.messages[&2].clone();
        let sent = Indexed {
            messages: BTreeMap::from([(9, copy)]),
            ..Default::default()
        };
        state.folders.insert("Sent".into(), sent);
        let work = || vec!["Work".to_string()];
        let from_b = BTreeMap::from([("<b@x>".to_string(), work())]);
        state.kept_from.insert(b.clone(), from_b);
        let from_c = [("<c@x>".to_string(), work()), ("<d@x>".to_string(), work())];
        state.kept_from.insert(c.clone(), BTreeMap::from(from_c));
    }
    client.servers = crate::servers::gmail("ana@gmail.com");
    numbered(&dove, &[(1, 100), (2, 100), (3, 200), (4, 300)]);
    let before = client.state.lock().unwrap().seq;
    sync(&client, &mut connection, "INBOX");

    // Two made one have an id of their own; of one made two, the newest message keeps it.
    let (all, split) = (number_id(None, 100), number_id(None, 200));
    assert_eq!(
        [1, 2, 3, 4].map(|uid| thread_of(&client, uid)),
        [&all, &all, &split, &c].map(String::clone)
    );
    let folders = [folder("INBOX", Role::Inbox), folder("Sent", Role::Sent)];
    assert_eq!(client.copies_in(&folders, &b).len(), 3, "by the old id");
    {
        let state = client.state.lock().unwrap();
        assert_eq!([state.now(&a), state.now(&b)], [&all, &all]);
        assert_eq!(state.now(&c), c, "a split leaves the old id where it is");
        assert!(state.kept_from[&all].contains_key("<b@x>"));
        assert!(state.kept_from[&split].contains_key("<c@x>"));
        assert!(state.kept_from[&c].contains_key("<d@x>"));
        let told: Vec<_> = state.log.iter().filter(|(seq, ..)| *seq > before).collect();
        for id in [&a, &b, &c, &all, &split] {
            assert!(told.iter().any(|(_, t, _)| t == id), "{id} told");
        }
        assert!(told.iter().all(|(.., arrival)| *arrival == Arrival::No));
    }

    // Kept and taken up again: not asked again, and a new message finds its conversation.
    let kept = serde_json::to_vec(&*client.state.lock().unwrap()).unwrap();
    *client.state.lock().unwrap() = serde_json::from_slice(&kept).unwrap();
    dove.take_commands();
    sync(&client, &mut connection, "INBOX");
    assert!(
        !dove
            .take_commands()
            .iter()
            .any(|c| c.contains("X-GM-THRID"))
    );
    assert_eq!(thread_of(&client, 4), c);
    dove.folders
        .lock()
        .unwrap()
        .get_mut("INBOX")
        .unwrap()
        .push(letter(5, "e", Some("c")));
    numbered(&dove, &[(5, 300)]);
    sync(&client, &mut connection, "INBOX");
    assert_eq!(thread_of(&client, 5), c);
}

/// A copy of the Inbox's message `uid`, alone in another folder.
fn copy_in(client: &Client, name: &str, uid: u32, message_id: Option<&str>) {
    let mut state = client.state.lock().unwrap();
    let mut copy = state.folders["INBOX"].messages[&uid].clone();
    if let Some(id) = message_id {
        copy.message_id = id.into();
    }
    let kept = Indexed {
        messages: BTreeMap::from([(9, copy)]),
        ..Default::default()
    };
    state.folders.insert(name.into(), kept);
}

#[test]
fn another_folders_message_waits_for_its_own_number() {
    let mail = vec![letter(1, "a", None), letter(2, "b", None)];
    let (dove, mut client, mut connection) = signed_in(mail, false);
    sync(&client, &mut connection, "INBOX");
    let [a, b] = ["a", "b"].map(|n| thread_id(&format!("<{n}@x>")));
    // In b's conversation by its headers: Gmail may have it in another.
    copy_in(&client, "Sent", 2, Some("<c@x>"));
    {
        let mut state = client.state.lock().unwrap();
        state.folders.get_mut("INBOX").unwrap().gmail_threads_read = false;
        state.origins.insert(b.clone(), vec!["Work".into()]);
    }
    client.servers = crate::servers::gmail("ana@gmail.com");
    numbered(&dove, &[(1, 100), (2, 100)]);
    sync(&client, &mut connection, "INBOX");
    let all = number_id(None, 100);
    assert_eq!(thread_of(&client, 2), all);
    let mut state = client.state.lock().unwrap();
    assert_eq!(state.folders["Sent"].messages[&9].thread, b);
    assert_eq!(state.now(&b), b, "not joined while a message is left in it");
    assert_eq!(
        [&state.origins[&all], &state.origins[&b]],
        [&["Work"], &["Work"]]
    );

    // Its number says it is in the same one: now the old id is joined.
    let mut sent = state.folders["Sent"].clone();
    state.regroup("Sent", None, &mut sent, &HashMap::from([(9, 100)]));
    assert_eq!(sent.messages[&9].thread, all);
    assert_eq!([state.now(&a), state.now(&b)], [&all, &all]);
}

#[test]
fn an_old_id_whose_messages_went_two_ways_is_joined_to_neither() {
    let mail = ["a", "c", "b", "d", "e"];
    let mail = mail.iter().zip(1..).map(|(n, uid)| letter(uid, n, None));
    let (dove, mut client, mut connection) = signed_in(mail.collect(), false);
    sync(&client, &mut connection, "INBOX");
    let [b, d] = ["b", "d"].map(|n| thread_id(&format!("<{n}@x>")));
    copy_in(&client, "Sent", 3, Some("<f@x>"));
    {
        let mut state = client.state.lock().unwrap();
        let known = state.folders.get_mut("INBOX").unwrap();
        known.gmail_threads_read = false;
        // Two messages with one Message-ID.
        let twin = known.messages.get_mut(&5).unwrap();
        (twin.message_id, twin.thread) = ("<d@x>".into(), d.clone());
    }
    client.servers = crate::servers::gmail("ana@gmail.com");
    numbered(&dove, &[(1, 100), (2, 200), (3, 100), (4, 100), (5, 200)]);
    sync(&client, &mut connection, "INBOX");
    let mut state = client.state.lock().unwrap();
    assert_eq!(state.now(&d), d, "one folder");
    let mut sent = state.folders["Sent"].clone();
    state.regroup("Sent", None, &mut sent, &HashMap::from([(9, 200)]));
    assert_eq!(sent.messages[&9].thread, number_id(None, 200));
    assert_eq!(state.now(&b), b, "two folders");
}

#[test]
fn a_numbered_message_never_follows_another_with_its_message_id() {
    let mail = vec![letter(1, "a", None), letter(2, "a", None)];
    let (dove, mut client, mut connection) = signed_in(mail, false);
    sync(&client, &mut connection, "INBOX");
    {
        let mut state = client.state.lock().unwrap();
        let known = state.folders.get_mut("INBOX").unwrap();
        known.gmail_threads_read = false;
        let (id, thread) = {
            let first = &known.messages[&1];
            (first.message_id.clone(), first.thread.clone())
        };
        let second = known.messages.get_mut(&2).unwrap();
        second.message_id = id;
        second.thread = thread;
    }
    client.servers = crate::servers::gmail("ana@gmail.com");
    numbered(&dove, &[(1, 100), (2, 200)]);
    sync(&client, &mut connection, "INBOX");
    assert_eq!(thread_of(&client, 2), thread_id("<a@x>"));
    assert_ne!(thread_of(&client, 2), thread_of(&client, 1));
}

#[test]
fn the_numbers_are_read_from_the_reply() {
    let reply = b"* 1 FETCH (X-GM-THRID 1278455344230334865 UID 4)\r\n\
        * 2 FETCH (UID 5)\r\n* 3 EXISTS\r\n* 3 FETCH (no such) \r\n* 3 FETCH (UID 6 X-GM-THRID 7)\r\n";
    assert_eq!(
        gmail_thread_ids(reply),
        HashMap::from([(4, 1_278_455_344_230_334_865), (6, 7)])
    );
}

/// The Inbox as an older version kept it, and the server Gmail's from now on.
fn kept_before(client: &mut Client) {
    let mut state = client.state.lock().unwrap();
    let known = state.folders.get_mut("INBOX").unwrap();
    known.gmail_threads_read = false;
    drop(state);
    client.servers = crate::servers::gmail("ana@gmail.com");
}

/// The index written and read again, as when the app is quit and opened.
fn reopened(client: &Client) {
    let mut state = client.state.lock().unwrap();
    *state = serde_json::from_slice(&serde_json::to_vec(&*state).unwrap()).unwrap();
}

fn row_of(thread: &str, name: &str) -> String {
    crate::mail::message_row_id(thread, &message_hash(&format!("<{name}@x>")))
}

fn asked(client: &Client, id: &str) -> Vec<String> {
    let mut state = client.state.lock().unwrap();
    let mut rows = state.asked_of(&[id.to_string()]).concat();
    rows.sort();
    rows
}

#[test]
fn a_change_by_an_id_from_before_is_made_to_the_messages_it_had() {
    let mail = vec![
        letter(1, "a", None),
        letter(2, "b", None),
        letter(3, "c", Some("b")),
        letter(4, "d", None),
    ];
    let (dove, mut client, mut connection) = signed_in(mail, false);
    sync(&client, &mut connection, "INBOX");
    let [a, b, d] = ["a", "b", "d"].map(|n| thread_id(&format!("<{n}@x>")));
    kept_before(&mut client);
    numbered(&dove, &[(1, 100), (2, 100), (3, 100), (4, 200)]);
    sync(&client, &mut connection, "INBOX");
    reopened(&client);
    let all = number_id(None, 100);
    assert_eq!(thread_of(&client, 1), all);
    // Neither id is the whole conversation's, whichever was there first.
    assert_eq!(asked(&client, &a), [row_of(&all, "a")]);
    let mut had = [row_of(&all, "b"), row_of(&all, "c")];
    had.sort();
    assert_eq!(asked(&client, &b), had);
    assert_eq!(asked(&client, &row_of(&b, "c")), [row_of(&all, "c")]);
    // The one shown now is, and one left alone as well.
    assert_eq!(asked(&client, &all), std::slice::from_ref(&all));
    assert_eq!(asked(&client, &d), std::slice::from_ref(&d));

    // Through to the server: made to those messages alone.
    *client.connection.lock() = Some(connection);
    let stored = |change: &dyn Fn() -> Result<()>| {
        dove.take_commands();
        change().unwrap();
        let sent = dove.take_commands();
        let uids = sent.iter().filter_map(|c| c.split_once("UID STORE "));
        let mut uids: Vec<String> = uids
            .filter_map(|(_, rest)| rest.split(' ').next())
            .flat_map(|set| set.split(','))
            .map(str::to_string)
            .collect();
        uids.sort();
        uids
    };
    assert_eq!(stored(&|| client.relabel(&a, &["STARRED"], &[])), ["1"]);
    assert_eq!(stored(&|| client.add_label(&a, "UNREAD")), ["1"]);
    let one = [a.clone()];
    let many = || client.relabel_many(&one, &["STARRED"], &[]).remove(0);
    assert_eq!(stored(&many), ["1"]);
    assert_eq!(stored(&|| client.change(&a, Change::Star)), ["1"]);
}

#[test]
fn deleting_by_an_id_from_before_leaves_the_rest_of_the_conversation() {
    let mail = vec![letter(1, "a", None), letter(2, "b", None)];
    let dove = Dove::start(
        Setup::default(),
        vec![("INBOX", Vec::new()), ("Trash", mail)],
    );
    let mut client = dove.client();
    let mut connection = client.open().unwrap();
    let trash = folder("Trash", Role::Trash);
    client
        .sync_folder_once(&mut connection, &trash, false, Reach::Whole)
        .unwrap();
    client.servers = crate::servers::gmail("ana@gmail.com");
    let known = |client: &Client| client.state.lock().unwrap().folders["Trash"].clone();
    client
        .state
        .lock()
        .unwrap()
        .folders
        .get_mut("Trash")
        .unwrap()
        .gmail_threads_read = false;
    numbered(&dove, &[(1, 100), (2, 100)]);
    client
        .sync_folder_once(&mut connection, &trash, false, Reach::Whole)
        .unwrap();
    let all = number_id(None, 100);
    assert!(known(&client).messages.values().all(|e| e.thread == all));
    *client.connection.lock() = Some(connection);
    client.delete_thread(&thread_id("<a@x>")).unwrap();
    let left: Vec<u32> = known(&client).messages.keys().copied().collect();
    assert_eq!(left, [2]);
    let gone = client.delete_thread(&thread_id("<a@x>")).unwrap_err();
    assert!(crate::mail::is_gone(&gone), "{gone:#}");
}

#[test]
fn a_conversation_that_grows_in_the_next_folder_keeps_old_ids_to_their_messages() {
    let mail = vec![letter(1, "a", None), letter(2, "b", None)];
    let (dove, mut client, mut connection) = signed_in(mail, false);
    sync(&client, &mut connection, "INBOX");
    let [a, b] = ["a", "b"].map(|n| thread_id(&format!("<{n}@x>")));
    copy_in(&client, "Archive", 2, Some("<b@x>"));
    let mut archive = {
        let mut state = client.state.lock().unwrap();
        state.folders.get_mut("INBOX").unwrap().messages.remove(&2);
        state.folders["Archive"].clone()
    };
    kept_before(&mut client);
    numbered(&dove, &[(1, 100)]);
    let read = client.state.lock().unwrap().folders["INBOX"].clone();
    let mut state = client.state.lock().unwrap();
    let mut inbox = read;
    state.regroup("INBOX", None, &mut inbox, &HashMap::from([(1, 100)]));
    state.folders.insert("INBOX".into(), inbox);
    assert_eq!(
        state.folders["INBOX"].messages[&1].thread, a,
        "alone so far"
    );
    state.regroup("Archive", None, &mut archive, &HashMap::from([(9, 100)]));
    state.folders.insert("Archive".into(), archive);
    let all = number_id(None, 100);
    assert_eq!(state.folders["INBOX"].messages[&1].thread, all);
    assert_eq!(state.folders["Archive"].messages[&9].thread, all);
    assert_eq!([state.now(&a), state.now(&b)], [&all, &all]);
    drop(state);
    assert_eq!(asked(&client, &a), [row_of(&all, "a")]);
    assert_eq!(asked(&client, &b), [row_of(&all, "b")]);
}

#[test]
fn an_old_id_split_over_two_folders_is_joined_to_neither_after_a_restart() {
    let mail = ["a", "c", "b"];
    let mail = mail.iter().zip(1..).map(|(n, uid)| letter(uid, n, None));
    let (dove, mut client, mut connection) = signed_in(mail.collect(), false);
    sync(&client, &mut connection, "INBOX");
    let [b, c] = ["b", "c"].map(|n| thread_id(&format!("<{n}@x>")));
    copy_in(&client, "Sent", 3, Some("<f@x>"));
    kept_before(&mut client);
    numbered(&dove, &[(1, 100), (2, 200), (3, 100)]);
    sync(&client, &mut connection, "INBOX");
    reopened(&client);
    let all = number_id(None, 100);
    let mut state = client.state.lock().unwrap();
    let mut sent = state.folders["Sent"].clone();
    state.regroup("Sent", None, &mut sent, &HashMap::from([(9, 200)]));
    state.folders.insert("Sent".into(), sent.clone());
    assert_eq!(state.now(&b), b);
    // A change still reaches both its messages, each where it is.
    let to = sent.messages[&9].thread.clone();
    drop(state);
    assert!(to != c && to == thread_of(&client, 2));
    let mut rows = [row_of(&all, "b"), row_of(&to, "f"), b.clone()];
    rows.sort();
    assert_eq!(asked(&client, &b), rows);
}

#[test]
fn the_newest_message_keeps_the_id_of_a_conversation_gmail_splits() {
    let mail = vec![letter(1, "a", None), letter(2, "b", Some("a"))];
    let (dove, mut client, mut connection) = signed_in(mail, false);
    sync(&client, &mut connection, "INBOX");
    kept_before(&mut client);
    numbered(&dove, &[(1, 100), (2, 200)]);
    sync(&client, &mut connection, "INBOX");
    assert_eq!(thread_of(&client, 2), thread_id("<a@x>"));
    assert_eq!(thread_of(&client, 1), number_id(None, 100));
}

#[test]
fn a_reply_does_not_take_the_id_of_a_conversation_waiting_for_its_number() {
    let mail = [letter(1, "z", None), letter(2, "r", Some("a"))];
    let (dove, mut client, mut connection) = signed_in(vec![mail[0].clone()], false);
    sync(&client, &mut connection, "INBOX");
    let a = thread_id("<a@x>");
    copy_in(&client, "Archive", 1, Some("<a@x>"));
    {
        let mut state = client.state.lock().unwrap();
        let archive = state.folders.get_mut("Archive").unwrap();
        archive.messages.get_mut(&9).unwrap().thread = a.clone();
    }
    kept_before(&mut client);
    dove.folders
        .lock()
        .unwrap()
        .get_mut("INBOX")
        .unwrap()
        .push(mail[1].clone());
    numbered(&dove, &[(1, 100), (2, 300)]);
    sync(&client, &mut connection, "INBOX");
    assert_eq!(thread_of(&client, 2), number_id(None, 300));
    let mut state = client.state.lock().unwrap();
    let mut archive = state.folders["Archive"].clone();
    state.regroup("Archive", None, &mut archive, &HashMap::from([(9, 200)]));
    assert_eq!(archive.messages[&9].thread, a);
}

#[test]
fn indexed_afresh_a_conversation_is_still_found_by_the_ids_it_had() {
    let mail = vec![letter(1, "a", None), letter(2, "b", None)];
    let (dove, mut client, mut connection) = signed_in(mail, false);
    sync(&client, &mut connection, "INBOX");
    let a = thread_id("<a@x>");
    kept_before(&mut client);
    numbered(&dove, &[(1, 100), (2, 100)]);
    sync(&client, &mut connection, "INBOX");
    let all = number_id(None, 100);
    assert_eq!(thread_of(&client, 1), all);
    client.forget_rows();
    reopened(&client);
    sync(&client, &mut connection, "INBOX");
    assert_eq!(thread_of(&client, 1), all);
    // By the id it had before that too, for a snooze or a note.
    let ids = [a.clone(), all.clone()];
    assert_eq!(
        client.threads_now(&ids),
        HashMap::from([(a.clone(), all.clone())])
    );
    assert_eq!(client.read_as(&a), all);
    assert_eq!(asked(&client, &a), [row_of(&all, "a")]);
}

#[test]
fn a_message_gmail_gives_no_number_stays_where_it_was() {
    let mail = vec![
        letter(1, "a", None),
        letter(2, "b", None),
        letter(3, "c", Some("b")),
    ];
    let (dove, mut client, mut connection) = signed_in(mail, false);
    sync(&client, &mut connection, "INBOX");
    let b = thread_id("<b@x>");
    kept_before(&mut client);
    // Not one: asked again at the next look, nothing moved.
    numbered(&dove, &[]);
    sync(&client, &mut connection, "INBOX");
    assert!(!client.state.lock().unwrap().folders["INBOX"].gmail_threads_read);
    assert_eq!(thread_of(&client, 3), b);
    // All but one: that one keeps its conversation's id, which is not joined to another.
    numbered(&dove, &[(1, 100), (2, 100)]);
    sync(&client, &mut connection, "INBOX");
    assert!(client.state.lock().unwrap().folders["INBOX"].gmail_threads_read);
    assert_eq!(thread_of(&client, 3), b);
    assert_eq!(client.state.lock().unwrap().now(&b), b);
    // A later message without a number that names a numbered one never moves that one.
    let all = thread_of(&client, 1);
    dove.folders
        .lock()
        .unwrap()
        .get_mut("INBOX")
        .unwrap()
        .push(letter(4, "e", Some("a")));
    numbered(&dove, &[]);
    sync(&client, &mut connection, "INBOX");
    assert_eq!(
        [thread_of(&client, 1), thread_of(&client, 2)],
        [all.clone(), all]
    );
}

#[test]
fn a_look_that_changes_more_than_the_feed_holds_expires_it() {
    let count = LOG_KEEP as u32;
    let mut mail = vec![letter(1, "a", None)];
    let (dove, mut client, mut connection) = signed_in(std::mem::take(&mut mail), false);
    sync(&client, &mut connection, "INBOX");
    {
        // As many conversations, which Gmail has two and two.
        let mut state = client.state.lock().unwrap();
        let known = state.folders.get_mut("INBOX").unwrap();
        let first = known.messages[&1].clone();
        for uid in 2..=count {
            let mut other = first.clone();
            other.message_id = format!("<m{uid}@x>");
            other.thread = thread_id(&other.message_id);
            known.messages.insert(uid, other);
        }
    }
    let start = client.state.lock().unwrap().seq;
    kept_before(&mut client);
    let numbers: Vec<_> = (1..=count).map(|uid| (uid, u64::from(uid / 2))).collect();
    numbered(&dove, &numbers);
    *client.connection.lock() = Some(connection);
    let expired = client.history(&start.to_string()).unwrap_err();
    assert!(expired.is::<HistoryExpired>(), "{expired:#}");
    // Listed again from there, it goes on as before.
    let at = client.state.lock().unwrap().point();
    client.history(&at.to_string()).unwrap();
}

#[test]
fn a_folder_that_did_not_change_is_still_opened_once_for_its_numbers() {
    let mail = vec![letter(1, "a", None)];
    let (_dove, mut client, mut connection) = signed_in(mail, false);
    sync(&client, &mut connection, "INBOX");
    let known = {
        // As a server with CONDSTORE has it, as Gmail does.
        let mut state = client.state.lock().unwrap();
        let known = state.folders.get_mut("INBOX").unwrap();
        known.mod_seq = Some(5);
        known.clone()
    };
    let mut status = ::imap::types::Mailbox::default();
    status.uid_validity = Some(known.uid_validity);
    status.uid_next = Some(known.uid_next);
    status.exists = 1;
    status.highest_mod_seq = known.mod_seq;
    let inbox = folder("INBOX", Role::Inbox);
    assert!(client.stands_by_status(&inbox, &status));
    kept_before(&mut client);
    assert!(!client.stands_by_status(&inbox, &status));
}
