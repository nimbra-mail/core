//! A keychain in memory, for tests here and in the apps (`test-support`): sign-ins, the
//! stores' keys and certificates kept for the run, never in the system's keychain.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

type Items = Arc<Mutex<HashMap<(String, String), Vec<u8>>>>;

struct Store(Items);
struct Item(Items, (String, String));

impl keyring_core::api::CredentialStoreApi for Store {
    fn vendor(&self) -> String {
        "Nimbra's keychain in memory".to_string()
    }
    fn id(&self) -> String {
        "in memory".to_string()
    }
    fn build(
        &self,
        service: &str,
        user: &str,
        _: Option<&HashMap<&str, &str>>,
    ) -> keyring_core::Result<keyring_core::Entry> {
        Ok(keyring_core::Entry::new_with_credential(Arc::new(Item(
            self.0.clone(),
            (service.to_string(), user.to_string()),
        ))))
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl keyring_core::api::CredentialApi for Item {
    fn set_secret(&self, secret: &[u8]) -> keyring_core::Result<()> {
        self.0
            .lock()
            .unwrap()
            .insert(self.1.clone(), secret.to_vec());
        Ok(())
    }
    fn get_secret(&self) -> keyring_core::Result<Vec<u8>> {
        self.0
            .lock()
            .unwrap()
            .get(&self.1)
            .cloned()
            .ok_or(keyring_core::Error::NoEntry)
    }
    fn delete_credential(&self) -> keyring_core::Result<()> {
        self.0
            .lock()
            .unwrap()
            .remove(&self.1)
            .map(|_| ())
            .ok_or(keyring_core::Error::NoEntry)
    }
    fn get_credential(&self) -> keyring_core::Result<Option<Arc<keyring_core::Credential>>> {
        self.get_secret().map(|_| None)
    }
    fn get_specifiers(&self) -> Option<(String, String)> {
        Some(self.1.clone())
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Routes every `keyring_core::Entry`, the engine's and the app's, to a keychain in memory for the
/// rest of the process, so no test reads or writes the system's. Once is enough; again does
/// nothing.
pub fn keychain_in_memory() {
    static ITEMS: OnceLock<Items> = OnceLock::new();
    ITEMS.get_or_init(|| {
        let items = Items::default();
        keyring_core::set_default_store(Arc::new(Store(items.clone())));
        items
    });
}
