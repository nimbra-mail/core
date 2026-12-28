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
    client.sync_folder_once(connection, &folder, false).unwrap();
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

    let d = thread_of(&client, 4);
    assert_eq!(
        [thread_of(&client, 1), thread_of(&client, 2)],
        [a.clone(), a.clone()]
    );
    assert_eq!(thread_of(&client, 3), c);
    assert!(d != c && d != a);
    let folders = [folder("INBOX", Role::Inbox), folder("Sent", Role::Sent)];
    assert_eq!(client.copies_in(&folders, &b).len(), 3, "by the old id");
    {
        let state = client.state.lock().unwrap();
        assert_eq!(state.now(&b), a);
        assert_eq!(state.now(&c), c, "a split leaves the old id where it is");
        assert!(state.kept_from[&a].contains_key("<b@x>"));
        assert!(state.kept_from[&c].contains_key("<c@x>"));
        assert!(state.kept_from[&d].contains_key("<d@x>"));
        let told: Vec<_> = state.log.iter().filter(|(seq, ..)| *seq > before).collect();
        for id in [&a, &b, &c, &d] {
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
    assert_eq!(thread_of(&client, 4), d);
    dove.folders
        .lock()
        .unwrap()
        .get_mut("INBOX")
        .unwrap()
        .push(letter(5, "e", Some("c")));
    numbered(&dove, &[(5, 300)]);
    sync(&client, &mut connection, "INBOX");
    assert_eq!(thread_of(&client, 5), d);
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
    assert_eq!(thread_of(&client, 2), a);
    let mut state = client.state.lock().unwrap();
    assert_eq!(state.folders["Sent"].messages[&9].thread, b);
    assert_eq!(state.now(&b), b, "not joined while a message is left in it");
    assert_eq!(
        [&state.origins[&a], &state.origins[&b]],
        [&["Work"], &["Work"]]
    );

    // Its number says it is in the same one: now the old id is joined.
    let mut sent = state.folders["Sent"].clone();
    state.regroup("Sent", None, &mut sent, &HashMap::from([(9, 100)]));
    assert_eq!(sent.messages[&9].thread, a);
    assert_eq!(state.now(&b), a);
}

#[test]
fn an_old_id_whose_messages_went_two_ways_is_joined_to_neither() {
    let mail = ["a", "c", "b", "d", "e"];
    let mail = mail.iter().zip(1..).map(|(n, uid)| letter(uid, n, None));
    let (dove, mut client, mut connection) = signed_in(mail.collect(), false);
    sync(&client, &mut connection, "INBOX");
    let [b, c, d] = ["b", "c", "d"].map(|n| thread_id(&format!("<{n}@x>")));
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
    assert_eq!(sent.messages[&9].thread, c);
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
    assert_eq!(thread_of(&client, 1), thread_id("<a@x>"));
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
