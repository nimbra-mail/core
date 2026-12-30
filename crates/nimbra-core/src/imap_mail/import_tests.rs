//! A message put into a folder from another account (`Provider::import_message`) over
//! IMAP: there once however often it is asked for, with its flags and the date it was
//! received, and never sent when the look for it could not be made. Against the scripted
//! server (`dove`).

use super::dove::{Does, Dove, DoveRunning, Setup};
use super::exchange_tests::Mail;
use super::*;

const ID: &str = "<offers@shop.example>";

fn raw() -> String {
    format!(
        "From: Shop <news@shop.example>\r\nTo: ana@example.com\r\nSubject: Offers\r\n\
         Date: Mon, 14 Sep 2020 10:00:00 +0000\r\nMessage-ID: {ID}\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=\"us-ascii\"\r\n\r\nThis week.\r\n"
    )
}

/// Read and starred where it was, received on 14 September 2020.
fn was() -> Carried {
    Carried {
        unread: false,
        starred: true,
        received_ms: Some(1_600_077_600_000),
    }
}

/// A server with one mail in its inbox, and its folder Work's id.
fn server() -> (DoveRunning, Client, String) {
    let news = Mail::new(
        9,
        true,
        "Bea <bea@example.org>",
        "ana@example.com",
        "News",
        ".",
    );
    let dove = Dove::start(Setup::default(), vec![("INBOX", vec![news])]);
    let client = dove.client();
    let labels = client.labels().unwrap();
    let work = labels.into_iter().find(|l| l.name == "Work").unwrap().id;
    (dove, client, work)
}

fn appends(dove: &Dove) -> usize {
    let commands = dove.take_commands();
    commands.iter().filter(|c| c.starts_with("APPEND ")).count()
}

#[test]
fn a_message_is_put_in_a_folder_with_its_flags_and_the_date_it_was_received() {
    let (dove, client, work) = server();
    let row = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    assert!(crate::mail::is_message_row(&row), "{row}");
    let there = dove.mail("Work");
    assert_eq!(there.len(), 1);
    assert_eq!(there[0].raw, raw());
    assert!(there[0].seen);
    assert_eq!(there[0].keywords, ["\\Flagged"]);
    assert_eq!(there[0].internal_date, "14-Sep-2020 10:00:00 +0000");
    assert_eq!(dove.mail("INBOX").len(), 1, "nothing else is touched");
    // Listed in its folder at once, as the row it named.
    let (rows, _) = client
        .threads_page(View::Label(0), Some(&work), 50, None)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, crate::mail::thread_of_row(&row));
    assert!(rows[0].starred && !rows[0].unread);
}

#[test]
fn an_unread_message_stays_unread_and_unstarred() {
    let (dove, client, work) = server();
    let state = Carried {
        unread: true,
        ..Carried::default()
    };
    client
        .import_message(raw().as_bytes(), &work, &state)
        .unwrap();
    let there = dove.mail("Work");
    assert!(!there[0].seen);
    assert!(there[0].keywords.is_empty(), "{:?}", there[0].keywords);
}

#[test]
fn asked_twice_it_is_there_once() {
    let (dove, client, work) = server();
    let first = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    let again = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    assert_eq!(first, again);
    assert_eq!(dove.mail("Work").len(), 1);
    assert_eq!(appends(&dove), 1);
    // Another folder takes its own.
    client
        .import_message(raw().as_bytes(), "INBOX", &was())
        .unwrap();
    assert_eq!(dove.mail("INBOX").len(), 2);
}

/// The server kept it but its answer never came: that is an error, and asking again finds
/// it there instead of sending it once more.
#[test]
fn after_a_lost_answer_it_is_not_sent_again() {
    let (dove, client, work) = server();
    dove.rule("APPEND ", 1, Does::DropAfter(1));
    assert!(
        client
            .import_message(raw().as_bytes(), &work, &was())
            .is_err()
    );
    assert_eq!(dove.mail("Work").len(), 1, "the server has it");
    let row = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    assert!(crate::mail::is_message_row(&row));
    assert_eq!(dove.mail("Work").len(), 1);
    assert_eq!(appends(&dove), 1);
}

