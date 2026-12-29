//! Where the user's own messages are once their conversation was filed, and brought back,
//! over IMAP: in Sent, as before. Against the scripted server (`dove`).

use std::collections::BTreeMap;

use super::dove::{Dove, DoveRunning, Setup};
use super::exchange_tests::Mail;
use super::*;

/// A conversation in the inbox: Bea's mail and the account's reply to it, which is in Sent.
/// Budget is in Work already, and News stays in the inbox.
fn answered(reply_to: &str) -> (DoveRunning, Client, String, String) {
    let asked = Mail::new(
        3,
        true,
        "Bea <bea@example.org>",
        "ana@example.com",
        "Trip",
        "?",
    );
    let mut reply = Mail::new(7, true, "ana@example.com", reply_to, "Re: Trip", "Yes.");
    let answers = "In-Reply-To: <3.ana@example.com@fabrikam.com>\r\n\
                   References: <3.ana@example.com@fabrikam.com>\r\nMIME-Version";
    reply.raw = reply.raw.replacen("MIME-Version", answers, 1);
    let budget = Mail::new(
        5,
        true,
        "Bea <bea@example.org>",
        "ana@example.com",
        "Budget",
        ".",
    );
    let news = Mail::new(
        9,
        true,
        "Bea <bea@example.org>",
        "ana@example.com",
        "News",
        ".",
    );
    let mail = vec![
        ("INBOX", vec![asked, news]),
        ("Sent", vec![reply]),
        ("Work", vec![budget]),
    ];
    let dove = Dove::start(Setup::default(), mail);
    let client = dove.client();
    let labels = client.labels().unwrap();
    let work = labels.into_iter().find(|l| l.name == "Work").unwrap().id;
    client.threads_page(View::Sent, None, 50, None).unwrap();
    client
        .threads_page(View::Label(0), Some(&work), 50, None)
        .unwrap();
    let (rows, _) = client.threads_page(View::Inbox, None, 50, None).unwrap();
    let trip = rows.into_iter().find(|r| r.subject == "Trip").unwrap();
    assert_eq!(trip.message_count, 2, "the reply is of the conversation");
    (dove, client, trip.id, work)
}

/// The subjects in each folder that has mail, sorted.
fn held(dove: &Dove) -> BTreeMap<String, Vec<String>> {
    let subject = |mail: &Mail| {
        let line = mail.raw.lines().find(|l| l.starts_with("Subject: "));
        line.unwrap()["Subject: ".len()..].to_string()
    };
    let folders = dove.folders.lock().unwrap();
    (folders.iter())
        .filter(|(_, mail)| !mail.is_empty())
        .map(|(name, mail)| {
            let mut subjects: Vec<String> = mail.iter().map(subject).collect();
            subjects.sort();
            (name.clone(), subjects)
        })
        .collect()
}

fn at(folders: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
    (folders.iter())
        .map(|(name, mail)| {
            let mut subjects: Vec<String> = mail.iter().map(|s| s.to_string()).collect();
            subjects.sort();
            (name.to_string(), subjects)
        })
        .collect()
}

const START: &[(&str, &[&str])] = &[
    ("INBOX", &["Trip", "News"]),
    ("Sent", &["Re: Trip"]),
    ("Work", &["Budget"]),
];

/// `answered`, as a version that copied the reply too had moved it to Work.
fn filed_with_its_reply() -> (DoveRunning, Client, String, String) {
    let (dove, _, trip, work) = answered("bea@example.org");
    {
        let mut folders = dove.folders.lock().unwrap();
        let mut asked = folders.get_mut("INBOX").unwrap().remove(0);
        let mut reply = folders["Sent"][0].clone();
        (asked.uid, reply.uid) = (6, 7);
        folders.get_mut("Work").unwrap().extend([asked, reply]);
    }
    let filed: &[(&str, &[&str])] = &[
        ("INBOX", &["News"]),
        ("Sent", &["Re: Trip"]),
        ("Work", &["Budget", "Trip", "Re: Trip"]),
    ];
    assert_eq!(held(&dove), at(filed));
    let client = dove.client();
    client.labels().unwrap();
    client.threads_page(View::Sent, None, 50, None).unwrap();
    let rows = look(&client, &work);
    let row = rows.iter().find(|r| r.id == trip).unwrap();
    assert_eq!(row.message_count, 2);
    (dove, client, trip, work)
}

