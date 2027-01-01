//! Starred senders (`Settings::starred_senders`): the list, and the engine's part of it.
//! Their new mail is starred where it is filtered (`filters`), while
//! `Preferences::starred_senders_on`. Blocking a sender takes them off it, and undoing
//! that puts them back.

use nimbra_core::mail;
use nimbra_core::settings::StarredSender;

use crate::engine::{Engine, locked, now_ms};
use crate::error::{NimbraError, Result};
use crate::types::StarredSenderEntry;

#[uniffi::export]
impl Engine {
    /// The starred senders, one list for every account of this device, in the order they
    /// were added. Memory only.
    pub fn starred_senders(&self) -> Vec<StarredSenderEntry> {
        let settings = locked(&self.settings);
        settings.starred_senders.iter().map(Into::into).collect()
    }

    /// Adds a sender: their mail from now on gets a star. It stars nothing already there.
    /// Whether they were not on the list yet. `invalid` for one of the user's own
    /// addresses, and past 500 senders. Disk.
    pub fn star_sender(&self, address: String) -> Result<bool> {
        let address = mail::address_of(&address);
        let mut added = false;
        self.change_settings(|settings| {
            let own: Vec<String> = settings
                .accounts
                .iter()
                .flat_map(|a| a.addresses())
                .map(str::to_string)
                .collect();
            added = settings
                .star_sender(&address, now_ms(), &own)
                .map_err(|why| NimbraError::invalid(why.to_string()))?;
            Ok(())
        })?;
        Ok(added)
    }

    /// Takes a sender off the list, leaving every star: what was there, to put back with
    /// `restore_starred_sender` (`None`: they were not on it). Disk.
    pub fn unstar_sender(&self, address: String) -> Result<Option<StarredSenderEntry>> {
        let address = mail::address_of(&address);
        let mut gone = None;
        self.change_settings(|settings| {
            gone = settings.forget_starred_sender(&address);
            Ok(())
        })?;
        Ok(gone.as_ref().map(Into::into))
    }

    /// Undo of `unstar_sender`: back on the list, starred since when they were. Disk.
    pub fn restore_starred_sender(&self, sender: StarredSenderEntry) -> Result<()> {
        self.change_settings(|settings| {
            settings.restore_starred_sender(StarredSender {
                address: sender.address,
                since_ms: sender.since_ms,
            });
            Ok(())
        })
    }

    /// Whether a sender is on the list, in any case, also while Starred senders are off.
    /// Memory only.
    pub fn is_starred_sender(&self, address: String) -> bool {
        locked(&self.settings).is_starred_sender(&mail::address_of(&address))
    }
}

impl Engine {
    /// A blocked sender leaves the list, kept until the block is undone. Disk.
    pub(crate) fn unstar_blocked(&self, account_id: &str, address: &str) -> Result<()> {
        let address = mail::address_of(address);
        if !self.is_starred_sender(address.clone()) {
            return Ok(());
        }
        self.change_settings(|settings| {
            settings.unstar_blocked(account_id, &address);
            Ok(())
        })
    }