/// Only a look that found nothing allows the upload: one the server refused does not.
#[test]
fn a_look_the_server_refuses_sends_nothing() {
    let (dove, client, work) = server();
    dove.rule("SEARCH UNDELETED HEADER Message-ID", 1, Does::No("busy"));
    assert!(
        client
            .import_message(raw().as_bytes(), &work, &was())
            .is_err()
    );
    assert_eq!(appends(&dove), 0);
    assert!(dove.mail("Work").is_empty());
}

#[test]
fn an_upload_the_server_refuses_is_an_error() {
    let (dove, client, work) = server();
    dove.rule("APPEND ", 1, Does::No("[OVERQUOTA] Quota exceeded."));
    assert!(
        client
            .import_message(raw().as_bytes(), &work, &was())
            .is_err()
    );
    assert!(dove.mail("Work").is_empty());
}

#[test]
fn what_can_not_be_found_again_or_has_no_folder_is_refused() {
    let (dove, client, work) = server();
    let no_id = raw().replace(&format!("Message-ID: {ID}\r\n"), "");
    assert!(
        client
            .import_message(no_id.as_bytes(), &work, &was())
            .is_err()
    );
    // A folder this account does not have.
    let gone = label_id("Elsewhere");
    assert!(
        client
            .import_message(raw().as_bytes(), &gone, &was())
            .is_err()
    );
    assert_eq!(appends(&dove), 0);
}

/// From one account's server to another's, as an app moves it: read whole there, put here,
/// and taken away again by the row it was given.
#[test]
fn a_message_of_another_account_arrives_as_it_was_and_goes_by_its_row() {
    let (from, source, _) = server();
    let (rows, _) = source.threads_page(View::Inbox, None, 50, None).unwrap();
    let messages = source.thread(&rows[0].id).unwrap();
    let whole = source
        .download(&messages[0].key, crate::mail::ORIGINAL)
        .unwrap();
    assert_eq!(whole, from.mail("INBOX")[0].raw.as_bytes());
    // What it keeps: read, not starred, received when the server says it was.
    let kept = source.carried(&messages[0].key).expect("indexed");
    assert!(!kept.unread && !kept.starred);
    assert_eq!(kept.received_ms, Some(1_797_240_600_000));
    assert_eq!(source.carried("not-a-key"), None);
    let (to, target, work) = server();
    let row = target.import_message(&whole, &work, &was()).unwrap();
    assert_eq!(to.mail("Work")[0].raw.as_bytes(), whole);
    assert_eq!(from.mail("INBOX").len(), 1, "where it was is not touched");
    target.change(&row, Change::Trash).unwrap();
    assert!(to.mail("Work").is_empty());
    assert_eq!(to.mail("Trash").len(), 1);
    assert_eq!(to.mail("INBOX").len(), 1);
}

/// A copy another program only marked as deleted is not one the folder keeps: the next
/// clean-up takes it away, so the message is sent.
#[test]
fn a_copy_marked_as_deleted_does_not_count() {
    let (dove, client, work) = server();
    client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    dove.mark_deleted("Work");
    client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    assert_eq!(appends(&dove), 2);
    assert_eq!(dove.mail("Work").len(), 2);
}

/// A search by header finds a part of a Message-ID, in any case: only the very same one
/// counts as there already. One written without brackets is found again too.
#[test]
fn only_the_very_same_message_id_counts_as_there() {
    let (dove, client, work) = server();
    client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    for other in ["<OFFERS@shop.example>", "<ffers@shop.example>"] {
        let near = raw().replace(ID, other);
        client
            .import_message(near.as_bytes(), &work, &was())
            .unwrap();
    }
    assert_eq!(dove.mail("Work").len(), 3);
    let bare = raw().replace(ID, "bare@shop.example");
    for _ in 0..2 {
        client
            .import_message(bare.as_bytes(), &work, &was())
            .unwrap();
    }
    assert_eq!(dove.mail("Work").len(), 4);
    assert_eq!(appends(&dove), 4);
}

