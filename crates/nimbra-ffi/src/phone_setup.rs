//! Setting up this phone from a computer (`nimbra_core::phone_setup`): the app's own camera
//! reads the code Nimbra shows there, and `PhoneSetup` fetches the settings over the local
//! network. What comes back is a settings backup: `Engine::review_settings_backup` says what
//! it does, `import_settings_backup` puts it in place, and each account it adds then needs
//! signing in to. Never take a code from a link or a message: only from the camera.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nimbra_core::phone_setup::{self, SetupError};

/// Why the settings did not come, for the app to say in its own words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Error)]
pub enum PhoneSetupError {
    /// Not a code from Nimbra on a computer.
    NotACode,
    /// Made by a newer version of Nimbra: update this app.
    Newer,
    /// The computer did not answer: not on the same Wi-Fi, a network that keeps devices
    /// apart, local network access refused in the system's settings, or an expired code.
    NotFound,
    /// The computer answered but the settings did not come: the code was already used, or the
    /// connection was lost. A new code is needed if this one was used.
    Interrupted,
    /// `cancel` was called.
    Cancelled,
}

impl std::fmt::Display for PhoneSetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let same = match self {
            PhoneSetupError::NotACode => SetupError::NotACode,
            PhoneSetupError::Newer => SetupError::Newer,
            PhoneSetupError::NotFound => SetupError::NotFound,
            PhoneSetupError::Interrupted => SetupError::Interrupted,
            PhoneSetupError::Cancelled => SetupError::Cancelled,
        };
        same.fmt(f)
    }
}

impl std::error::Error for PhoneSetupError {}

impl From<SetupError> for PhoneSetupError {
    fn from(error: SetupError) -> Self {
        match error {
            SetupError::NotACode => PhoneSetupError::NotACode,
            SetupError::Newer => PhoneSetupError::Newer,
            SetupError::NotFound => PhoneSetupError::NotFound,
            SetupError::Interrupted => PhoneSetupError::Interrupted,
            SetupError::Cancelled => PhoneSetupError::Cancelled,
        }
    }
}

/// Whether a scanned text is a computer's code, of any version: pass over every other code
/// the camera sees. Memory only.
#[uniffi::export]
pub fn is_phone_setup_code(text: String) -> bool {
    phone_setup::is_code(&text)
}

/// One scan. Make another for the next.
#[derive(Default, uniffi::Object)]
pub struct PhoneSetup {
    cancelled: AtomicBool,
}

#[uniffi::export]
impl PhoneSetup {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// The settings of the computer showing `code`, as a backup's bytes for
    /// `Engine::review_settings_backup` and `import_settings_backup`. `device_name` is what
    /// the computer shows this phone as. Changes nothing here. Local network: it blocks for
    /// up to half a minute while the computer does not answer (the first time, iOS asks
    /// whether the app may use the local network meanwhile).
    pub fn receive(&self, code: String, device_name: String) -> Result<Vec<u8>, PhoneSetupError> {
        phone_setup::receive(&code, &device_name, &self.cancelled).map_err(Into::into)
    }

    /// Ends `receive`, from another thread: it then fails with `Cancelled`.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_or_unknown_code_says_which() {
        let setup = PhoneSetup::new();
        let other = setup.receive("https://nimbra.me".into(), "Phone".into());
        assert_eq!(other, Err(PhoneSetupError::NotACode));
        assert!(!is_phone_setup_code("https://nimbra.me".into()));
        setup.cancel();
        let key = "A".repeat(43);
        let code = format!("nimbra-setup:1:{key}:9:127.0.0.1");
        assert!(is_phone_setup_code(code.clone()));
        let cancelled = setup.receive(code, "Phone".into());
        assert_eq!(cancelled, Err(PhoneSetupError::Cancelled));
    }
}
