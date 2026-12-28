//! `Engine`: the user's private notes on conversations (`nimbra_core::notes`), one for each,
//! kept encrypted on this device and never sent to the mail server. They are in a settings
//! backup, as the Mac's are, and a search finds conversations by them (`Engine::search`).

use nimbra_core::mail::Summary;
use nimbra_core::notes::{self, Asks, Note};

use crate::engine::{Engine, Open, locked};
use crate::error::{NimbraError, Result};

/// The note on a conversation.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ConversationNote {
    /// The conversation (or the message listed on its own) it is on: its row's `id`.
    pub thread_id: String,
    pub text: String,
    /// The conversation's subject when the note was written, to list the notes by; empty for
    /// one from a backup.
    pub subject: String,
    /// When it was last written, ms since 1970.
    pub updated_ms: i64,
}

impl ConversationNote {
    fn of(thread_id: &str, note: &Note) -> Self {
        ConversationNote {
            thread_id: thread_id.to_string(),
            text: note.text.clone(),
            subject: note.subject.clone(),
            updated_ms: note.at_ms,
        }
    }
}

/// A link in a note (`note_links`). `start` and `end` are UTF-8 byte offsets into its text.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct NoteLink {
    pub start: u32,
    pub end: u32,
    /// Where it goes: http, https, mailto or a link to an email, as `TextSpan::link`.
    pub link: String,
}

/// The longest note kept, in characters: what is past it is cut. Memory only.
#[uniffi::export]
pub fn note_max_chars() -> u32 {
    notes::MOST_CHARS as u32
}

/// The colour notes have until another is chosen (`Preferences::note_color`), as `#rrggbb`:
/// the yellow of `color_palette()`. Memory only.
#[uniffi::export]
pub fn note_default_color() -> String {
    hex(notes::YELLOW)
}

/// A note on one line, as a list row shows it: its lines run on with a dot between them.
/// Memory only.
#[uniffi::export]
pub fn note_line(text: String) -> String {
    notes::one_line(&text)
}

/// The links in a note, in order: web and email addresses, found as in plain-text mail.
/// Memory only.
#[uniffi::export]
pub fn note_links(text: String) -> Vec<NoteLink> {
    let offset = |at: usize| u32::try_from(at).unwrap_or(u32::MAX);
    notes::links(&text)
        .into_iter()
        .map(|(range, link)| NoteLink {
            start: offset(range.start),
            end: offset(range.end),
            link,
        })
        .collect()
}

/// `0xrrggbb` as `#rrggbb`.
pub(crate) fn hex(color: u32) -> String {
    format!("#{:06x}", color & 0xff_ffff)
}

/// `#rrggbb` as `0xrrggbb`, when it is one of the labels' colours.
pub(crate) fn note_color(color: &str) -> Option<u32> {
    let color = nimbra_core::label_colors::normalize(color)?;
    let known = &nimbra_core::label_colors::PALETTE;
    let color = known.iter().find(|(_, hex)| *hex == color)?.1;
    u32::from_str_radix(color.trim_start_matches('#'), 16).ok()
}

/// The conversations of `account_id` a search finds by their notes: `Asks::Only` (has:note)
/// says it took the whole search, else what to add to the server's first page.
pub(crate) enum ByNotes {
    Only(Vec<Summary>),
    Also(Vec<Summary>),
}

/// What the notes answer of a search, on its first page (`page` `None`): a has:note search
/// is theirs alone, and any later page of it is empty. Notes that cannot be read leave a
/// plain search as the server answers it. Network, only when a note matches.
pub(crate) fn found(
    engine: &Engine,
    open: &Open,
    account_id: &str,
    query: &str,
    page: Option<&str>,
) -> Result<ByNotes> {
    let asks = Asks::of(query);
    let only = matches!(asks, Asks::Only(_));
    if page.is_some() || asks == Asks::Nothing {
        return Ok(if only {
            ByNotes::Only(Vec::new())
        } else {
            ByNotes::Also(Vec::new())
        });
    }
    let find = || -> Result<Vec<Summary>> {
        engine.load_notes()?;
        notes::follow(&*open.client, account_id);
        Ok(notes::find(&*open.client, account_id, &asks)?)
    };
    if only {
        return Ok(ByNotes::Only(find()?));
    }
    Ok(ByNotes::Also(find().unwrap_or_default()))
}

/// Lets go of a removed account's notes. When they cannot be read now, they go once they are
/// (`Engine::load_notes`). Disk and Keychain.
pub(crate) fn forget_account(engine: &Engine, account_id: &str) {
    if engine.load_notes().is_err() {
        eprintln!("nimbra: could not read the notes to forget a removed account's");
    }
    notes::forget_account(account_id);
}

impl Engine {
    /// Reads the notes, once, and lets go of those of accounts removed while they could not
    /// be read. Disk and Keychain the first time.
    pub(crate) fn load_notes(&self) -> Result<()> {
        notes::load_for(self.accounts_here().as_ref())?;
        Ok(())
    }

    /// Every account's id, those turned off too; `None` when the settings were not read as
    /// the engine opened, which says nothing of who was here. Memory only.
    fn accounts_here(&self) -> Option<std::collections::HashSet<String>> {
        let settings = locked(&self.settings);
        let ids = settings.accounts.iter().map(|account| account.id.clone());
        self.settings_read.then(|| ids.collect())
    }
}

