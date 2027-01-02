//! What someone waits for while the account is looked at folder by folder (`sync_watched`):
//! it goes between two folders, not after them all. Against the scripted server (`dove`).

use super::dove::{Dove, DoveRunning, Setup};
use super::exchange_tests::Mail;
use super::*;

const FOLDERS: [&str; 5] = ["INBOX", "Archive", "Drafts", "Sent", "Work"];

fn letter(name: &str) -> Mail {
    let mut mail = Mail::new(1, false, "", "", "", "");
    mail.raw = format!(
        "From: Bea <bea@example.org>\r\nTo: ana@example.com\r\nSubject: About {name}\r\n\
         Date: Wed, 30 Dec 2026 10:00:00 +0000\r\nMessage-ID: <{name}@x>\r\n\r\nText.\r\n"
    );
    mail
}

/// One message in each folder, all of them indexed.
fn looked_at() -> (DoveRunning, Client) {
    let mail = FOLDERS.map(|folder| (folder, vec![letter(folder)]));
    let dove = Dove::start(Setup::default(), mail.into());
    let client = dove.client();
    client.sync_watched(true).unwrap();
    dove.take_commands();
    (dove, client)
}

/// Runs `asked` while a look at every folder is held at its first one, and gives what the
/// server was sent in all.
fn during_a_look(dove: &Dove, client: &Client, asked: impl FnOnce() + Send) -> Vec<String> {
    let gate = dove.gate("SELECT");
    std::thread::scope(|scope| {
        let look = scope.spawn(|| client.sync_watched(true).unwrap());
        gate.wait_for(1);
        let asked = scope.spawn(asked);
        while client.connection.asked() < 2 {
            std::thread::yield_now();
        }
        gate.open();
        asked.join().unwrap();
        look.join().unwrap();
    });
    dove.take_commands()
}

/// How many folders were opened before the first command with `what` in it.
fn opened_before(commands: &[String], what: &str) -> usize {
    let at = commands.iter().position(|command| command.contains(what));
    let before = &commands[..at.unwrap_or_else(|| panic!("{commands:#?}"))];
    before.iter().filter(|c| c.starts_with("SELECT")).count()
}

#[test]
fn a_change_made_during_a_look_waits_for_one_folder() {
    let (dove, client) = looked_at();
    let id = thread_id("<INBOX@x>");
    let commands = during_a_look(&dove, &client, || {
        client.change(&id, Change::MarkRead).unwrap()
    });
    assert!(opened_before(&commands, "STORE") <= 2, "{commands:#?}");
    // The look goes on to the folders left, and takes nothing of the change back.
    for folder in FOLDERS {
        let select = |c: &String| c.starts_with("SELECT") && c.contains(folder);
        assert!(commands.iter().any(select), "{folder}: {commands:#?}");
    }
    assert!(dove.mail("INBOX")[0].seen);
    assert!(client.state.lock().unwrap().folders["INBOX"].messages[&1].seen);
}

#[test]
fn changes_made_during_a_look_go_out_in_the_order_they_were_made() {
    let (dove, client) = looked_at();
    let id = thread_id("<INBOX@x>");
    during_a_look(&dove, &client, || {
        client.change(&id, Change::MarkRead).unwrap();
        client.change(&id, Change::MarkUnread).unwrap();
    });
    assert!(!dove.mail("INBOX")[0].seen);
    assert!(!client.state.lock().unwrap().folders["INBOX"].messages[&1].seen);
}
