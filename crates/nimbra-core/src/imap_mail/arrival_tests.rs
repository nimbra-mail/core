//! New mail where flags are read one by one (no CONDSTORE, as on Exchange): it shows before
//! every flag of a large folder is read again, and those are read a part at a time. Against
//! the scripted server (`dove`).

use super::dove::{Dove, DoveRunning, Setup};
use super::exchange_tests::Mail;
use super::*;

/// More than are read in two parts (`FLAGS_AT_ONCE`).
const INBOX: u32 = 2300;

fn letter(uid: u32) -> Mail {
    Mail::new(
        uid,
        false,
        "bea@example.org",
        "ana@example.com",
        "Hello",
        "A few words, enough for the list to show without asking for more.",
    )
}

/// An inbox of `INBOX` messages, all indexed and their flags just read.
fn large_inbox(setup: Setup) -> (DoveRunning, Client) {
    let mail = (1..=INBOX).map(letter).collect();
    let dove = Dove::start(setup, vec![("INBOX", mail)]);
    let client = dove.client();
    client.sync_watched(true).unwrap();
    client
        .with(false, |connection| {
            let inbox = client.folder(connection, Role::Inbox)?.unwrap();
            let mut older = Older::default();
            while client.extend_folder_by(connection, &inbox, 250, &mut older)? {}
            client.sync_folder(connection, &inbox)
        })
        .unwrap();
    assert_eq!(indexed(&client).messages.len(), INBOX as usize);
    client.watch.listening(true);
    client.sync_watched(false).unwrap();
    dove.take_commands();
    (dove, client)
}

fn indexed(client: &Client) -> Indexed {
    client.state.lock().unwrap().folders["INBOX"].clone()
}

/// The flags asked for: how many messages each time.
fn flags_asked(commands: &[String]) -> Vec<usize> {
    let asked = commands.iter().filter_map(|command| {
        let set = command.strip_prefix("UID FETCH ")?;
        let (from, to) = set.strip_suffix(" (UID FLAGS)")?.split_once(':')?;
        let to = to.parse::<usize>().unwrap_or(INBOX as usize);
        Some(to + 1 - from.parse::<usize>().unwrap())
    });
    asked.collect()
}

impl DoveRunning {
    /// A message comes, and the server says so.
    fn comes(&self, client: &Client, uid: u32) {
        let mut folders = self.folders.lock().unwrap();
        folders.get_mut("INBOX").unwrap().push(letter(uid));
        client.watch.announce();
    }

    /// Read on a phone, and the server says so.
    fn read_elsewhere(&self, client: &Client, uid: u32) {
        let mut folders = self.folders.lock().unwrap();
        let mail = folders.get_mut("INBOX").unwrap();
        mail.iter_mut().find(|m| m.uid == uid).unwrap().seen = true;
        client.watch.announce();
    }
}

/// Every flag was last read a while ago.
fn a_while_later(client: &Client) {
    let mut state = client.state.lock().unwrap();
    state.folders.get_mut("INBOX").unwrap().flags_read = None;
}

#[test]
fn new_mail_shows_before_any_flag_is_read_again() {
    let (dove, client) = large_inbox(Setup::default());
    a_while_later(&client);
    let (_, from) = client.profile().unwrap();
    dove.take_commands();
    dove.comes(&client, INBOX + 1);
    let heard = client.watch.heard();
    let changes = client.history(&from).unwrap();
    assert_eq!(changes.new_unread_inbox.len(), 1);
    assert!(flags_asked(&dove.take_commands()).is_empty());
    // The next look follows at once, and reads them.
    assert!(client.watch.heard() > heard);
    let changes = client.history(&changes.latest).unwrap();
    assert!(changes.new_unread_inbox.is_empty());
    let asked = flags_asked(&dove.take_commands());
    assert_eq!(asked.iter().sum::<usize>(), INBOX as usize + 1, "{asked:?}");
    assert!(
        asked.iter().all(|asked| *asked <= FLAGS_AT_ONCE),
        "{asked:?}"
    );
    assert_eq!(asked[0], SWEEP_NEWEST);
}

#[test]
fn a_look_soon_after_reads_the_newest_flags_alone() {
    let (dove, client) = large_inbox(Setup::default());
    dove.read_elsewhere(&client, INBOX - 3);
    client.sync_watched(false).unwrap();
    assert_eq!(flags_asked(&dove.take_commands()), [SWEEP_NEWEST]);
    assert!(indexed(&client).messages[&(INBOX - 3)].seen);
}