/// Opens the folder of a label: its rows.
fn look(client: &Client, label: &str) -> Vec<Summary> {
    let page = client.threads_page(View::Label(0), Some(label), 50, None);
    page.unwrap().0
}

#[test]
fn a_reply_stays_in_sent_when_its_conversation_is_moved_and_brought_back() {
    let (dove, client, trip, work) = answered("bea@example.org");
    assert_eq!(held(&dove), at(START));
    // Move to Work, as the app sends it: the label, then out of the inbox.
    client.relabel(&trip, &[&work], &[]).unwrap();
    client.change(&trip, Change::Archive).unwrap();
    let moved: &[(&str, &[&str])] = &[
        ("INBOX", &["News"]),
        ("Sent", &["Re: Trip"]),
        ("Work", &["Budget", "Trip"]),
    ];
    assert_eq!(held(&dove), at(moved), "the reply was copied into Work");
    // Undo: back to the inbox and out of Work.
    client.relabel(&trip, &["INBOX"], &[&work]).unwrap();
    assert_eq!(held(&dove), at(START), "the reply was put in the inbox");
    // In one change, as the phones and the assistants send it.
    client.relabel(&trip, &[&work], &["INBOX"]).unwrap();
    assert_eq!(held(&dove), at(moved), "the reply was copied into Work");
}

/// The folder lists the conversation with the reply, which is in Sent alone: here, and on a
/// client that never saw it in the inbox.
#[test]
fn a_filed_conversation_still_shows_the_reply_that_is_in_sent() {
    let (dove, client, trip, work) = answered("bea@example.org");
    client.relabel(&trip, &[&work], &["INBOX"]).unwrap();
    assert_eq!(held(&dove)["Work"], ["Budget", "Trip"]);
    let afresh = dove.client();
    afresh.labels().unwrap();
    for client in [&client, &afresh] {
        assert!(look(client, &work).iter().any(|r| r.id == trip));
        let messages = client.thread(&trip).unwrap();
        let own: Vec<bool> = messages.iter().map(|m| m.own_copy).collect();
        assert_eq!(own, [false, true]);
        // A first page does not wait for Sent (the inbox's neither): its rows have it after.
        let rows = look(client, &work);
        let row = rows.iter().find(|r| r.id == trip).unwrap();
        assert_eq!(row.message_count, 2);
        assert!(row.labels.contains(&work) && row.labels.iter().any(|l| l == "SENT"));
    }
}

#[test]
fn a_reply_stays_in_sent_when_its_labelled_conversation_comes_back_from_done() {
    let (dove, client, trip, work) = answered("bea@example.org");
    client.relabel(&trip, &[&work], &[]).unwrap();
    client.change(&trip, Change::Archive).unwrap();
    client.change(&trip, Change::Unarchive).unwrap();
    let back: &[(&str, &[&str])] = &[
        ("INBOX", &["News", "Trip"]),
        ("Sent", &["Re: Trip"]),
        ("Work", &["Budget", "Trip"]),
    ];
    assert_eq!(held(&dove), at(back), "the reply was copied");
    client.relabel(&trip, &[], &[&work]).unwrap();
    assert_eq!(held(&dove), at(START));
}

/// Earlier versions copied the reply into the folder: that copy does not come to the inbox
/// with the conversation, by Undo or back from Done.
#[test]
fn a_reply_copied_into_a_folder_before_does_not_come_back_to_the_inbox() {
    let (dove, client, trip, work) = filed_with_its_reply();
    client.relabel(&trip, &["INBOX"], &[&work]).unwrap();
    assert_eq!(held(&dove), at(START), "the reply was put in the inbox");

    let (dove, client, trip, work) = filed_with_its_reply();
    client.change(&trip, Change::Unarchive).unwrap();
    let back: &[(&str, &[&str])] = &[
        ("INBOX", &["News", "Trip"]),
        ("Sent", &["Re: Trip"]),
        ("Work", &["Budget", "Trip", "Re: Trip"]),
    ];
    assert_eq!(held(&dove), at(back), "the reply was put in the inbox");
    client.relabel(&trip, &[], &[&work]).unwrap();
    assert_eq!(held(&dove), at(START));
}

