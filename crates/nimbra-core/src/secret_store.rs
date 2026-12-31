//! The system's secret store, made ready before its first use.
//!
//! On Linux, secrets go to the Secret Service under its default collection (GNOME Keyring's
//! "Login", KWallet's). A desktop that logs in without a password (automatic login) never
//! makes that collection, and then every read and every save is refused
//! (`NoStorageAccess`): signing in fails, and so does reading a sign-in. Browsers ask the
//! service to make it, and so does Nimbra: the desktop asks for the new keyring's password
//! itself. Elsewhere, and in tests here and in the apps (`test-support`), which keep their
//! secrets in memory (`testing::keychain_in_memory`), this does nothing.

use std::time::Duration;

/// The system's secret store did not start: on Linux, D-Bus starts it on first use, and a
/// keyring installed but unable to take its name (a second daemon that hands over to one
/// on another session) made every use wait out D-Bus's two minutes, again and again.
/// Every use fails with this for the rest of the run instead.
#[derive(Debug)]
pub struct Unavailable;

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the system keyring (Secret Service) did not start")
    }
}

impl std::error::Error for Unavailable {}

/// Whether `error` is the secret store not starting (`Unavailable`), for an app to say so
/// in its own words.
pub fn unavailable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<Unavailable>())
}

/// How long the secret store is given to start. Starting needs no one, and takes a moment
/// where there is one; what may follow (the desktop asking for a new keyring's password)
/// waits for the person however long they take.
#[cfg_attr(
    not(all(target_os = "linux", not(any(test, feature = "test-support")))),
    allow(dead_code)
)]
const START_WAIT: Duration = Duration::from_secs(20);

/// The credential `user` of `service`, once the store is ready (`prepare`).
pub(crate) fn entry(service: &str, user: &str) -> keyring_core::Result<keyring_core::Entry> {
    prepare()?;
    keyring_core::Entry::new(service, user)
}

/// Starts the store and makes its default collection if there is none, once per run, on
/// its first use. Blocks until that collection exists or the person cancels the desktop's
/// prompt; `Unavailable` when the store did not start within `START_WAIT`. Then makes the
/// system's store the default (`use_system_store`).
fn prepare() -> keyring_core::Result<()> {
    #[cfg(all(target_os = "linux", not(any(test, feature = "test-support"))))]
    {
        static STARTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*STARTED.get_or_init(|| started_within(START_WAIT, make_default_collection)) {
            return Err(keyring_core::Error::NoStorageAccess(Box::new(Unavailable)));
        }
    }
    use_system_store()
}

/// Makes the system's own store the one every entry goes to, the first time one is needed,
/// unless there already is one: the app's (`SecretStore` on iOS and Android) or the tests'
/// in memory (`testing::keychain_in_memory`), which may also replace it later. A store that
/// fails to open (no Secret Service on the bus) is tried again on the next use.
fn use_system_store() -> keyring_core::Result<()> {
    static SET: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
    let mut set = SET
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !*set {
        if keyring_core::get_default_store().is_none() {
            keyring_core::set_default_store(system_store()?);
        }
        *set = true;
    }
    Ok(())
}

/// The login Keychain, as keyring 3 used it: generic passwords, by service and account.
#[cfg(target_os = "macos")]
fn system_store() -> keyring_core::Result<std::sync::Arc<keyring_core::CredentialStore>> {
    Ok(apple_native_keyring_store::keychain::Store::new()?)
}

/// The Keychain, by service and account, for an app that gives no `SecretStore`.
#[cfg(target_os = "ios")]
fn system_store() -> keyring_core::Result<std::sync::Arc<keyring_core::CredentialStore>> {
    Ok(apple_native_keyring_store::protected::Store::new()?)
}

/// Credential Manager: generic credentials named `{user}.{service}`, as keyring 3 named
/// them, at most 2560 bytes each (`PART`).
#[cfg(target_os = "windows")]
fn system_store() -> keyring_core::Result<std::sync::Arc<keyring_core::CredentialStore>> {
    Ok(windows_native_keyring_store::Store::new()?)
}

/// The Secret Service, with the items keyring 3 made (`linux::Keyring3`), opened again when
/// it is started anew (`linux::Reopening`).
#[cfg(target_os = "linux")]
fn system_store() -> keyring_core::Result<std::sync::Arc<keyring_core::CredentialStore>> {
    Ok(std::sync::Arc::new(linux::Reopening::new(|| {
        Ok(std::sync::Arc::new(linux::Keyring3(
            zbus_secret_service_keyring_store::Store::new()?,
        )))
    })?))
}

