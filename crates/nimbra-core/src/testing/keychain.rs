//! A keychain in memory, for tests here and in the apps (`test-support`): sign-ins, the
//! stores' keys and certificates kept for the run, never in the system's keychain.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

type Items = Arc<Mutex<HashMap<(String, String), Vec<u8>>>>;

struct Builder(Items);
struct Item(Items, (String, String));

impl keyring::credential::CredentialBuilderApi for Builder {
    fn build(
        &self,
        _: Option<&str>,
        service: &str,
        user: &str,
    ) -> keyring::Result<Box<keyring::credential::Credential>> {
        Ok(Box::new(Item(
            self.0.clone(),
            (service.to_string(), user.to_string()),
        )))
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl keyring::credential::CredentialApi for Item {
    fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
        self.0
            .lock()
            .unwrap()
            .insert(self.1.clone(), secret.to_vec());
        Ok(())
    }
    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        self.0
            .lock()
            .unwrap()
            .get(&self.1)
            .cloned()
            .ok_or(keyring::Error::NoEntry)
    }
    fn delete_credential(&self) -> keyring::Result<()> {
        self.0
            .lock()
            .unwrap()
            .remove(&self.1)
            .map(|_| ())
            .ok_or(keyring::Error::NoEntry)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Routes every `keyring::Entry`, the engine's and the app's, to a keychain in memory for the
/// rest of the process, so no test reads or writes the system's. Once is enough; again does
/// nothing.
pub fn keychain_in_memory() {
    static ITEMS: OnceLock<Items> = OnceLock::new();
    ITEMS.get_or_init(|| {
        let items = Items::default();
        keyring::set_default_credential_builder(Box::new(Builder(items.clone())));
        items
    });
}
