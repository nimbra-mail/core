//! A backup of what someone set up in Nimbra, in one JSON file they keep: to bring it back
//! on this device or another (Settings › General › Backup).
//!
//! It holds the preferences, and for each account what is set up for it (its name, the
//! addresses typed for it, its signatures, its label colours and the order of its labels),
//! kept by the account's address: account ids are made on each device, so another device
//! knows the same account by another id. It never holds a sign-in (those stay in the
//! keychain), mail, or what belongs to one device (window and column sizes, recent
//! searches, the version that ran last). What only one app keeps (the Mac app's shortcuts,
//! say) goes in `app`, as that app wrote it, for that app to read and check.
//!
//! A file to import is not trusted: it is read only up to a size, every value is checked
//! and held to what Settings itself allows, signatures are cleaned as typed ones are, and
//! anything unknown is passed over. Importing replaces the preferences, and what is set up
//! for each account in the file that is on this device. Accounts in the file that are not
//! here are named (`Plan::missing`): add them, then import again.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use anyhow::Result;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

use crate::settings::{
    AliasSource, AvatarSourceSetting, BadgeCount, MarkRead, NotifyAbout, SIGNATURES_PER_ACCOUNT,
    Settings, Signature, TextSize, ThemeChoice, ThemeColors, ZOOM_STEPS,
};

/// What the file says it is, so another JSON file is never taken for one.
pub const KIND: &str = "nimbra-settings";
/// The file's format. A file in a newer one is refused (`BackupError::Newer`): it may mean
/// something this version would get wrong.
pub const FORMAT: u32 = 1;
/// The largest file read: twenty signatures for each of a few dozen accounts fit well.
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
/// The name a backup is offered under.
pub const FILE_NAME: &str = "Nimbra Settings.json";

/// Accounts read from a file; any more are passed over.
const MAX_ACCOUNTS: usize = 100;
/// Typed addresses read for an account.
const MAX_ALIASES: usize = 100;
/// Label colours, or labels in a sidebar order, read for an account.
const MAX_LABELS: usize = 2000;
/// Names in one list (folded sections, hidden mailboxes, an order).
const MAX_LIST: usize = 500;
/// The longest name or id kept from a list, in characters.
const MAX_NAME: usize = 512;
/// The sidebar sections whose order belongs to no one account.
const SHARED_ORDERS: [&str; 3] = ["split", "mailbox", "labels:every"];

/// Why a file could not be imported. Its text is shown as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupError {
    TooLarge,
    NotABackup,
    /// Made by a newer version, in a format this one does not know.
    Newer,
    /// It says it is a backup, but it could not be read.
    Damaged,
}

impl fmt::Display for BackupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            BackupError::TooLarge => "This file is too large to be a Nimbra settings backup.",
            BackupError::NotABackup => "This file is not a Nimbra settings backup.",
            BackupError::Newer => {
                "This backup was made by a newer version of Nimbra. Update Nimbra, then import \
                 it again."
            }
            BackupError::Damaged => "This backup could not be read. It may be damaged.",
        })
    }
}

impl std::error::Error for BackupError {}

/// A backup, as the file has it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Backup {
    kind: String,
    format: u32,
    #[serde(default)]
    pub preferences: Preferences,
    #[serde(default)]
    pub accounts: Vec<AccountBackup>,
    /// What only one app keeps, by name, as that app wrote it: the app reads and checks it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub app: BTreeMap<String, serde_json::Value>,
}

