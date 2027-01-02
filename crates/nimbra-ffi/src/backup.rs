//! Settings › Backup: what is set up in Nimbra, exported to one file and imported from it
//! (`nimbra_core::backup`), the same file the Mac writes and reads. The app picks where it
//! goes and where it comes from (the system's file picker); the engine makes the bytes,
//! checks a file and puts it in place.
//!
//! The file never holds a sign-in (passwords and tokens stay in the Keychain), mail, or a
//! certificate trusted on one device. The user's notes on conversations are in it, as on the
//! Mac (their words, without the conversations' subjects). Accounts are kept
//! by their address, so a Mac's file brings its accounts here: those not here yet are added signed out, to sign in to.

use std::sync::Arc;

use nimbra_core::backup::{self, Backup, FilterPlan, FromStore, Plan};
use nimbra_core::filters;
use nimbra_core::notes::{self, Notes};
use nimbra_core::store::Store;

use crate::engine::{Engine, locked};
use crate::error::{NimbraError, Result};

/// The preferences a backup made here leaves out: the Mac's own (its theme, interface
/// size, language, sidebar, how long it keeps mail, updates, usage counts, its
/// keyboard's Space moving on to the next unread and composing in a window of its own),
/// which this app neither shows nor changes. A Mac that
/// imports the file keeps its own for them (a preference missing from a file leaves the
/// setting as it is).
const MAC_ONLY: &[&str] = &[
    "theme",
    "theme_colors",
    "custom_colors",
    "interface_zoom",
    "language",
    "collapsed",
    "sidebar_hidden",
    "sidebar_auto_hide",
    "sidebar_order",
    "keep_mail",
    "usage_counts",
    "auto_update",
    "notification_pictures",
    "space_next_unread",
    "compose_in_window",
];

/// The Mac's part of a backup for its notes (`Notes::for_backup`), which this app shares.
const NOTES: &str = "notes";
/// This app's part of a backup: preferences the Mac keeps with its list's look (`LIST`).
/// Kept apart from that, which a Mac reads as a whole: one written here would put its other
/// list settings back to their defaults.
const MOBILE: &str = "mobile";
/// The Mac's part for its list's look, whose preferences this app has are read from it.
const LIST: &str = "list";

/// The preferences in `MOBILE`, as the Mac names them in `LIST`: what a file has of them.
struct Look {
    deduplicate_mail: Option<bool>,
    group_by_sender: Option<bool>,
    note_color: Option<serde_json::Value>,
    hide_row_notes: Option<bool>,
}

impl Look {
    /// What a backup's app part has of them: one that is not as it should be, nothing.
    fn of(backup: &Backup) -> Self {
        let part = backup.app.get(MOBILE).or_else(|| backup.app.get(LIST));
        let read = |key: &str| part.and_then(|part| part.get(key));
        Look {
            deduplicate_mail: read("deduplicate_mail").and_then(serde_json::Value::as_bool),
            group_by_sender: read("group_by_sender").and_then(serde_json::Value::as_bool),
            note_color: read("note_color").cloned(),
            hide_row_notes: read("hide_row_notes").and_then(serde_json::Value::as_bool),
        }
    }

    fn apply(self, settings: &mut nimbra_core::settings::Settings) {
        if let Some(on) = self.deduplicate_mail {
            settings.deduplicate_mail = on;
        }
        if let Some(on) = self.group_by_sender {
            settings.group_by_sender = on;
        }
        if let Some(color) = self.note_color {
            let color = color.as_u64().and_then(|color| u32::try_from(color).ok());
            settings.note_color =
                color.and_then(|color| crate::notes::note_color(&crate::notes::hex(color)));
        }
        if let Some(hide) = self.hide_row_notes {
            settings.hide_row_notes = hide;
        }
    }
}