/// No store of the system's: the app gives its own (`SecretStore` on Android).
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "windows",
    target_os = "linux"
)))]
fn system_store() -> keyring_core::Result<std::sync::Arc<keyring_core::CredentialStore>> {
    Err(keyring_core::Error::NoDefaultStore)
}

#[cfg(target_os = "linux")]
mod linux {
    use keyring_core::api::{CredentialApi, CredentialStoreApi};
    use keyring_core::{Credential, CredentialStore, Entry, Error, Result};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, PoisonError};

    type Open = dyn Fn() -> Result<Arc<CredentialStore>> + Send + Sync;

    /// A Secret Service store that outlives the service. Secrets travel in a session the
    /// service gives when the store opens, and one started again (GNOME Keyring or KWallet
    /// restarted, or one in place of the other) knows none from before: every save and read
    /// was refused until the app was started again. A use refused for its session opens the
    /// store again and is made once more; the service did nothing with the refused one.
    pub(super) struct Reopening(Arc<Shared>);

    struct Shared {
        open: Box<Open>,
        store: Mutex<Arc<CredentialStore>>,
    }

    impl Reopening {
        pub(super) fn new(
            open: impl Fn() -> Result<Arc<CredentialStore>> + Send + Sync + 'static,
        ) -> Result<Self> {
            let store = Mutex::new(open()?);
            Ok(Self(Arc::new(Shared {
                open: Box::new(open),
                store,
            })))
        }
    }

    impl Shared {
        fn store(&self) -> Arc<CredentialStore> {
            self.store
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }

        /// The store opened again in place of `lost`, or the one another use already
        /// opened.
        fn reopened(&self, lost: &Arc<CredentialStore>) -> Result<Arc<CredentialStore>> {
            let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
            if Arc::ptr_eq(&store, lost) {
                *store = (self.open)()?;
            }
            Ok(store.clone())
        }

        fn with<T>(&self, run: impl Fn(&CredentialStore) -> Result<T>) -> Result<T> {
            let store = self.store();
            match run(store.as_ref()) {
                Err(error) if session_lost(&error) => run(self.reopened(&store)?.as_ref()),
                done => done,
            }
        }
    }

    /// Whether the service refused a use because it does not know the session: GNOME
    /// Keyring by the error's name, KWallet by its words (under a general name).
    pub(super) fn session_lost(error: &Error) -> bool {
        let Error::PlatformFailure(cause) = error else {
            return false;
        };
        let cause = cause.to_string();
        cause.contains("org.freedesktop.Secret.Error.NoSession")
            || cause.contains("Can't find session")
    }

    impl CredentialStoreApi for Reopening {
        fn vendor(&self) -> String {
            self.0.store().vendor()
        }

        fn id(&self) -> String {
            self.0.store().id()
        }

        fn build(
            &self,
            service: &str,
            user: &str,
            modifiers: Option<&HashMap<&str, &str>>,
        ) -> Result<Entry> {
            // Refuses here what the store refuses.
            self.0.store().build(service, user, modifiers)?;
            Ok(Entry::new_with_credential(Arc::new(Item {
                shared: self.0.clone(),
                service: service.to_string(),
                user: user.to_string(),
                modifiers: modifiers
                    .into_iter()
                    .flatten()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
            })))
        }

        fn search(&self, spec: &HashMap<&str, &str>) -> Result<Vec<Entry>> {
            self.0.with(|store| store.search(spec))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn persistence(&self) -> keyring_core::CredentialPersistence {
            self.0.store().persistence()
        }

        fn debug_fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.0.store().debug_fmt(f)
        }
    }

    /// A credential of `Reopening`, made in the store as it is at each use.
    struct Item {
        shared: Arc<Shared>,
        service: String,
        user: String,
        modifiers: HashMap<String, String>,
    }

    impl Item {
        fn with<T>(&self, run: impl Fn(&Entry) -> Result<T>) -> Result<T> {
            let modifiers = self
                .modifiers
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            self.shared
                .with(|store| run(&store.build(&self.service, &self.user, Some(&modifiers))?))
        }
    }

    impl CredentialApi for Item {
        fn set_secret(&self, secret: &[u8]) -> Result<()> {
            self.with(|entry| entry.set_secret(secret))
        }

        fn get_secret(&self) -> Result<Vec<u8>> {
            self.with(Entry::get_secret)
        }

        fn get_attributes(&self) -> Result<HashMap<String, String>> {
            self.with(Entry::get_attributes)
        }

        fn update_attributes(&self, attributes: &HashMap<&str, &str>) -> Result<()> {
            self.with(|entry| entry.update_attributes(attributes))
        }

        fn delete_credential(&self) -> Result<()> {
            self.with(Entry::delete_credential)
        }

        /// Itself, when there is one: it finds its item in the store at each use.
        fn get_credential(&self) -> Result<Option<Arc<Credential>>> {
            self.with(|entry| entry.get_credential().map(|_| None))
        }

        fn get_specifiers(&self) -> Option<(String, String)> {
            Some((self.service.clone(), self.user.clone()))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        /// Never the secret: only what names it.
        fn debug_fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Item")
                .field("service", &self.service)
                .field("user", &self.user)
                .finish()
        }
    }

    /// The Secret Service store, finding and making items as keyring 3 did. keyring 3 gave
    /// every item the attribute `target` "default" and looked items up by `target`,
    /// `service` and `username` in every collection, making new ones in the default
    /// collection. Without a `target`, keyring 4's store looks up by `service` and
    /// `username` alone and makes items without one; with `target` "default" it looks up
    /// and makes them as keyring 3 did, so every sign-in saved before is found, and one
    /// saved now is found by keyring 3 too.
    pub(super) struct Keyring3(pub Arc<zbus_secret_service_keyring_store::Store>);

    /// The `target` keyring 3 gave every item.
    pub(super) const TARGET: &str = "default";

    impl CredentialStoreApi for Keyring3 {
        fn vendor(&self) -> String {
            self.0.vendor()
        }

        fn id(&self) -> String {
            self.0.id()
        }

        fn build(
            &self,
            service: &str,
            user: &str,
            modifiers: Option<&HashMap<&str, &str>>,
        ) -> keyring_core::Result<keyring_core::Entry> {
            let mut modifiers = modifiers.cloned().unwrap_or_default();
            modifiers.entry("target").or_insert(TARGET);
            self.0.build(service, user, Some(&modifiers))
        }

        fn search(
            &self,
            spec: &HashMap<&str, &str>,
        ) -> keyring_core::Result<Vec<keyring_core::Entry>> {
            self.0.search(spec)
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn persistence(&self) -> keyring_core::CredentialPersistence {
            self.0.persistence()
        }

        fn debug_fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.0.debug_fmt(f)
        }
    }
}

