//! The system's secret store, made ready before its first use.
//!
//! On Linux, secrets go to the Secret Service under its default collection (GNOME Keyring's
//! "Login", KWallet's). A desktop that logs in without a password (automatic login) never
//! makes that collection, and then every read and every save is refused
//! (`NoStorageAccess`): signing in fails, and so does reading a sign-in. Browsers ask the
//! service to make it, and so does Nimbra: the desktop asks for the new keyring's password
//! itself. Elsewhere (and in tests, which never touch the real store) this does nothing.

/// Makes the default collection if there is none. Blocks until it exists or the person
/// cancels the desktop's prompt; once per run, on the first use of the store.
pub(crate) fn prepare() {
    #[cfg(all(target_os = "linux", not(test)))]
    {
        static PREPARED: std::sync::Once = std::sync::Once::new();
        PREPARED.call_once(make_default_collection);
    }
}

#[cfg(all(target_os = "linux", not(test)))]
fn make_default_collection() {
    use secret_service::EncryptionType;
    use secret_service::blocking::SecretService;
    // No service at all: keyring reports that on every use, with nothing to make here.
    let Ok(service) = SecretService::connect(EncryptionType::Dh) else {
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