/// What importing a backup does (`Engine::review_settings_backup`), by the file's
/// addresses, to show before the user goes ahead.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct BackupReview {
    /// The file's accounts that are on this device: what is set up for them (name,
    /// nickname, colour, typed aliases, signatures, label colours) is replaced.
    pub accounts: Vec<String>,
    /// The file's accounts that are not here and are added, signed out, with what is set up
    /// for them: each needs signing in to (`Account` with that address, then the sign-in
    /// for its kind).
    pub added: Vec<String>,
    /// The file's accounts that are not here and that it cannot add (it has no connection
    /// for them, as a file from before connections were kept): add them, then import again.
    pub missing: Vec<String>,
    /// How many Spaces the file brings, replacing the device's ("Its 3 Spaces replace
    /// yours."); 0 when it has none, and the device's are left as they are.
    #[uniffi(default = 0)]
    pub spaces: u32,
    /// How many of the file's notes cannot be read (damaged, or another version's): they are
    /// left out, and everything else is imported.
    #[uniffi(default = 0)]
    pub unreadable_notes: u32,
    /// How many filters it adds to the accounts, after their own: the ones an account has
    /// already are not added again.
    #[uniffi(default = 0)]
    pub filters: u32,
    /// How many of those move mail to Trash: worth saying before the user goes ahead.
    #[uniffi(default = 0)]
    pub trash_filters: u32,
    /// How many of the file's filters are left out: not valid, more than an account keeps
    /// (200), or, after an import, those of an account whose store could not be written.
    #[uniffi(default = 0)]
    pub filters_left_out: u32,
    /// How many templates it adds after this device's own, which stay.
    #[uniffi(default = 0)]
    pub templates: u32,
    /// How many of the file's templates are left out: not valid, or more than are kept.
    #[uniffi(default = 0)]
    pub templates_left_out: u32,
}

impl BackupReview {
    fn of(plan: Plan, backup: &Backup) -> Self {
        let count = |of: fn(&FilterPlan) -> usize| {
            u32::try_from(plan.filters.iter().map(of).sum::<usize>()).unwrap_or(u32::MAX)
        };
        BackupReview {
            filters: count(|f| f.added),
            trash_filters: count(|f| f.trash),
            filters_left_out: count(|f| f.skipped),
            templates: u32::try_from(plan.templates.added).unwrap_or(u32::MAX),
            templates_left_out: u32::try_from(plan.templates.skipped).unwrap_or(u32::MAX),
            accounts: plan.accounts,
            added: plan.added,
            missing: plan.missing,
            spaces: crate::spaces::spaces_in(&backup.spaces),
            unreadable_notes: u32::try_from(notes_in(backup).1).unwrap_or(u32::MAX),
        }
    }
}

/// A backup's notes, and how many cannot be read.
fn notes_in(backup: &Backup) -> (Notes, usize) {
    let kept = backup.app.get(NOTES);
    kept.map_or_else(Default::default, Notes::in_backup)
}

/// The name a backup is offered under ("Nimbra Settings.json"), as on the Mac. Memory only.
#[uniffi::export]
pub fn settings_backup_file_name() -> String {
    backup::FILE_NAME.to_string()
}

impl Engine {
    /// An account's store, also one that is signed out. Disk and Keychain.
    fn store_of(&self, account_id: &str) -> Option<Arc<Store>> {
        let open = locked(&self.open).get(account_id).cloned();
        match open {
            Some(open) => Some(open.store.clone()),
            None => Store::open(account_id).ok().map(Arc::new),
        }
    }

    fn kept_filters(&self, account_id: &str) -> Vec<filters::Filter> {
        self.store_of(account_id)
            .map(|store| filters::list(&store))
            .unwrap_or_default()
    }
}

/// A file to import, read and checked: why it is not one, in words to show.
fn read(bytes: &[u8]) -> Result<Backup> {
    Backup::read(bytes).map_err(|why| NimbraError::invalid(why.to_string()))
}