/// What is set up for one account.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountBackup {
    /// Its address: how the account is found again.
    pub email: String,
    /// The name its mail goes out with (`AccountRef::name`).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// What it is called where accounts are listed (`AccountRef::nickname`).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub nickname: String,
    /// Its colour (`AccountRef::color`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// The default account.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    /// The addresses typed for it in Settings (those a server lists come back from it).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<AliasBackup>,
    /// Its signatures, shared ones too. Their ids hold only within the file.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<SignatureBackup>,
    /// Its default signature: an id in the file (its own or a shared one), or "" for none.
    /// `None`: never chosen, so its first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_signature: Option<String>,
    /// The signature each address it sends from starts with, when it is not the default:
    /// an id in the file, or "" for none.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub alias_signatures: BTreeMap<String, String>,
    /// Colours picked for its labels, by label id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub label_colors: BTreeMap<String, String>,
    /// Its labels in the order they were dragged to in the sidebar.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sidebar_labels: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AliasBackup {
    pub address: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SignatureBackup {
    pub id: String,
    pub name: String,
    pub html: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
}

/// Reads a value, or `None` when it is missing or not understood (a choice from a newer
/// version, say), which leaves the setting as it is.
fn lenient<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// The preferences a backup carries, each copied as it is to and from `Settings`; checked
/// after (`Preferences::put`).
macro_rules! preferences {
    ($($field:ident: $ty:ty),* $(,)?) => {
        /// The preferences that belong to no one account. A value missing from the file, or
        /// not understood, leaves the setting as it is.
        #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
        #[serde(default)]
        pub struct Preferences {
            $(
                #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
                pub $field: Option<$ty>,
            )*
            /// The order of the sidebar sections that are no one account's (`SHARED_ORDERS`).
            #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
            pub sidebar_order: Option<BTreeMap<String, Vec<String>>>,
        }

        impl Preferences {
            fn of(settings: &Settings) -> Self {
                let sidebar_order = SHARED_ORDERS
                    .iter()
                    .filter_map(|key| {
                        settings.sidebar_order.get(*key).map(|order| (key.to_string(), order.clone()))
                    })
                    .collect();
                Self {
                    $($field: Some(settings.$field.clone()),)*
                    sidebar_order: Some(sidebar_order),
                }
            }

            fn copy(&self, settings: &mut Settings) {
                $(if let Some(value) = &self.$field {
                    settings.$field = value.clone();
                })*
            }
        }
    };
}

preferences! {
    notifications: bool,
    notify_about: NotifyAbout,
    notify_sound: bool,
    notification_pictures: bool,
    dock_badge: bool,
    badge_count: BadgeCount,
    original_view: bool,
    load_images: bool,
    dark_emails: bool,
    theme: ThemeChoice,
    theme_colors: ThemeColors,
    interface_zoom: u16,
    language: Option<String>,
    reader_text: TextSize,
    newest_first: bool,
    subject_own_line: bool,
    collapsed: Vec<String>,
    sidebar_hidden: Vec<String>,
    sidebar_auto_hide: bool,
    mark_read: MarkRead,
    check_every: u32,
    undo_send: u32,
    quote_replies: bool,
    done_after_answer: bool,
    keep_mail: crate::mailstore::Window,
    avatar_sources: Vec<AvatarSourceSetting>,
    secure_dns: bool,
    usage_counts: bool,
    auto_update: bool,
}