#[test]
fn an_old_message_read_elsewhere_shows_at_the_next_full_read() {
    let (dove, client) = large_inbox(Setup::default());
    dove.read_elsewhere(&client, 7);
    client.sync_watched(false).unwrap();
    assert!(!indexed(&client).messages[&7].seen);
    a_while_later(&client);
    client.watch.announce();
    client.sync_watched(false).unwrap();
    assert!(indexed(&client).messages[&7].seen);
    assert_eq!(indexed(&client).flags_under, None);
}

#[test]
fn an_old_message_deleted_elsewhere_goes_at_the_next_look() {
    let (dove, client) = large_inbox(Setup::default());
    dove.folders
        .lock()
        .unwrap()
        .get_mut("INBOX")
        .unwrap()
        .retain(|m| m.uid != 7 && m.uid != INBOX - 3);
    client.watch.announce();
    client.sync_watched(false).unwrap();
    let known = indexed(&client);
    assert!(!known.messages.contains_key(&7));
    assert!(!known.messages.contains_key(&(INBOX - 3)));
    assert_eq!(known.messages.len(), INBOX as usize - 2);
}

#[test]
fn mail_that_comes_while_flags_are_read_goes_first_and_the_rest_goes_on() {
    let (dove, client) = large_inbox(Setup::default());
    a_while_later(&client);
    client.watch.announce();
    let (_, from) = client.profile().unwrap();
    dove.take_commands();
    // Held at the first part of the older flags.
    let older = format!("UID FETCH {}:{}", INBOX - 1199, INBOX - 200);
    let gate = dove.gate(&older);
    std::thread::scope(|scope| {
        let look = scope.spawn(|| client.sync_watched(false).unwrap());
        gate.wait_for(1);
        dove.comes(&client, INBOX + 1);
        gate.open();
        look.join().unwrap();
    });
    assert_eq!(flags_asked(&dove.take_commands()), [200, 1000]);
    let changes = client.history(&from).unwrap();
    assert_eq!(changes.new_unread_inbox.len(), 1);
    assert!(flags_asked(&dove.take_commands()).is_empty());
    // What was read is not read again.
    client.sync_watched(false).unwrap();
    let asked = flags_asked(&dove.take_commands());
    assert_eq!(asked, [200, 1000, INBOX as usize - 2200]);
    assert_eq!(indexed(&client).flags_under, None);
}

#[test]
fn with_condstore_a_look_takes_new_mail_and_changed_flags_at_once() {
    let setup = Setup {
        condstore: true,
        ..Default::default()
    };
    let (dove, client) = large_inbox(setup);
    dove.set_keyword("INBOX", 7, "Later", true);
    dove.comes(&client, INBOX + 1);
    client.sync_watched(false).unwrap();
    let known = indexed(&client);
    assert!(known.messages.contains_key(&(INBOX + 1)));
    assert_eq!(known.messages[&7].keywords, ["later"]);
    assert_eq!(known.flags_under, None);
}

#[test]
fn without_idle_new_mail_wakes_the_follow_up_wait_once() {
    let (dove, client) = large_inbox(Setup::default());
    assert_eq!(client.watch.state.lock().unwrap().can_idle, Some(false));
    assert!(!client.wait_for_change(Duration::from_secs(5)));
    dove.folders
        .lock()
        .unwrap()
        .get_mut("INBOX")
        .unwrap()
        .push(letter(INBOX + 1));
    client.watch.listening(false);
    client.sync_watched(false).unwrap();
    assert!(flags_asked(&dove.take_commands()).is_empty());
    assert_eq!(indexed(&client).synced, None);
    assert!(client.wait_for_change(Duration::from_secs(5)));
    assert!(!client.wait_for_change(Duration::from_secs(5)));
}

#[test]
fn deletion_outside_an_older_flags_batch_is_detected() {
    let (dove, client) = large_inbox(Setup::default());
    a_while_later(&client);
    client
        .with(false, |connection| {
            let inbox = client.folder(connection, Role::Inbox)?.unwrap();
            client.sync_folder_reaching(connection, &inbox, false, Reach::Newest)
        })
        .unwrap();
    assert_eq!(
        indexed(&client).flags_under,
        Some(INBOX - SWEEP_NEWEST as u32 + 1)
    );
    dove.folders
        .lock()
        .unwrap()
        .get_mut("INBOX")
        .unwrap()
        .retain(|m| m.uid != 7 && m.uid != INBOX - 3);
    client
        .with(false, |connection| {
            let inbox = client.folder(connection, Role::Inbox)?.unwrap();
            client.sync_folder_reaching(connection, &inbox, false, Reach::Older)
        })
        .unwrap();
    let known = indexed(&client);
    assert!(!known.messages.contains_key(&7));
    assert!(!known.messages.contains_key(&(INBOX - 3)));
    assert_eq!(known.messages.len(), INBOX as usize - 2);
    assert_eq!(known.exists, Some(INBOX - 2));
}