#[uniffi::export]
impl Engine {
    /// The backup of what is set up here, as the file's bytes (JSON) for the app to write
    /// where the user picks (`settings_backup_file_name`): the preferences this app has,
    /// and for each account how it is reached (Gmail, its servers, its JMAP server: never
    /// its password or token), its name, nickname, colour, typed aliases, signatures and
    /// label colours, by its address. The Mac imports it, and keeps its own preferences
    /// for what this app does not set. The user's notes on conversations are in it, in plain
    /// text like the rest: the app says so where it offers the export. Each account's filters
    /// are in it too, and the tags kept on this device alone (`tags_only_here`). Disk and
    /// Keychain.
    pub fn export_settings(&self) -> Result<Vec<u8>> {
        // Not a file without them when they cannot be read: it would pass for all there is.
        self.load_notes()?;
        let settings = locked(&self.settings).clone();
        let accounts = settings.accounts.iter();
        let kept = notes::read(|notes| {
            notes.for_backup(accounts.map(|a| (a.id.as_str(), a.email.as_str())))
        })
        .unwrap_or_default();
        let look = serde_json::json!({
            "deduplicate_mail": settings.deduplicate_mail,
            "group_by_sender": settings.group_by_sender,
            "note_color": settings.note_color,
            "hide_row_notes": settings.hide_row_notes,
        });
        let mut app = std::collections::BTreeMap::new();
        app.insert(MOBILE.to_string(), look);
        if kept != Notes::default() {
            let kept = serde_json::to_value(kept).map_err(|e| NimbraError::Failed {
                message: e.to_string(),
            })?;
            app.insert(NOTES.to_string(), kept);
        }
        // Nor without an account's filters and tags.
        let mut kept_of = std::collections::HashMap::new();
        for account in &settings.accounts {
            let store = self
                .store_of(&account.id)
                .ok_or_else(|| NimbraError::Failed {
                    message: "An account's filters and tags could not be read.".into(),
                })?;
            kept_of.insert(account.id.clone(), FromStore::read(&store));
        }
        let bytes = backup::export_with(&settings, app, |id| {
            kept_of.get(id).cloned().unwrap_or_default()
        })?;
        let mut file: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| NimbraError::Failed {
                message: e.to_string(),
            })?;
        if let Some(preferences) = file
            .get_mut("preferences")
            .and_then(serde_json::Value::as_object_mut)
        {
            for key in MAC_ONLY {
                preferences.remove(*key);
            }
        }
        serde_json::to_vec_pretty(&file).map_err(|e| NimbraError::Failed {
            message: e.to_string(),
        })
    }

    /// Reads a backup file (this app's or a Mac's) and says what importing it would do,
    /// changing nothing: for a review step before `import_settings_backup`. A file that is
    /// not a backup, too large, damaged or made by a newer version is `invalid`, with
    /// words to show. Disk and Keychain (each account's filters).
    pub fn review_settings_backup(&self, bytes: Vec<u8>) -> Result<BackupReview> {
        let backup = read(&bytes)?;
        let settings = locked(&self.settings).clone();
        Ok(BackupReview::of(
            backup.plan_with(&settings, |id| self.kept_filters(id)),
            &backup,
        ))
    }

    /// Imports a backup file, as the Mac does: replaces the preferences it has and what is
    /// set up for each of its accounts that is here, and adds, signed out, those it has a
    /// connection for that are not (their sign-in is all that is left: `SignedOut` for each
    /// until then). Accounts here that the file does not have keep theirs. Every value is
    /// checked and held to what Settings allows; signatures are cleaned as typed ones are.
    /// Its notes on conversations are added to those here: where both have one, the newer
    /// stays. Its filters are added after each account's own, for mail that comes from now on,
    /// and its tags kept on the device alone to those each account has.
    /// What it did, as `review_settings_backup` said. Read `accounts` and
    /// `preferences` again after. Disk and Keychain.
    pub fn import_settings_backup(&self, bytes: Vec<u8>) -> Result<BackupReview> {
        let backup = read(&bytes)?;
        // One that cannot be read (`unreadable_notes`): the rest still count.
        let brought = Some(notes_in(&backup).0).filter(|notes| *notes != Notes::default());
        if brought.is_some() {
            // Before anything changes: notes that cannot be read must not be written over.
            self.load_notes()?;
        }
        let mut plan = Plan::default();
        let mut accounts: Vec<(String, String)> = Vec::new();
        self.change_settings(|settings| {
            plan = backup.apply(settings);
            Look::of(&backup).apply(settings);
            let here = settings.accounts.iter();
            accounts = here.map(|a| (a.id.clone(), a.email.clone())).collect();
            Ok(())
        })?;
        if let Some(brought) = brought {
            let accounts = accounts.iter().map(|(id, email)| (&id[..], &email[..]));
            notes::restore(brought.by_ids(accounts));
        }
        // After the settings, so an account it added gets its own before it is signed in to.
        let settings = locked(&self.settings).clone();
        plan.filters = backup.add_filters(&settings, |id| self.store_of(id));
        let failed = backup.add_tags(&settings, |id| self.store_of(id));
        if !failed.is_empty() {
            eprintln!(
                "nimbra: the tags of {} accounts were not added",
                failed.len()
            );
        }
        let open: Vec<_> = locked(&self.open).values().cloned().collect();
        for open in open {
            open.client.tags_restored();
        }
        // It may have changed how the accounts' inboxes are divided.
        self.tell_all_sorting();
        Ok(BackupReview::of(plan, &backup))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::{engine, engine_over, imap_account};
    use nimbra_core::settings::{AccountRef, Settings, ThemeChoice};
    use nimbra_core::{mail, servers};

    /// A Mac's backup: its own theme, an account with its servers set up, another with
    /// no connection, and none set as the default (the test engine is shared).
    fn mac_file(email: &str, without: &str) -> Vec<u8> {
        let mut mac = Settings {
            accounts: vec![
                AccountRef {
                    space: None,
                    shared_mailboxes: Vec::new(),
                    mailboxes: Default::default(),
                    default_from: String::new(),
                    id: "m1".into(),
                    email: email.into(),
                    name: "Mac Name".into(),
                    servers: Some(servers::Servers {
                        username: email.into(),
                        imap: servers::Server::new("imap.example.com", 993, servers::Security::Tls),
                        smtp: servers::Server::new("smtp.example.com", 465, servers::Security::Tls),
                    }),
                    oauth: None,
                    aliases: Vec::new(),
                    jmap: None,
                    own: Default::default(),
                    nickname: "Home".into(),
                    color: Some("#4a86e8".into()),
                },
                AccountRef {
                    space: None,
                    shared_mailboxes: Vec::new(),
                    mailboxes: Default::default(),
                    default_from: String::new(),
                    id: "m2".into(),
                    email: without.into(),
                    name: String::new(),
                    servers: None,
                    oauth: None,
                    aliases: Vec::new(),
                    jmap: None,
                    own: Default::default(),
                    nickname: String::new(),
                    color: None,
                },
            ],
            ..Settings::default()
        };
        mac.theme = ThemeChoice::Dark;
        mac.set_label_color("m1", "INBOX/Bills", Some("#fb4c2f"));
        let bytes = backup::export(&mac, Default::default()).unwrap();
        let mut file: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        // The shared engine's preferences and default account stay as they are.
        file.as_object_mut().unwrap().remove("preferences");
        for account in file["accounts"].as_array_mut().unwrap() {
            account["default"] = false.into();
        }
        file["accounts"][1]
            .as_object_mut()
            .unwrap()
            .remove("connection");
        serde_json::to_vec(&file).unwrap()
    }

    #[test]
    fn a_backup_never_holds_a_password_or_the_macs_own_preferences() {
        // An engine of its own: on the shared one, other tests add and remove accounts
        // between the export and its review.
        let id = mail::new_account_id().unwrap();
        let engine = engine_over(Settings {
            accounts: vec![imap_account(&id, "backed-up@example.com")],
            ..Settings::default()
        });
        servers::store_password(&id, "hunter2-not-in-the-file").unwrap();
        let bytes = engine.export_settings().unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("backed-up@example.com"));
        let file: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let preferences = file["preferences"].as_object().unwrap();
        assert!(preferences.contains_key("undo_send"));
        assert!(preferences.contains_key("attachments_above"));
        for key in MAC_ONLY {
            assert!(!preferences.contains_key(*key), "{key}");
        }
        // It reads back as a backup, and this device has every account in it.
        let review = engine.review_settings_backup(bytes).unwrap();
        assert_eq!(review.accounts, ["backed-up@example.com"]);
        assert!(review.added.is_empty() && review.missing.is_empty());
        assert_eq!(settings_backup_file_name(), "Nimbra Settings.json");
    }

    #[test]
    fn an_imported_account_asks_for_its_outgoing_servers_own_password() {
        let engine = engine();
        let email = format!("relay-{}@example.com", mail::random_hex(4).unwrap());
        let mut file: serde_json::Value =
            serde_json::from_slice(&mac_file(&email, "gone@example.com")).unwrap();
        file["accounts"][0]["connection"]["servers"]["smtp"]["username"] = "relay-user".into();
        engine
            .import_settings_backup(serde_json::to_vec(&file).unwrap())
            .unwrap();
        let account = engine.accounts().into_iter().find(|a| a.email == email);
        let account = account.unwrap();
        assert_eq!(account.smtp_username.as_deref(), Some("relay-user"));
        // Before either server is asked: these are not there, which would be said instead.
        for typed in [None, Some("  ".to_string())] {
            assert!(matches!(
                engine.update_imap_passwords(account.id.clone(), "mailbox".into(), typed),
                Err(NimbraError::Invalid { .. })
            ));
        }
        assert!(matches!(
            engine.update_imap_password(account.id.clone(), "mailbox".into()),
            Err(NimbraError::Invalid { .. })
        ));
        assert_eq!(servers::stored_password(&account.id).unwrap(), None);
        engine.remove_account(account.id).unwrap();
    }

    #[test]
    fn a_macs_backup_adds_its_accounts_signed_out_and_names_those_it_cannot() {
        let engine = engine();
        let email = format!("mac-{}@example.com", mail::random_hex(4).unwrap());
        let without = format!("gone-{}@example.com", mail::random_hex(4).unwrap());
        let file = mac_file(&email, &without);
        let review = engine.review_settings_backup(file.clone()).unwrap();
        assert_eq!(review.added, std::slice::from_ref(&email));
        assert_eq!(review.missing, std::slice::from_ref(&without));
        assert!(!engine.accounts().iter().any(|a| a.email == email));

        assert_eq!(engine.import_settings_backup(file.clone()).unwrap(), review);
        let added = engine
            .accounts()
            .into_iter()
            .find(|a| a.email == email)
            .unwrap();
        assert_eq!(added.kind, crate::AccountKind::Imap);
        assert_eq!(added.nickname, "Home");
        assert_eq!(added.color.as_deref(), Some("#4a86e8"));
        assert!(!engine.accounts().iter().any(|a| a.email == without));
        assert_eq!(
            locked(&engine.settings).label_color(&added.id, "INBOX/Bills"),
            Some("#fb4c2f")
        );
        // Signed out: its password is the user's to give.
        assert!(matches!(
            engine.labels(added.id.clone()),
            Err(NimbraError::SignedOut { .. })
        ));
        // Again: it is here now.
        let again = engine.review_settings_backup(file).unwrap();
        assert_eq!(again.accounts, [email]);
        engine.remove_account(added.id).unwrap();
    }

    #[test]
    fn a_file_that_is_not_a_backup_is_refused_with_words_to_show() {
        let engine = engine();
        for bytes in [
            b"not json".to_vec(),
            br#"{"kind":"something-else","format":1}"#.to_vec(),
            br#"{"kind":"nimbra-settings","format":99}"#.to_vec(),
        ] {
            match engine.review_settings_backup(bytes.clone()) {
                Err(NimbraError::Invalid { message }) => assert!(message.contains("backup")),
                other => panic!("{other:?}"),
            }
            assert!(engine.import_settings_backup(bytes).is_err());
        }
    }

    #[test]
    fn a_backup_brings_the_notes_and_this_apps_preferences_and_leaves_the_macs_list() {
        let _held = locked(&crate::engine::tests::PREFERENCES);
        let engine = engine();
        let (id, _) = crate::engine::tests::fake_account(&engine, "kept-notes@example.com");
        let set = |text: &str| {
            engine
                .set_note(id.clone(), "t".into(), text.into(), "Secret subject".into())
                .unwrap()
        };
        assert!(set("Ask the landlord"));
        let before = engine.preferences();
        engine
            .set_preferences(crate::Preferences {
                deduplicate_mail: true,
                group_by_sender: true,
                note_color: Some("#4a86e8".into()),
                hide_row_notes: true,
                ..before.clone()
            })
            .unwrap();
        let file = engine.export_settings().unwrap();
        let json: serde_json::Value = serde_json::from_slice(&file).unwrap();
        assert!(json["app"].get("list").is_none());
        assert_eq!(json["app"]["mobile"]["note_color"], 0x4a86e8);
        let kept = &json["app"]["notes"]["kept-notes@example.com"]["t"];
        assert_eq!(kept["text"], "Ask the landlord");
        assert!(!String::from_utf8(file.clone()).unwrap().contains("Secret"));

        assert!(set(""));
        engine.set_preferences(before.clone()).unwrap();
        // Only this test's account: the others come and go with the tests alongside.
        let mut json = json;
        let accounts = json["accounts"].as_array_mut().unwrap();
        accounts.retain(|a| a["email"] == "kept-notes@example.com");
        assert_eq!(accounts.len(), 1);
        accounts[0]["default"] = false.into();
        // One note that cannot be read never costs the others.
        json["app"]["notes"]["kept-notes@example.com"]["odd"] = 7.into();
        let file = serde_json::to_vec(&json).unwrap();
        let review = engine.review_settings_backup(file.clone()).unwrap();
        assert_eq!(review.unreadable_notes, 1);
        let imported = engine.import_settings_backup(file).unwrap();
        assert_eq!(imported.unreadable_notes, 1);
        let note = engine.note(id.clone(), "t".into()).unwrap().unwrap();
        assert_eq!(note.text, "Ask the landlord");
        let now = engine.preferences();
        assert!(now.deduplicate_mail && now.group_by_sender && now.hide_row_notes);
        assert_eq!(now.note_color.as_deref(), Some("#4a86e8"));
        engine.set_preferences(before).unwrap();
        engine.remove_account(id).unwrap();
    }

    #[test]
    fn the_macs_list_preferences_are_read_and_nonsense_is_left_out() {
        let look = |app: serde_json::Value| {
            let bytes =
                backup::export(&Settings::default(), serde_json::from_value(app).unwrap()).unwrap();
            let mut settings = Settings::default();
            Look::of(&Backup::read(&bytes).unwrap()).apply(&mut settings);
            (
                settings.deduplicate_mail,
                settings.group_by_sender,
                settings.note_color,
                settings.hide_row_notes,
            )
        };
        let mac = serde_json::json!({"list": {
            "deduplicate_mail": true, "group_by_sender": true, "note_color": 0x4a86e8,
            "hide_row_notes": true, "x": 1
        }});
        assert_eq!(look(mac), (true, true, Some(0x4a86e8), true));
        let odd = serde_json::json!({"mobile": {
            "deduplicate_mail": "yes", "group_by_sender": "yes", "note_color": 1, "hide_row_notes": 3
        }});
        assert_eq!(look(odd), (false, false, None, false));
        assert_eq!(
            look(serde_json::json!({"list": []})),
            (false, false, None, false)
        );
    }
}
