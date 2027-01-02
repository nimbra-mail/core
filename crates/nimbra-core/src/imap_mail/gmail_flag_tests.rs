//! Gmail's servers move every folder's HIGHESTMODSEQ with any change in the account. A look
//! for changes opens only the folders where a flag change is looked for at once, and reads
//! no folder's flags whole for it.

use super::dove::{Does, Dove, DoveRunning, Setup};
use super::exchange_tests::Mail;
use super::*;

const ALL: &str = "[Gmail]/All Mail";
const LABELS: [&str; 3] = ["Clients", "Invoices", "Travel"];

/// The `n`th message, a minute after the one before.
fn letter(n: u32) -> Mail {
    let mut mail = Mail::new(n, false, "", "", "", "");
    mail.raw = format!(
        "From: Bea <bea@example.org>\r\nTo: ana@example.com\r\nSubject: Letter {n}\r\n\
         Date: Mon, 14 Sep 2026 10:{:02}:00 +0000\r\nMessage-ID: <m{n}@x>\r\n\r\nHi.\r\n",
        n % 60
    );
    mail
}

/// Gmail's server with ten messages in All Mail, the last three in the Inbox and the first
/// three in every label, and a client that has indexed all of them.
fn indexed() -> (DoveRunning, Client) {
    let setup = Setup {
        condstore: true,
        gmail: true,
        ..Default::default()
    };
    let mut mail = vec![
        (ALL, (1..=10).map(letter).collect()),
        ("INBOX", (8..=10).map(letter).collect::<Vec<_>>()),
    ];
    mail.extend(LABELS.map(|label| (label, (1..=3).map(letter).collect())));
    let dove = Dove::start(setup, mail);
    let mut client = dove.client();
    client.with(true, |_| Ok(())).unwrap();
    // The connection made, the server is taken for Gmail's from here on.
    client.servers = crate::servers::gmail("ana@gmail.com");
    client
        .with(true, |connection| {
            for folder in client.folders(connection)? {
                client.sync_folder(connection, &folder)?;
            }
            Ok(())
        })
        .unwrap();
    // Each folder's newest flags are read a first time, a few folders a look.
    for _ in 0..8 {
        client.sync_watched(true).unwrap();
    }
    dove.take_commands();
    (dove, client)
}

/// The folders these commands opened.
fn opened(commands: &[String]) -> Vec<&str> {
    let mut opened: Vec<&str> = commands
        .iter()
        .filter_map(|c| c.strip_prefix("SELECT "))
        .map(|name| name.split(" (").next().unwrap().trim_matches('"'))
        .collect();
    opened.sort();
    opened
}

/// How many of these commands read every flag of a range, not only those that changed.
fn whole_reads(commands: &[String]) -> usize {
    commands
        .iter()
        .filter(|c| c.contains("FLAGS") && c.contains("FETCH") && !c.contains("CHANGEDSINCE"))
        .count()
}

fn seen(client: &Client, folder: &str, uid: u32) -> bool {
    client.state.lock().unwrap().folders[folder].messages[&uid].seen
}

/// As if the last looks at every folder were `by` ago.
fn time_goes_by(client: &Client, by: Duration) {
    let by = by.as_secs();
    for known in client.state.lock().unwrap().folders.values_mut() {
        known.synced = known.synced.map(|at| at - by);
        for (at, _) in &mut known.settling {
            *at -= by;
        }
    }
}

#[test]
fn a_change_opens_the_folders_that_matter_and_reads_no_flags_whole() {
    let (dove, client) = indexed();
    dove.read_elsewhere(&letter(9).raw, true);
    client.sync_watched(false).unwrap();
    let commands = dove.take_commands();
    assert!(seen(&client, ALL, 9) && seen(&client, "INBOX", 9));
    assert_eq!(whole_reads(&commands), 0, "{commands:#?}");
    assert_eq!(opened(&commands), ["INBOX", ALL]);
    // The labels are, once their look is due.
    time_goes_by(&client, SLOW_SYNC);
    client.sync_watched(false).unwrap();
    let commands = dove.take_commands();
    assert!(LABELS.iter().all(|label| opened(&commands).contains(label)));
    assert_eq!(whole_reads(&commands), 0, "{commands:#?}");
}