/// A copy of the reply that is in a folder goes with its conversation to the next one,
/// rather than being deleted; a label more copies nothing of it.
#[test]
fn a_reply_copied_into_a_folder_before_moves_with_its_conversation() {
    let (dove, client, trip, _) = filed_with_its_reply();
    let play = client.create_label("Play").unwrap().id;
    client.relabel(&trip, &[&play], &[]).unwrap();
    let labelled: &[(&str, &[&str])] = &[
        ("INBOX", &["News"]),
        ("Play", &["Trip"]),
        ("Sent", &["Re: Trip"]),
        ("Work", &["Budget", "Trip", "Re: Trip"]),
    ];
    assert_eq!(held(&dove), at(labelled), "the reply was copied again");

    let (dove, client, trip, work) = filed_with_its_reply();
    let play = client.create_label("Play").unwrap().id;
    client.relabel(&trip, &[&play], &[&work]).unwrap();
    let moved: &[(&str, &[&str])] = &[
        ("INBOX", &["News"]),
        ("Play", &["Trip", "Re: Trip"]),
        ("Sent", &["Re: Trip"]),
        ("Work", &["Budget"]),
    ];
    assert_eq!(held(&dove), at(moved));
}

/// Filed from one folder to another, with the reply in Sent alone.
#[test]
fn a_reply_stays_in_sent_when_its_conversation_goes_from_folder_to_folder() {
    let (dove, client, trip, work) = answered("bea@example.org");
    let play = client.create_label("Play").unwrap().id;
    client.relabel(&trip, &[&work], &["INBOX"]).unwrap();
    client.relabel(&trip, &[&play], &[&work]).unwrap();
    let moved: &[(&str, &[&str])] = &[
        ("INBOX", &["News"]),
        ("Play", &["Trip"]),
        ("Sent", &["Re: Trip"]),
        ("Work", &["Budget"]),
    ];
    assert_eq!(held(&dove), at(moved));
}

/// A reply being written stays in Drafts, where it can be gone on with.
#[test]
fn a_draft_stays_in_drafts_when_its_conversation_is_moved() {
    let (dove, client, trip, work) = answered("bea@example.org");
    let mut draft = dove.folders.lock().unwrap()["Sent"][0].clone();
    draft.raw = (draft.raw)
        .replace("Subject: Re: Trip", "Subject: Re: Trip, a draft")
        .replace("Message-ID: <7.", "Message-ID: <8.");
    let drafts = vec![draft];
    (dove.folders.lock().unwrap()).insert("Drafts".into(), drafts);
    client.threads_page(View::Drafts, None, 50, None).unwrap();
    assert_eq!(client.summary(&trip, false).unwrap().message_count, 3);
    client.relabel(&trip, &[&work], &["INBOX"]).unwrap();
    let moved: &[(&str, &[&str])] = &[
        ("Drafts", &["Re: Trip, a draft"]),
        ("INBOX", &["News"]),
        ("Sent", &["Re: Trip"]),
        ("Work", &["Budget", "Trip"]),
    ];
    assert_eq!(held(&dove), at(moved));
}

/// The user's own message is filed when it is what was asked for: its row alone, a
/// conversation of nothing else, or one whose other mail is in Trash and stays there.
#[test]
fn the_users_own_message_is_filed_where_nothing_else_would_be() {
    let filed = ["Budget", "Re: Trip"];
    let (dove, client, trip, work) = answered("bea@example.org");
    let reply = message_hash("<7.bea@example.org@fabrikam.com>");
    let row = crate::mail::message_row_id(&trip, &reply);
    client.relabel(&row, &[&work], &[]).unwrap();
    assert_eq!(held(&dove)["Work"], filed);
    assert_eq!(held(&dove)["Sent"], ["Re: Trip"]);

    let (dove, _, _, work) = answered("bea@example.org");
    (dove.folders.lock().unwrap()).insert("INBOX".into(), Vec::new());
    let client = dove.client();
    client.labels().unwrap();
    let (rows, _) = client.threads_page(View::Sent, None, 50, None).unwrap();
    client.relabel(&rows[0].id, &[&work], &[]).unwrap();
    assert_eq!(held(&dove)["Work"], filed);
    assert_eq!(held(&dove)["Sent"], ["Re: Trip"]);

    let (dove, client, trip, work) = answered("bea@example.org");
    let asked = message_hash("<3.ana@example.com@fabrikam.com>");
    let row = crate::mail::message_row_id(&trip, &asked);
    client.change(&row, Change::Trash).unwrap();
    client.relabel(&trip, &[&work], &[]).unwrap();
    assert_eq!(held(&dove)["Work"], filed, "nothing was filed");
    assert_eq!(held(&dove)["Trash"], ["Trip"]);
    assert_eq!(held(&dove)["Sent"], ["Re: Trip"]);
}