/// Runs `start` on a thread of its own: whether it said it `started` (by calling it)
/// within `wait`. Once it has, what it does after is waited for whole. One that ends
/// without saying so (an error, a panic) counts as started, for its error to come from
/// the store itself.
#[cfg_attr(
    not(all(target_os = "linux", not(any(test, feature = "test-support")))),
    allow(dead_code)
)]
fn started_within(wait: Duration, start: impl FnOnce(&dyn Fn()) + Send + 'static) -> bool {
    let (told, heard) = std::sync::mpsc::channel();
    let starting = std::thread::spawn(move || start(&|| _ = told.send(())));
    match heard.recv_timeout(wait) {
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            eprintln!("nimbra: {Unavailable} within {}s", wait.as_secs());
            false
        }
        _ => {
            let _ = starting.join();
            true
        }
    }
}

#[cfg(all(target_os = "linux", not(any(test, feature = "test-support"))))]
fn make_default_collection(started: &dyn Fn()) {
    use secret_service::EncryptionType;
    use secret_service::blocking::SecretService;
    let service = SecretService::connect(EncryptionType::Dh);
    started();
    // No service at all: keyring reports that on every use, with nothing to make here.
    let Ok(service) = service else {
        return;
    };
    if service.get_default_collection().is_ok() {
        return;
    }
    // Labelled as GNOME labels the one it makes at login, and made the default.
    if let Err(error) = service.create_collection("Login", "default") {
        eprintln!("nimbra: the system keyring has no default collection ({error})");
    }
}

/// The most a secret takes in one credential, in UTF-16 units. Windows' Credential Manager
/// keeps at most 2560 bytes a credential, and keyring writes a password there as UTF-16 (two
/// bytes a character), so a Microsoft 365 work account's refresh token, longer than 1280
/// characters, is refused ("longer than platform limit of 2560 chars"). Elsewhere a secret
/// fits whole; tests split as Windows does, so the parts are tested everywhere.
const PART: usize = 1200;

/// Whether secrets longer than `PART` go in parts here.
fn splits() -> bool {
    cfg!(any(target_os = "windows", test))
}

/// What the credential of a secret saved in parts holds: how many there are, each in a
/// credential of its own (`part`). A secret that fits is saved whole, as it always was.
const PARTS: &str = "nimbra-parts:";

fn part(service: &str, user: &str, at: usize) -> keyring_core::Result<keyring_core::Entry> {
    entry(service, &format!("{user}.part{at}"))
}