/// A label's copy is not read for it, and would hold its conversation unread until then.
#[test]
fn a_flag_changed_elsewhere_reaches_a_labels_copy_at_once() {
    let (dove, client) = indexed();
    for read in [true, false] {
        dove.read_elsewhere(&letter(2).raw, read);
        client.sync_watched(false).unwrap();
        assert!(!opened(&dove.take_commands()).contains(&LABELS[0]));
        for label in LABELS {
            assert_eq!(seen(&client, label, 2), read, "{label}");
            assert!(!seen(&client, label, 1), "{label}: another message");
        }
    }
}

#[test]
fn new_mail_in_a_label_and_the_label_open_are_not_kept_waiting() {
    let (dove, client) = indexed();
    dove.receive("Travel", letter(11));
    client.sync_watched(false).unwrap();
    assert_eq!(opened(&dove.take_commands()), ["INBOX", "Travel", ALL]);
    let has = |uid| {
        client.state.lock().unwrap().folders["Travel"]
            .messages
            .contains_key(&uid)
    };
    assert!(has(11));

    *client.open.lock().unwrap() = Some((View::Label(0), Some(label_id("Invoices"))));
    dove.read_elsewhere(&letter(9).raw, true);
    client.sync_watched(false).unwrap();
    assert!(opened(&dove.take_commands()).contains(&"Invoices"));
}

/// Gmail's servers can answer that HIGHESTMODSEQ moved and not say what changed yet.
#[test]
fn a_change_left_out_of_an_answer_comes_with_a_later_one() {
    for moves_again in [true, false] {
        let (dove, client) = indexed();
        dove.rule("CHANGEDSINCE", usize::MAX, Does::Says(""));
        dove.read_elsewhere(&letter(4).raw, true);
        client.sync_watched(false).unwrap();
        assert!(!seen(&client, ALL, 4));
        dove.forget_rules();
        if moves_again {
            dove.read_elsewhere(&letter(9).raw, true);
        } else {
            // Nothing moves any more: asked once more all the same, when it has settled.
            time_goes_by(&client, GMAIL_SETTLES);
        }
        dove.take_commands();
        client.sync_watched(false).unwrap();
        assert!(seen(&client, ALL, 4), "moved again: {moves_again}");
        assert_eq!(whole_reads(&dove.take_commands()), 0);
    }
}

/// Once settled, a folder where nothing moves costs nothing again.
#[test]
fn a_settled_folder_is_not_asked_again() {
    let (dove, client) = indexed();
    dove.read_elsewhere(&letter(9).raw, true);
    client.sync_watched(false).unwrap();
    time_goes_by(&client, GMAIL_SETTLES);
    client.sync_watched(false).unwrap();
    client.sync_watched(false).unwrap();
    dove.take_commands();
    client.sync_watched(false).unwrap();
    let commands = dove.take_commands();
    assert!(
        !commands.iter().any(|c| c.contains("FETCH")),
        "{commands:#?}"
    );
}

#[test]
fn an_answer_is_asked_again_until_it_has_settled() {
    let mut known = Indexed {
        mod_seq: Some(100),
        ..Default::default()
    };
    let mut look = |at: u64, highest: u64| {
        let from = known.asked_from();
        known.settle(Some(highest), at);
        known.mod_seq = Some(highest);
        from
    };
    let settles = GMAIL_SETTLES.as_secs();
    assert_eq!(look(1_000, 110), Some(100));
    assert_eq!(look(1_030, 120), Some(100));
    // The look at 1,000 may have left something out until now.
    assert_eq!(look(1_000 + settles, 130), Some(100));
    assert_eq!(look(1_001 + settles, 130), Some(110));
    assert_eq!(look(1_030 + settles, 130), Some(110));
    // The server counts anew, lower.
    assert_eq!(look(1_400, 40), Some(120));
    assert_eq!(look(1_401, 45), Some(40));
    // However long after: asked from before the last answer.
    assert_eq!(look(90_000, 140), Some(40));
    assert_eq!(look(180_000, 150), Some(45));
    // Lower than the last HIGHESTMODSEQ, even when not below asked_from.
    assert_eq!(look(180_010, 145), Some(140));
    assert_eq!(look(180_020, 148), Some(145));
    assert_eq!(look(180_030, 145), Some(145));
    assert!(!known.settled(180_030 + settles));
}