/// Trash takes the reply with the rest, and Restore puts each back where it was.
#[test]
fn trash_takes_the_reply_of_a_filed_conversation_too() {
    let (dove, client, trip, work) = answered("bea@example.org");
    client.relabel(&trip, &[&work], &["INBOX"]).unwrap();
    let filed = held(&dove);
    client.change(&trip, Change::Trash).unwrap();
    let binned: &[(&str, &[&str])] = &[
        ("INBOX", &["News"]),
        ("Trash", &["Trip", "Re: Trip"]),
        ("Work", &["Budget"]),
    ];
    assert_eq!(held(&dove), at(binned));
    client.change(&trip, Change::Untrash).unwrap();
    assert_eq!(held(&dove), filed);
}

/// Archive asked for by name beside a label (a move there from a folder): the reply is not
/// copied into it, and so is not taken for mail that arrived when it all comes back.
#[test]
fn a_reply_is_not_put_in_archive_with_its_conversation() {
    let (dove, client, trip, work) = answered("bea@example.org");
    client.relabel(&trip, &[&work, "ARCHIVE"], &[]).unwrap();
    client.change(&trip, Change::Archive).unwrap();
    let filed: &[(&str, &[&str])] = &[
        ("Archive", &["Trip"]),
        ("INBOX", &["News"]),
        ("Sent", &["Re: Trip"]),
        ("Work", &["Budget", "Trip"]),
    ];
    assert_eq!(held(&dove), at(filed));
    client.change(&trip, Change::Unarchive).unwrap();
    client.relabel(&trip, &[], &[&work]).unwrap();
    assert_eq!(held(&dove), at(START));
}

/// A message the account sent to itself arrived too: it is filed, and comes back to the
/// inbox, with the rest, though its copy there was the one that left.
#[test]
fn mail_to_oneself_comes_back_to_the_inbox_with_its_conversation() {
    let (dove, client, trip, work) = answered("ana@example.com");
    // As it arrived: in the inbox as well.
    let mut note = dove.folders.lock().unwrap()["Sent"][0].clone();
    note.uid = 11;
    dove.folders
        .lock()
        .unwrap()
        .get_mut("INBOX")
        .unwrap()
        .push(note);
    client.threads_page(View::Inbox, None, 50, None).unwrap();
    client.relabel(&trip, &[&work], &[]).unwrap();
    client.change(&trip, Change::Archive).unwrap();
    assert_eq!(held(&dove)["Work"], ["Budget", "Re: Trip", "Trip"]);
    client.relabel(&trip, &["INBOX"], &[&work]).unwrap();
    let back: &[(&str, &[&str])] = &[
        ("INBOX", &["News", "Trip", "Re: Trip"]),
        ("Sent", &["Re: Trip"]),
        ("Work", &["Budget"]),
    ];
    assert_eq!(held(&dove), at(back));
}

/// The user's own post to a mailing list comes back from it, so it is in Sent and in the
/// inbox. Where each message is in one folder, a move files the inbox's copy, and Undo
/// brings it back rather than leaving it in the folder.
#[test]
fn on_a_one_folder_server_a_post_a_list_sent_back_returns_to_the_inbox() {
    let (dove, client, trip, work) = answered("friends@lists.example.org");
    let mut post = dove.folders.lock().unwrap()["Sent"][0].clone();
    post.uid = 11;
    dove.folders
        .lock()
        .unwrap()
        .get_mut("INBOX")
        .unwrap()
        .push(post);
    client.state.lock().unwrap().one_folder = true;
    client.threads_page(View::Inbox, None, 50, None).unwrap();
    let start = held(&dove);
    client.relabel(&trip, &[&work], &[]).unwrap();
    let moved: &[(&str, &[&str])] = &[
        ("INBOX", &["News"]),
        ("Sent", &["Re: Trip"]),
        ("Work", &["Budget", "Trip", "Re: Trip"]),
    ];
    assert_eq!(held(&dove), at(moved));
    client.relabel(&trip, &["INBOX"], &[&work]).unwrap();
    assert_eq!(held(&dove), start, "the post was left in the folder");
}