/// How many parts the secret saved as `user` is in (0 when it is whole or there is none).
fn parts_of(split: bool, read: impl FnOnce() -> keyring_core::Result<String>) -> usize {
    // Only Windows writes multiple parts. Reading the old password just to
    // count them can trigger a separate macOS Keychain authorization prompt.
    if !split {
        return 0;
    }
    read()
        .ok()
        .and_then(|saved| saved.strip_prefix(PARTS)?.parse().ok())
        .unwrap_or(0)
}

/// Saves `secret` as `user` of `service`, in parts when it is too long for one credential.
pub(crate) fn save(service: &str, user: &str, secret: &str) -> keyring_core::Result<()> {
    let entry = entry(service, user)?;
    if !splits() {
        return entry.set_password(secret);
    }
    let before = parts_of(true, || entry.get_password());
    let mut parts: Vec<String> = vec![String::new()];
    for c in secret.chars() {
        let last = parts.last_mut().expect("one part at least");
        if last.encode_utf16().count() + c.len_utf16() > PART {
            parts.push(String::new());
        }
        parts.last_mut().expect("one part at least").push(c);
    }
    let count = if parts.len() == 1 {
        entry.set_password(secret)?;
        0
    } else {
        // The parts first, then what names them: a sign-in read meanwhile is the old one.
        for (at, text) in parts.iter().enumerate() {
            part(service, user, at + 1)?.set_password(text)?;
        }
        entry.set_password(&format!("{PARTS}{}", parts.len()))?;
        parts.len()
    };
    // Parts an older, longer secret left behind.
    for at in count + 1..=before {
        let _ = part(service, user, at)?.delete_credential();
    }
    Ok(())
}

/// The secret saved as `user` of `service` (`save`), whole or put back together from its
/// parts. `Error::NoEntry` when there is none, or a part is missing.
pub(crate) fn load(service: &str, user: &str) -> keyring_core::Result<String> {
    let saved = entry(service, user)?.get_password()?;
    let Some(count) = saved
        .strip_prefix(PARTS)
        .and_then(|n| n.parse::<usize>().ok())
    else {
        return Ok(saved);
    };
    (1..=count)
        .map(|at| part(service, user, at)?.get_password())
        .collect()
}