impl Preferences {
    /// Puts these preferences in `settings`, each held to what Settings offers.
    fn put(&self, settings: &mut Settings) {
        self.copy(settings);
        settings.check_every = settings.check_every.clamp(10, 3600);
        settings.undo_send = settings.undo_send.min(30);
        settings.interface_zoom = ZOOM_STEPS
            .into_iter()
            .min_by_key(|step| step.abs_diff(settings.interface_zoom))
            .unwrap_or(100);
        settings.avatar_sources = crate::avatars::normalize(&settings.avatar_sources);
        // A locale id ("de", "pt-BR"), or the system's: never anything else from a file.
        settings.language = settings.language.take().filter(|id| {
            (2..=16).contains(&id.len())
                && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
        settings.collapsed = names(&settings.collapsed, MAX_LIST);
        settings.sidebar_hidden = names(&settings.sidebar_hidden, MAX_LIST);
        if let Some(orders) = &self.sidebar_order {
            for key in SHARED_ORDERS {
                set_order(settings, key, orders.get(key).map(Vec::as_slice));
            }
        }
    }
}

/// A list of names as kept: none empty, too long or with control characters, each once,
/// at most `max`.
fn names(list: &[String], max: usize) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for name in list {
        let fits = !name.is_empty()
            && name.chars().count() <= MAX_NAME
            && !name.chars().any(char::is_control);
        if fits && !kept.contains(name) {
            kept.push(name.clone());
            if kept.len() == max {
                break;
            }
        }
    }
    kept
}

/// Sets a sidebar section's order (`None` or empty: as it comes).
fn set_order(settings: &mut Settings, key: &str, order: Option<&[String]>) {
    match order.map(|order| names(order, MAX_LABELS)) {
        Some(order) if !order.is_empty() => {
            settings.sidebar_order.insert(key.to_string(), order);
        }
        _ => {
            settings.sidebar_order.remove(key);
        }
    }
}

fn labels_key(account: &str) -> String {
    format!("labels:{account}")
}

/// What an import does: which of the file's accounts are on this device and which are not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// The file's accounts that are here, as the file writes them: what is set up for them
    /// is replaced.
    pub accounts: Vec<String>,
    /// The file's accounts that are not here: nothing of theirs comes back until they are
    /// added and the file is imported again (shared signatures go to another account).
    pub missing: Vec<String>,
}

/// The file's bytes for `settings`, with `app` (what only the app keeps, by name).
pub fn export(settings: &Settings, app: BTreeMap<String, serde_json::Value>) -> Result<Vec<u8>> {
    let default = settings.default_account();
    let first = settings.accounts.first().map(|a| a.id.as_str());
    let accounts = settings
        .accounts
        .iter()
        .map(|account| {
            let id = account.id.as_str();
            // A shared signature whose account was removed is every account's still: it
            // goes with the first.
            let owns = |signature: &Signature| {
                signature.account == id
                    || (signature.shared
                        && Some(id) == first
                        && !settings.accounts.iter().any(|a| a.id == signature.account))
            };
            AccountBackup {
                email: account.email.clone(),
                name: account.name.clone(),
                nickname: account.nickname.clone(),
                color: account.color.clone(),
                default: Some(id) == default,
                aliases: account
                    .aliases
                    .iter()
                    .filter(|alias| alias.source == AliasSource::Typed)
                    .map(|alias| AliasBackup {
                        address: alias.address.clone(),
                        name: alias.name.clone(),
                    })
                    .collect(),
                signatures: settings
                    .signatures
                    .iter()
                    .filter(|signature| owns(signature))
                    .map(|signature| SignatureBackup {
                        id: signature.id.clone(),
                        name: signature.name.clone(),
                        html: signature.html.clone(),
                        shared: signature.shared,
                    })
                    .collect(),
                default_signature: settings.default_signature.get(id).cloned(),
                alias_signatures: settings
                    .alias_signature
                    .get(id)
                    .map(|chosen| chosen.iter().map(|(a, s)| (a.clone(), s.clone())).collect())
                    .unwrap_or_default(),
                label_colors: settings
                    .label_colors
                    .get(id)
                    .map(|colors| colors.iter().map(|(l, c)| (l.clone(), c.clone())).collect())
                    .unwrap_or_default(),
                sidebar_labels: settings
                    .sidebar_order
                    .get(&labels_key(id))
                    .cloned()
                    .unwrap_or_default(),
            }
        })
        .collect();
    let backup = Backup {
        kind: KIND.into(),
        format: FORMAT,
        preferences: Preferences::of(settings),
        accounts,
        app,
    };
    Ok(serde_json::to_vec_pretty(&backup)?)
}

/// What a file says it is, read before the rest.
#[derive(Deserialize)]
struct Header {
    kind: Option<String>,
    format: Option<u32>,
}