#[uniffi::export]
impl Engine {
    /// The note on a conversation, if it has one (`thread_id`: its row's `id`). Disk and
    /// Keychain the first time notes are asked for, then memory only. Notes that cannot be
    /// read (the Keychain is locked) are an error, never "no note".
    pub fn note(&self, account_id: String, thread_id: String) -> Result<Option<ConversationNote>> {
        self.load_notes()?;
        Ok(notes::get(&account_id, &thread_id).map(|note| ConversationNote::of(&thread_id, &note)))
    }

    /// Every note of an account, newest first: for its rows, and to list them. Disk and
    /// Keychain the first time, then memory only, as `note`.
    pub fn notes(&self, account_id: String) -> Result<Vec<ConversationNote>> {
        self.search_notes(account_id, String::new())
    }

    /// The account's notes whose text or subject has every word of `query` (any case),
    /// newest first; all of them for a blank one. Disk and Keychain the first time, then
    /// memory only, as `note`.
    pub fn search_notes(&self, account_id: String, query: String) -> Result<Vec<ConversationNote>> {
        self.load_notes()?;
        Ok(notes::search(&account_id, &query)
            .iter()
            .map(|(thread, note)| ConversationNote::of(thread, note))
            .collect())
    }

    /// Writes the note on a conversation (one for each: it takes the place of the one
    /// there), or removes it when `text` is blank. `subject` is the conversation's, to list
    /// the note by. Trimmed, and cut at `note_max_chars`. Whether it changed. Kept encrypted
    /// on this device only, by account and thread: nobody else sees it. Written in the
    /// background: `flush` when the app leaves the foreground, as for everything else. Disk
    /// (Keychain the first time).
    pub fn set_note(
        &self,
        account_id: String,
        thread_id: String,
        text: String,
        subject: String,
    ) -> Result<bool> {
        let here = |a: &nimbra_core::settings::AccountRef| a.id == account_id;
        if !locked(&self.settings).accounts.iter().any(here) {
            return Err(NimbraError::invalid("There is no such account."));
        }
        if thread_id.is_empty() {
            return Err(NimbraError::invalid("There is no such conversation."));
        }
        self.load_notes()?;
        Ok(notes::set(&account_id, &thread_id, &text, subject.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::{engine, fake_account};
    use nimbra_core::testing::Fake;

    #[test]
    fn a_note_is_kept_found_by_searches_and_gone_with_its_account() {
        let engine = engine();
        let (id, fake) = fake_account(&engine, "notes@example.com");
        fake.add(Fake::thread("n1", &["INBOX"], 5));
        fake.add(Fake::thread("n2", &["INBOX"], 6));
        let set = |thread: &str, text: &str| {
            engine
                .set_note(id.clone(), thread.into(), text.into(), "Subject".into())
                .unwrap()
        };
        assert!(set("n1", " Ask the landlord\n"));
        assert!(!set("n1", "Ask the landlord"), "the same note");
        let note = engine.note(id.clone(), "n1".into()).unwrap().unwrap();
        assert_eq!(
            (note.text.as_str(), note.subject.as_str()),
            ("Ask the landlord", "Subject")
        );
        assert_eq!(engine.notes(id.clone()).unwrap(), [note]);

        let search = |query: &str, page: Option<String>| -> Vec<String> {
            let found = engine.search(id.clone(), query.into(), page, 50).unwrap();
            found.threads.into_iter().map(|row| row.id).collect()
        };
        assert_eq!(search("has:note", None), ["n1"]);
        assert!(search("has:note", Some("50".into())).is_empty());
        assert!(search("has:note roof", None).is_empty());
        // Besides what the server finds ("Subject n2").
        assert_eq!(search("landlord", None), ["n1"]);
        assert_eq!(search("n2", None), ["n2"]);

        assert!(set("n1", "  "));
        assert_eq!(engine.note(id.clone(), "n1".into()).unwrap(), None);
        assert!(set("n2", "Gone with the account"));
        engine.remove_account(id.clone()).unwrap();
        assert!(engine.notes(id.clone()).unwrap().is_empty());
        assert!(
            engine
                .set_note(id, "n1".into(), "x".into(), String::new())
                .is_err(),
            "no note for an account that is not here"
        );
    }

    #[test]
    fn an_account_turned_off_is_here_and_unread_settings_say_nothing() {
        use crate::engine::tests::{engine_over, imap_account};
        let mut settings = nimbra_core::settings::Settings {
            accounts: vec![
                imap_account("n1", "on@example.com"),
                imap_account("n2", "off@example.com"),
            ],
            ..Default::default()
        };
        settings.off_accounts.insert("n2".into());
        let mut engine = engine_over(settings);
        assert!(engine.accounts()[1].off);
        engine.settings_read = true;
        let here = ["n1", "n2"].map(String::from).into();
        assert_eq!(engine.accounts_here(), Some(here));
        engine.settings_read = false;
        assert_eq!(engine.accounts_here(), None);
    }

    #[test]
    fn a_notes_colour_is_one_of_the_labels() {
        assert_eq!(note_color(&note_default_color()), Some(notes::YELLOW));
        assert_eq!(note_color("#123456"), None);
        assert_eq!(note_color("yellow"), None);
    }

    #[test]
    fn a_notes_links_and_line_are_the_macs() {
        let text = "é https://x.example/a\nsam@acme.com";
        let links = note_links(text.into());
        assert_eq!((links[0].start, links[0].end), (3, 22));
        assert_eq!(links[1].link, "mailto:sam@acme.com");
        assert_eq!(note_line(" a\n\nb ".into()), "a · b");
    }
}