/// The server says OK but the folder does not have it: an error, so that nothing is taken
/// away where it came from.
#[test]
fn an_upload_that_is_not_in_the_folder_after_it_is_an_error() {
    let (dove, client, work) = server();
    dove.rule("APPEND ", 1, Does::Says(""));
    assert!(
        client
            .import_message(raw().as_bytes(), &work, &was())
            .is_err()
    );
    assert!(dove.mail("Work").is_empty());
}

/// A date no server would read is left out, and the message still goes.
#[test]
fn a_date_out_of_range_is_left_out() {
    let (dove, client, work) = server();
    // Past what can be told at all, the year 10000, and 1969.
    for (n, at) in [i64::MAX / 2, 253_402_300_800_000, -86_400_000]
        .into_iter()
        .enumerate()
    {
        let state = Carried {
            received_ms: Some(at),
            ..was()
        };
        let raw = raw().replace(ID, &format!("<{n}@shop.example>"));
        client
            .import_message(raw.as_bytes(), &work, &state)
            .unwrap();
    }
    let commands = dove.take_commands();
    let sent: Vec<_> = commands
        .iter()
        .filter(|c| c.starts_with("APPEND "))
        .collect();
    assert_eq!(sent.len(), 3);
    for append in sent {
        let head = append.lines().next().unwrap();
        assert!(!head.contains("-19") && !head.contains("10000"), "{head}");
        assert_eq!(head.matches('"').count() % 2, 0, "{head}");
    }
    let there = dove.mail("Work");
    // The test server's own date, for one that came without.
    assert!(
        there
            .iter()
            .all(|m| m.internal_date == "14-Dec-2026 09:30:00 +0000")
    );
}

/// Umlauts, a cedilla and an apostrophe, in the message (as encoded words in its headers
/// and as they are in its text) and in the name of the folder, nested in another: the
/// message arrives byte for byte, and is listed under that folder with its subject read.
#[test]
fn letters_beyond_ascii_arrive_as_they_were_in_a_folder_named_with_them() {
    let (dove, client, _) = server();
    let folder = client.create_label("Aufträge/L'été, ça va").unwrap();
    assert_eq!(folder.name, "Aufträge/L'été, ça va");
    let raw = "From: =?UTF-8?Q?J=C3=BCrg_M=C3=BCller?= <juerg@example.org>\r\n\
               To: ana@example.com\r\n\
               Subject: =?UTF-8?B?R3LDvHNzZSBhdXMgWsO8cmljaDogw6dhIHZhLCBjJ2VzdCBsJ8OpdMOpIQ==?=\r\n\
               Date: Mon, 14 Sep 2020 10:00:00 +0000\r\nMessage-ID: <gruesse@example.org>\r\n\
               MIME-Version: 1.0\r\nContent-Type: text/plain; charset=\"utf-8\"\r\n\
               Content-Transfer-Encoding: 8bit\r\n\r\n\
               Grüsse aus Zürich: ça va, c'est l'été! Äpfel, Öl, Übung, Straße, garçon.\r\n";
    let row = client
        .import_message(raw.as_bytes(), &folder.id, &was())
        .unwrap();
    let on_server: Vec<Mail> = ["Auftr&AOQ-ge/L'&AOk-t&AOk-, &AOc-a va"]
        .iter()
        .flat_map(|name| dove.mail(name))
        .collect();
    assert_eq!(
        on_server.len(),
        1,
        "in the folder, under its name on the wire"
    );
    assert_eq!(on_server[0].raw, raw);
    let (rows, _) = client
        .threads_page(View::Label(0), Some(&folder.id), 50, None)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].subject, "Grüsse aus Zürich: ça va, c'est l'été!");
    assert_eq!(rows[0].sender, "Jürg Müller");
    let read = client.thread(crate::mail::thread_of_row(&row)).unwrap();
    let whole = client
        .download(&read[0].key, crate::mail::ORIGINAL)
        .unwrap();
    assert_eq!(whole, raw.as_bytes());
    // Asked again: found by its Message-ID in that folder, not sent again.
    client
        .import_message(raw.as_bytes(), &folder.id, &was())
        .unwrap();
    assert_eq!(appends(&dove), 1);
}