/// Forgets the secret saved as `user` of `service`, with its parts. Nothing when there is
/// none.
pub(crate) fn forget(service: &str, user: &str) {
    let Ok(entry) = entry(service, user) else {
        return;
    };
    for at in 1..=parts_of(splits(), || entry.get_password()) {
        if let Ok(part) = part(service, user, at) {
            let _ = part.delete_credential();
        }
    }
    let _ = entry.delete_credential();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_that_starts_is_waited_for_whole_and_one_that_does_not_is_given_up() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Instant;
        let wait = Duration::from_millis(200);

        // Started at once, then a prompt that takes longer than `wait`: waited for.
        let answered = Arc::new(AtomicBool::new(false));
        let prompt = answered.clone();
        assert!(started_within(wait, move |started| {
            started();
            std::thread::sleep(wait * 2);
            prompt.store(true, Ordering::SeqCst);
        }));
        assert!(answered.load(Ordering::SeqCst));

        // Never started: given up after `wait`, not after it ends.
        let asked = Instant::now();
        assert!(!started_within(wait, |_| std::thread::sleep(
            Duration::from_secs(5)
        )));
        assert!(asked.elapsed() < Duration::from_secs(2));

        // Ended without saying so (an error): the store's own error is the answer.
        assert!(started_within(wait, |_| {}));
    }

    /// Saves and reads across a restart of a real GNOME Keyring, which the script runs on a
    /// bus and in a home of its own: `scripts/test-keyring-restart.sh`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "restarts the keyring: only through scripts/test-keyring-restart.sh"]
    fn a_restarted_keyring_saves_and_reads() {
        let restart = std::env::var("NIMBRA_TEST_KEYRING_RESTART")
            .expect("run through scripts/test-keyring-restart.sh");
        let restart = || {
            let done = std::process::Command::new(&restart).status().unwrap();
            assert!(done.success());
        };
        let store = system_store().unwrap();
        let entry = |user: &str| store.build("nimbra-test", user, None).unwrap();
        let held = entry("held");
        held.set_password("before").unwrap();
        assert_eq!(held.get_password().unwrap(), "before");

        // A new item, an item there already, and a read, each the first use after one.
        restart();
        entry("new").set_password("made after").unwrap();
        restart();
        held.set_password("after").unwrap();
        restart();
        assert_eq!(held.get_password().unwrap(), "after");
        assert_eq!(entry("new").get_password().unwrap(), "made after");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_store_whose_session_is_lost_is_opened_again_once() {
        use keyring_core::{CredentialStore, Entry, Error, Result, api::CredentialStoreApi};
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// A store whose every search is refused with `0`, or finds nothing.
        struct Fake(Option<&'static str>);
        impl CredentialStoreApi for Fake {
            fn vendor(&self) -> String {
                String::new()
            }
            fn id(&self) -> String {
                String::new()
            }
            fn build(&self, _: &str, _: &str, _: Option<&HashMap<&str, &str>>) -> Result<Entry> {
                Err(Error::NoEntry)
            }
            fn search(&self, _: &HashMap<&str, &str>) -> Result<Vec<Entry>> {
                match self.0 {
                    Some(refused) => Err(Error::PlatformFailure(refused.into())),
                    None => Ok(Vec::new()),
                }
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }
        // How many times a store refusing with `first`, then `then`, is opened by a search,
        // and whether the search went through.
        let search = |first: Option<&'static str>, then: Option<&'static str>| {
            let opened = Arc::new(AtomicUsize::new(0));
            let count = opened.clone();
            let store = linux::Reopening::new(move || {
                let first_time = count.fetch_add(1, Ordering::SeqCst) == 0;
                let store: Arc<CredentialStore> =
                    Arc::new(Fake(if first_time { first } else { then }));
                Ok(store)
            })
            .unwrap();
            let went = store.search(&HashMap::new()).is_ok();
            (opened.load(Ordering::SeqCst), went)
        };
        let gnome = Some(
            "zbus error: org.freedesktop.Secret.Error.NoSession: The session wrapping the \
             secret does not exist",
        );
        let kwallet = Some(
            "zbus error: org.freedesktop.DBus.Error.UnknownObject: Can't find session \
             /org/freedesktop/secrets/session/1",
        );
        assert_eq!(search(None, None), (1, true));
        assert_eq!(search(gnome, None), (2, true));
        assert_eq!(search(kwallet, None), (2, true));
        // Still refused by the new one: told, not tried for ever.
        assert_eq!(search(gnome, gnome), (2, false));
        // Any other refusal is not the session's.
        assert_eq!(search(Some("SS error: prompt dismissed"), None), (1, false));
    }

    #[test]
    fn its_not_starting_is_told_apart_through_the_context_given_it() {
        let error =
            anyhow::Error::from(keyring_core::Error::NoStorageAccess(Box::new(Unavailable)))
                .context("saving the password to the system keychain");
        assert!(unavailable(&error));
        assert!(!unavailable(&anyhow::anyhow!("refused")));
    }

    #[test]
    fn whole_credentials_need_no_read_to_clean_up_parts() {
        assert_eq!(parts_of(false, || panic!("unexpected keychain read")), 0);
        assert_eq!(parts_of(true, || Ok("nimbra-parts:3".into())), 3);
    }

    #[test]
    fn a_secret_too_long_for_one_credential_is_saved_in_parts() {
        crate::testing::keychain_in_memory();
        let (service, user) = ("nimbra-test", "parts");
        let long = "x".repeat(PART * 2 + 7);
        save(service, user, &long).unwrap();
        assert_eq!(load(service, user).unwrap(), long);
        assert_eq!(
            part(service, user, 3)
                .unwrap()
                .get_password()
                .unwrap()
                .len(),
            7
        );

        // A shorter one leaves no part behind, and a short one is whole, as before.
        save(service, user, &"y".repeat(PART + 1)).unwrap();
        assert_eq!(load(service, user).unwrap(), "y".repeat(PART + 1));
        assert!(part(service, user, 3).unwrap().get_password().is_err());
        save(service, user, "short").unwrap();
        assert_eq!(
            keyring_core::Entry::new(service, user)
                .unwrap()
                .get_password()
                .unwrap(),
            "short"
        );
        assert!(part(service, user, 1).unwrap().get_password().is_err());

        // Forgetting takes the parts with it.
        save(service, user, &long).unwrap();
        forget(service, user);
        assert!(matches!(
            load(service, user),
            Err(keyring_core::Error::NoEntry)
        ));
        assert!(part(service, user, 1).unwrap().get_password().is_err());
    }

    #[test]
    fn a_secret_is_cut_between_characters_never_inside_one() {
        crate::testing::keychain_in_memory();
        let (service, user) = ("nimbra-test", "wide");
        let wide = "é😀".repeat(PART);
        save(service, user, &wide).unwrap();
        assert_eq!(load(service, user).unwrap(), wide);
    }
}