    /// Unblocked, the sender `unstar_blocked` took off is on the list again. Disk.
    pub(crate) fn restar_unblocked(&self, account_id: &str, address: &str) -> Result<()> {
        let address = mail::address_of(address);
        let taken = locked(&self.settings)
            .starred_blocked
            .iter()
            .any(|b| b.account == account_id && b.sender.address.eq_ignore_ascii_case(&address));
        if !taken {
            return Ok(());
        }
        self.change_settings(|settings| {
            settings.restar_unblocked(account_id, &address);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use nimbra_core::testing::Fake;

    use crate::engine::tests::{PREFERENCES, engine, fake_account};
    use crate::engine::{Engine, locked, now_ms};
    use crate::error::NimbraError;
    use crate::types::*;

    fn listed(engine: &Engine, address: &str) -> bool {
        let list = engine.starred_senders();
        list.iter().any(|s| s.address == address)
    }

    #[test]
    fn a_sender_is_starred_and_saving_preferences_leaves_the_list() {
        let _held = locked(&PREFERENCES);
        let engine = engine();
        fake_account(&engine, "stars@example.org");
        let address = "Ana@Stars.example";
        assert!(engine.star_sender(format!("Ana <{address}>")).unwrap());
        assert!(!engine.star_sender(address.into()).unwrap());
        assert!(engine.star_sender("stars@example.org".into()).is_err());
        let hidden = "an\u{202e}a@stars.example";
        assert!(matches!(
            engine.star_sender(hidden.into()),
            Err(NimbraError::Invalid { message }) if message == "That is not an email address."
        ));
        assert!(!engine.is_starred_sender(hidden.into()));
        engine.set_preferences(engine.preferences()).unwrap();
        assert!(engine.is_starred_sender(address.into()));

        let gone = engine.unstar_sender(address.into()).unwrap().unwrap();
        assert!(!listed(&engine, "ana@stars.example"));
        engine.restore_starred_sender(gone.clone()).unwrap();
        assert_eq!(engine.unstar_sender(address.into()).unwrap(), Some(gone));
    }

    #[test]
    fn a_sweep_stars_their_mail_in_an_account_without_filters() {
        let _held = locked(&PREFERENCES);
        let engine = engine();
        let (id, fake) = fake_account(&engine, "sweeps@example.org");
        let mut preferences = engine.preferences();
        assert!(!preferences.starred_senders_on, "off at first");
        preferences.starred_senders_on = true;
        engine.set_preferences(preferences.clone()).unwrap();
        engine.star_sender("friend@example.com".into()).unwrap();
        fake.add(Fake::thread("friend", &["INBOX", "UNREAD"], now_ms()));
        assert_eq!(engine.sweep_filters(id).unwrap(), 1);
        assert!(fake.labels_of("friend").contains(&"STARRED".into()));

        engine.unstar_sender("friend@example.com".into()).unwrap();
        preferences.starred_senders_on = false;
        engine.set_preferences(preferences).unwrap();
    }

    #[test]
    fn collapsing_the_starred_section_is_a_preference_of_its_own() {
        let _held = locked(&PREFERENCES);
        let engine = engine();
        let mut preferences = engine.preferences();
        assert!(!preferences.collapse_starred, "off at first");
        preferences.collapse_starred = true;
        engine.set_preferences(preferences.clone()).unwrap();
        assert!(engine.preferences().collapse_starred);
        assert!(!engine.preferences().starred_senders_on);

        preferences.collapse_starred = false;
        engine.set_preferences(preferences).unwrap();
        assert!(!engine.preferences().collapse_starred);
    }

    #[test]
    fn blocking_takes_a_sender_off_the_list_and_undoing_it_puts_them_back() {
        let _held = locked(&PREFERENCES);
        let engine = engine();
        let (id, fake) = fake_account(&engine, "blocks@example.org");
        fake.add(Fake::thread("pest", &["INBOX"], 5));
        let address = "pest@example.com";
        engine.star_sender(address.into()).unwrap();
        let since = engine.starred_senders();

        engine
            .block_sender(id.clone(), address.into(), None, Mailbox::Inbox)
            .unwrap();
        assert!(!listed(&engine, address));
        engine
            .unblock_sender(id.clone(), address.into(), None)
            .unwrap();
        assert!(listed(&engine, address));

        // Move to Inbox out of the Blocked label unblocks too.
        engine
            .block_sender(id.clone(), address.into(), None, Mailbox::Inbox)
            .unwrap();
        let blocked = nimbra_core::blocking::label_id(&*fake).unwrap();
        engine
            .move_to_inbox(id.clone(), "pest".into(), Mailbox::Label { id: blocked })
            .unwrap();
        assert!(listed(&engine, address));

        engine
            .block_waiting_sender(id.clone(), address.into())
            .unwrap();
        assert!(!listed(&engine, address));
        engine.undo_sender_answer(id, address.into()).unwrap();
        assert_eq!(engine.starred_senders(), since);
        engine.unstar_sender(address.into()).unwrap();
    }

    fn switch(engine: &Engine, on: bool) {
        let mut preferences = engine.preferences();
        preferences.starred_senders_on = on;
        engine.set_preferences(preferences).unwrap();
    }

    #[test]
    fn mail_that_came_while_off_gets_no_star_when_on_again() {
        let _held = locked(&PREFERENCES);
        let engine = engine();
        let (id, fake) = fake_account(&engine, "toggles@example.org");
        let address = "gap@example.com";
        switch(&engine, true);
        engine
            .restore_starred_sender(StarredSenderEntry {
                address: address.into(),
                since_ms: 1,
            })
            .unwrap();
        engine.sweep_filters(id.clone()).unwrap();
        switch(&engine, false);
        let hour_ago = now_ms() - 60 * 60 * 1000;
        fake.add(Fake::thread("gap", &["INBOX", "UNREAD"], hour_ago));
        switch(&engine, true);
        engine.sweep_filters(id).unwrap();
        assert!(!fake.labels_of("gap").contains(&"STARRED".into()));

        engine.unstar_sender(address.into()).unwrap();
        switch(&engine, false);
    }

    #[test]
    fn undoing_a_block_after_a_restart_puts_the_sender_back() {
        let _held = locked(&PREFERENCES);
        let engine = engine();
        let (id, _fake) = fake_account(&engine, "restarts@example.org");
        let address = "later@example.com";
        engine.star_sender(address.into()).unwrap();
        engine
            .block_sender(id.clone(), address.into(), None, Mailbox::Inbox)
            .unwrap();
        // A restart keeps only what the settings file holds.
        // Under one lock: the tests alongside add their accounts meanwhile.
        {
            let mut settings = locked(&engine.settings);
            let file = serde_json::to_string(&*settings).unwrap();
            *settings = serde_json::from_str(&file).unwrap();
        }
        engine.unblock_sender(id, address.into(), None).unwrap();
        assert!(listed(&engine, address));
        engine.unstar_sender(address.into()).unwrap();
    }

    #[test]
    fn a_sender_removed_by_hand_after_a_block_stays_removed_on_unblock() {
        let _held = locked(&PREFERENCES);
        let engine = engine();
        let (id, _fake) = fake_account(&engine, "removes@example.org");
        let address = "gone@example.com";
        engine.star_sender(address.into()).unwrap();
        engine
            .block_sender(id.clone(), address.into(), None, Mailbox::Inbox)
            .unwrap();
        engine.star_sender(address.into()).unwrap();
        engine.unstar_sender(address.into()).unwrap();
        engine.unblock_sender(id, address.into(), None).unwrap();
        assert!(!listed(&engine, address));
    }
}