impl Backup {
    /// The backup in a file's bytes, or why it is not one this version can import.
    pub fn read(bytes: &[u8]) -> Result<Backup, BackupError> {
        if bytes.len() > MAX_BYTES {
            return Err(BackupError::TooLarge);
        }
        let header: Header = serde_json::from_slice(bytes).map_err(|_| BackupError::NotABackup)?;
        if header.kind.as_deref() != Some(KIND) {
            return Err(BackupError::NotABackup);
        }
        match header.format {
            Some(format) if format > FORMAT => return Err(BackupError::Newer),
            Some(_) => {}
            None => return Err(BackupError::Damaged),
        }
        let mut backup: Backup = serde_json::from_slice(bytes).map_err(|_| BackupError::Damaged)?;
        // Each address once: a file edited by hand could list one twice.
        let mut seen = std::collections::HashSet::new();
        backup.accounts.retain(|a| {
            let email = a.email.trim();
            crate::mail::is_address(email) && seen.insert(email.to_lowercase())
        });
        backup.accounts.truncate(MAX_ACCOUNTS);
        Ok(backup)
    }

    /// The account on this device with the file account's address, any case.
    fn local<'a>(settings: &'a Settings, account: &AccountBackup) -> Option<&'a str> {
        let email = account.email.trim();
        settings
            .accounts
            .iter()
            .find(|a| a.email.trim().eq_ignore_ascii_case(email))
            .map(|a| a.id.as_str())
    }

    /// What `apply` would do to `settings`.
    pub fn plan(&self, settings: &Settings) -> Plan {
        let mut plan = Plan::default();
        for account in &self.accounts {
            let email = account.email.trim().to_string();
            if Self::local(settings, account).is_some() {
                plan.accounts.push(email);
            } else {
                plan.missing.push(email);
            }
        }
        plan
    }

    /// Replaces the preferences in `settings`, and what is set up for each of the file's
    /// accounts that is here. Accounts here that the file does not have keep theirs.
    pub fn apply(&self, settings: &mut Settings) -> Plan {
        let plan = self.plan(settings);
        self.preferences.put(settings);
        let matched: Vec<(&AccountBackup, String)> = self
            .accounts
            .iter()
            .filter_map(|a| Self::local(settings, a).map(|id| (a, id.to_string())))
            .collect();
        // Shared signatures of accounts not here are every account's: they go to one that is.
        let heir = matched
            .first()
            .map(|(_, id)| id.clone())
            .or_else(|| settings.default_account().map(str::to_string));

        // What was set up for the accounts here goes first, so nothing is doubled.
        for (_, id) in &matched {
            let theirs: Vec<String> = settings
                .signatures
                .iter()
                .filter(|s| s.account == *id)
                .map(|s| s.id.clone())
                .collect();
            for signature in theirs {
                settings.delete_signature(&signature);
            }
            settings.default_signature.remove(id);
            settings.alias_signature.remove(id);
            settings.forget_label_colors(id);
        }

        // Signatures, under new ids: `ids` turns the file's into them.
        let mut ids: HashMap<&str, String> = HashMap::new();
        for account in &self.accounts {
            let owner = match Self::local(settings, account) {
                Some(id) => Some(id.to_string()),
                None => heir.clone(),
            };
            let Some(owner) = owner else {
                continue;
            };
            let here = Self::local(settings, account).is_some();
            let mut added = 0;
            for signature in &account.signatures {
                if (!here && !signature.shared)
                    || added == SIGNATURES_PER_ACCOUNT
                    || ids.contains_key(signature.id.as_str())
                {
                    continue;
                }
                let id = settings.new_signature_id();
                settings.signatures.push(Signature {
                    id: id.clone(),
                    account: owner.clone(),
                    name: crate::signature::clean_name(&signature.name),
                    html: crate::signature::clean(&signature.html),
                    shared: signature.shared,
                });
                ids.insert(signature.id.as_str(), id);
                added += 1;
            }
        }

        for (account, id) in &matched {
            if let Some(local) = settings.accounts.iter_mut().find(|a| a.id == *id) {
                local.set_name(&account.name);
                local.set_nickname(&account.nickname);
                local.set_color(account.color.as_deref());
                local.aliases.retain(|a| a.source != AliasSource::Typed);
                for alias in account.aliases.iter().take(MAX_ALIASES) {
                    // One that is not an address, or is there already, is passed over.
                    let _ = local.add_alias(&alias.address, &alias.name);
                }
            }
            match account.default_signature.as_deref() {
                Some("") => settings.set_default_signature(id, None),
                Some(chosen) => {
                    if let Some(new) = ids.get(chosen) {
                        settings.set_default_signature(id, Some(new));
                    }
                }
                None => {}
            }
            for (address, chosen) in account.alias_signatures.iter().take(MAX_ALIASES) {
                if !crate::mail::is_address(address.trim()) {
                    continue;
                }
                match chosen.as_str() {
                    "" => settings.set_alias_signature(id, address, Some(None)),
                    chosen => {
                        if let Some(new) = ids.get(chosen) {
                            settings.set_alias_signature(id, address, Some(Some(new)));
                        }
                    }
                }
            }
            for (label, color) in account.label_colors.iter().take(MAX_LABELS) {
                if !names(std::slice::from_ref(label), 1).is_empty() {
                    settings.set_label_color(id, label, Some(color));
                }
            }
            set_order(settings, &labels_key(id), Some(&account.sidebar_labels));
            if account.default {
                settings.default_account = Some(id.clone());
            }
        }
        plan
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{AccountRef, Alias};

    fn account(id: &str, email: &str) -> AccountRef {
        AccountRef {
            nickname: String::new(),
            color: None,
            id: id.into(),
            email: email.into(),
            name: String::new(),
            servers: None,
            oauth: None,
            aliases: Vec::new(),
            jmap: None,
            own: Default::default(),
        }
    }

    /// Settings with two accounts, each set up a little.
    fn set_up() -> Settings {
        let mut settings = Settings {
            accounts: vec![
                account("", "ana@example.com"),
                account("b1", "bo@example.com"),
            ],
            ..Settings::default()
        };
        settings.theme = ThemeChoice::Dark;
        settings.theme_colors = ThemeColors::Nord;
        settings.check_every = 300;
        settings.recent_searches = vec!["invoice".into()];
        settings.sidebar_width = 300.;
        settings.accounts[0].set_name("Ana Ruiz");
        settings.accounts[0]
            .add_alias("ana@work.example", "Ana at work")
            .unwrap();
        settings.accounts[0].aliases.push(Alias {
            address: "ana@gmail.example".into(),
            source: AliasSource::Gmail,
            ..Alias::default()
        });
        let own = settings.add_signature("").unwrap();
        settings.signatures.last_mut().unwrap().html = "<p>Ana</p>".into();
        let shared = settings.add_signature("").unwrap();
        settings.set_signature_shared(&shared, true, "");
        settings.set_default_signature("", Some(&own));
        settings.set_default_signature("b1", Some(&shared));
        settings.set_alias_signature("", "ana@work.example", Some(None));
        settings.set_label_color("b1", "Work", Some("#AA0000"));
        settings
            .sidebar_order
            .insert("labels:b1".into(), vec!["Work".into(), "Home".into()]);
        settings
            .sidebar_order
            .insert("mailbox".into(), vec!["sent".into(), "inbox".into()]);
        settings.default_account = Some("b1".into());
        settings
    }

    fn round_trip(from: &Settings, into: &mut Settings) -> Plan {
        let bytes = export(from, BTreeMap::new()).unwrap();
        Backup::read(&bytes).unwrap().apply(into)
    }

    #[test]
    fn an_accounts_nickname_and_colour_come_back() {
        let mut from = set_up();
        from.accounts[0].set_nickname("Work");
        from.accounts[0].set_color(Some("#4A86E8"));
        let mut into = Settings {
            accounts: vec![
                account("x1", "ana@example.com"),
                account("x2", "bo@example.com"),
            ],
            ..Settings::default()
        };
        into.accounts[1].set_nickname("Old");
        round_trip(&from, &mut into);
        assert_eq!(into.accounts[0].nickname, "Work");
        assert_eq!(into.accounts[0].color.as_deref(), Some("#4a86e8"));
        // The file's account had none: that is what it is set to.
        assert_eq!(into.accounts[1].nickname, "");
        assert_eq!(into.accounts[1].color, None);
    }

    #[test]
    fn a_backup_brings_everything_back_on_another_device() {
        let from = set_up();
        // Another device: the same accounts under other ids, in another order.
        let mut into = Settings {
            accounts: vec![
                account("x2", "BO@example.com"),
                account("x1", "ana@example.com"),
            ],
            ..Settings::default()
        };
        let plan = round_trip(&from, &mut into);
        assert_eq!(plan.accounts, ["ana@example.com", "bo@example.com"]);
        assert!(plan.missing.is_empty());

        assert_eq!(into.theme, ThemeChoice::Dark);
        assert_eq!(into.theme_colors, ThemeColors::Nord);
        assert_eq!(into.check_every, 300);
        assert_eq!(into.sidebar_order["mailbox"], ["sent", "inbox"]);
        // What belongs to one device stays as it was.
        assert!(into.recent_searches.is_empty());
        assert_eq!(into.sidebar_width, Settings::default().sidebar_width);

        let ana = &into.accounts[1];
        assert_eq!(ana.name, "Ana Ruiz");
        // Typed addresses come back; those a server lists come back from it.
        assert_eq!(ana.addresses(), ["ana@example.com", "ana@work.example"]);
        let own = into.default_signature("x1").unwrap();
        assert_eq!(own.html, "<p>Ana</p>");
        assert_eq!(own.account, "x1");
        let shared = into.default_signature("x2").unwrap();
        assert!(shared.shared);
        assert_eq!(
            into.alias_signature_choice("x1", "ana@work.example"),
            Some(crate::settings::AliasSignature::None)
        );
        assert_eq!(into.label_color("x2", "Work"), Some("#aa0000"));
        assert_eq!(into.sidebar_order["labels:x2"], ["Work", "Home"]);
        assert_eq!(into.default_account(), Some("x2"));
    }

    #[test]
    fn importing_again_replaces_rather_than_adds() {
        let from = set_up();
        let mut into = from.clone();
        round_trip(&from, &mut into);
        round_trip(&from, &mut into);
        assert_eq!(into.signatures.len(), from.signatures.len());
        assert_eq!(into.accounts[0].aliases.len(), 2);
        // The Gmail-listed address stays: only typed ones are replaced.
        assert!(into.accounts[0].alias("ana@gmail.example").is_some());
    }

    #[test]
    fn accounts_not_here_are_named_and_their_shared_signatures_kept() {
        let from = set_up();
        let mut into = Settings {
            accounts: vec![account("z", "bo@example.com")],
            ..Settings::default()
        };
        let plan = round_trip(&from, &mut into);
        assert_eq!(plan.missing, ["ana@example.com"]);
        assert_eq!(plan.accounts, ["bo@example.com"]);
        // Ana's own signature waits for her account; the shared one is Bo's default still.
        assert_eq!(into.signatures.len(), 1);
        assert!(into.default_signature("z").unwrap().shared);
        assert!(!into.accounts[0].owns("ana@work.example"));
    }

    #[test]
    fn accounts_the_file_does_not_have_keep_what_they_have() {
        let mut into = set_up();
        let from = Settings {
            accounts: vec![account("q", "someone@example.com")],
            ..Settings::default()
        };
        round_trip(&from, &mut into);
        assert_eq!(into.signatures.len(), 2);
        assert_eq!(into.label_color("b1", "Work"), Some("#aa0000"));
        assert_eq!(into.accounts[0].name, "Ana Ruiz");
    }

    #[test]
    fn other_files_are_refused_with_a_reason() {
        assert_eq!(Backup::read(b"not json"), Err(BackupError::NotABackup));
        assert_eq!(
            Backup::read(b"{\"theme\":\"dark\"}"),
            Err(BackupError::NotABackup)
        );
        assert_eq!(
            Backup::read(b"{\"kind\":\"nimbra-settings\",\"format\":2}"),
            Err(BackupError::Newer)
        );
        assert_eq!(
            Backup::read(b"{\"kind\":\"nimbra-settings\",\"format\":1,\"accounts\":7}"),
            Err(BackupError::Damaged)
        );
        let huge = vec![b' '; MAX_BYTES + 1];
        assert_eq!(Backup::read(&huge), Err(BackupError::TooLarge));
    }

    #[test]
    fn a_file_edited_by_hand_is_held_to_what_settings_allow() {
        let mut into = Settings {
            accounts: vec![account("a", "ana@example.com")],
            ..Settings::default()
        };
        let file = serde_json::json!({
            "kind": KIND,
            "format": 1,
            "preferences": {
                "check_every": 1,
                "undo_send": 999,
                "interface_zoom": 1000,
                "language": "<script>",
                // A choice from a newer version leaves the setting as it is.
                "theme": "sepia",
                "mark_read": "never",
                "collapsed": ["labels", "", "labels", "a\u{7}b"],
                "sidebar_order": { "labels:a": ["x"], "split": ["one"] },
            },
            "accounts": [{
                "email": "ana@example.com",
                "name": "Ana\r\nBcc: someone@else.example",
                "aliases": [{ "address": "not an address" }, { "address": "ana@example.com" }],
                "signatures": [{ "id": "s", "name": "Mine", "html": "<p onclick=\"x()\">Hi</p><script>x()</script>" }],
                "default_signature": "s",
                "label_colors": { "Work": "red", "Home": "#00ff00" },
            }, { "email": "<script>" }, { "email": "ANA@example.com" }],
            "unknown": true,
        });
        let backup = Backup::read(file.to_string().as_bytes()).unwrap();
        assert_eq!(backup.accounts.len(), 1);
        backup.apply(&mut into);
        assert_eq!(into.check_every, 10);
        assert_eq!(into.undo_send, 30);
        assert_eq!(into.interface_zoom, 175);
        assert_eq!(into.language, None, "not a locale id");
        assert_eq!(into.theme, Settings::default().theme);
        assert_eq!(into.mark_read, MarkRead::Never);
        assert_eq!(into.collapsed, ["labels"]);
        // Only the shared sections' order comes from the preferences.
        assert_eq!(into.sidebar_order.get("labels:a"), None);
        assert_eq!(into.sidebar_order["split"], ["one"]);
        let ana = &into.accounts[0];
        assert!(!ana.name.contains('\n'));
        assert!(ana.aliases.is_empty());
        let signature = into.default_signature("a").unwrap();
        assert!(!signature.html.contains("script") && !signature.html.contains("onclick"));
        assert_eq!(into.label_color("a", "Work"), None);
        assert_eq!(into.label_color("a", "Home"), Some("#00ff00"));
    }

    #[test]
    fn the_app_keeps_its_own_part() {
        let mut app = BTreeMap::new();
        app.insert("swipes".to_string(), serde_json::json!({ "right": "done" }));
        let bytes = export(&Settings::default(), app.clone()).unwrap();
        assert_eq!(Backup::read(&bytes).unwrap().app, app);
    }

    #[test]
    fn no_sign_in_goes_in_the_file() {
        let mut settings = set_up();
        settings.accounts[1].oauth = Some("microsoft".into());
        let text = String::from_utf8(export(&settings, BTreeMap::new()).unwrap()).unwrap();
        for absent in [
            "oauth",
            "servers",
            "jmap",
            "recent_searches",
            "invoice",
            "\"id\": \"b1\"",
        ] {
            assert!(!text.contains(absent), "{absent} is in the file");
        }
    }
}