/// The sender writes the Message-ID: another message with the same one, whether its sender
/// gives it to all of theirs or made it to pass for this one, is not this one. This one is
/// sent, and found again when asked for once more.
#[test]
fn another_message_with_the_same_message_id_does_not_count_as_there() {
    let (dove, client, work) = server();
    let others = [
        raw().replace("This week.", "Last week."),
        raw().replace("14 Sep 2020", "13 Sep 2020"),
        raw().replace("Subject: Offers", "Subject: Other offers"),
        raw().replace("news@shop.example", "mallory@evil.example"),
    ];
    for (n, other) in others.iter().enumerate() {
        client
            .import_message(other.as_bytes(), &work, &was())
            .unwrap();
        assert_eq!(dove.mail("Work").len(), n + 1);
    }
    for _ in 0..2 {
        client
            .import_message(raw().as_bytes(), &work, &was())
            .unwrap();
    }
    let there = dove.mail("Work");
    assert_eq!(there.len(), 5);
    assert_eq!(there[4].raw, raw());
}

/// The server says OK but keeps nothing, with another message of the same Message-ID in the
/// folder: that one does not vouch for this one.
#[test]
fn another_message_does_not_vouch_for_an_upload_that_is_not_there() {
    let (dove, client, work) = server();
    let other = raw().replace("This week.", "Last week.");
    client
        .import_message(other.as_bytes(), &work, &was())
        .unwrap();
    dove.rule("APPEND ", 1, Does::Says(""));
    let failed = client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap_err();
    assert!(failed.is::<NotKept>(), "{failed:#}");
    assert_eq!(dove.mail("Work").len(), 1);
}

/// The copy the other account received itself is the same message, though the servers on its
/// way wrote other headers above it.
#[test]
fn the_copy_the_other_account_received_counts_as_there() {
    let (dove, client, work) = server();
    let received = format!("Received: from mx.example.net by here\r\n{}", raw());
    client
        .import_message(received.as_bytes(), &work, &was())
        .unwrap();
    client
        .import_message(raw().as_bytes(), &work, &was())
        .unwrap();
    assert_eq!(dove.mail("Work").len(), 1);
}

/// Unread and put into the inbox by hand, it is a change, not mail that just arrived.
#[test]
fn a_message_put_in_the_inbox_is_not_new_mail() {
    let (_dove, client, _) = server();
    client.threads_page(View::Inbox, None, 50, None).unwrap();
    let before = client.state.lock().unwrap().point().to_string();
    let writes = client.writes();
    let state = Carried {
        unread: true,
        ..Carried::default()
    };
    let row = client
        .import_message(raw().as_bytes(), "INBOX", &state)
        .unwrap();
    let changes = client.history(&before).unwrap();
    let thread = crate::mail::thread_of_row(&row).to_string();
    assert!(changes.threads.contains(&thread));
    assert!(changes.new_unread_inbox.is_empty());
    assert!(client.writes() > writes);
}

/// What `carried` says is that copy's own, and nothing once the folder was numbered anew.
#[test]
fn a_message_says_what_it_keeps() {
    let (_dove, client, work) = server();
    let state = Carried {
        unread: true,
        ..was()
    };
    let row = client
        .import_message(raw().as_bytes(), &work, &state)
        .unwrap();
    let thread = crate::mail::thread_of_row(&row);
    let key = client.thread(thread).unwrap()[0].key.clone();
    assert_eq!(client.carried(&key), Some(state));
    let (folder, validity, uid) = parse_key(&key).unwrap();
    assert_eq!(
        client.carried(&message_key(&folder, validity + 1, uid)),
        None
    );
}
