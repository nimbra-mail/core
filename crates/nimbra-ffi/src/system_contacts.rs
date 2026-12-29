//! `Engine`: Apple Contacts, which the app reads with the Contacts framework and hands over
//! whole (`nimbra_core::system_contacts`), for address suggestions, the people a search
//! offers and the `apple` source of sender pictures. Opt-in: the app hands them over only
//! while the user has Apple Contacts on, and calls `clear_system_contacts` when they turn
//! it off or access goes. Kept in an app-wide encrypted store; none of it touches the
//! network.

use std::sync::Arc;

use nimbra_core::contacts;
use nimbra_core::system_contacts::{self, SystemBook};

use crate::engine::{Engine, locked};
use crate::error::Result;

/// A card from Apple Contacts, as the app reads it (`CNContact`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SystemContact {
    /// `CNContact.identifier`.
    pub identifier: String,
    /// The name `CNContactFormatter` gives (`.fullName`); may be empty.
    pub name: String,
    pub given: String,
    pub family: String,
    pub nickname: String,
    pub organization: String,
    /// The card's addresses in its order (at most 10 are kept).
    pub emails: Vec<ContactEmail>,
    /// `thumbnailImageData`: a PNG or JPEG of at most 128 KB, else it is left out.
    pub thumbnail: Option<Vec<u8>>,
    /// The user's own card ("My Card", `unifiedMeContactWithKeys`): its photo is an
    /// account's picture when the card lists the account's address.
    pub is_me: bool,
}

/// An address on a card, with its label as the app shows it
/// (`CNLabeledValue.localizedString`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ContactEmail {
    pub address: String,
    pub label: String,
}

/// A person a search field offers (`Engine::search_people`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FoundPerson {
    /// May be empty.
    pub name: String,
    /// Lowercase.
    pub address: String,
    /// The organisation their card names; may be empty.
    pub organization: String,
    /// They are in Apple Contacts (not only learnt from mail).
    pub saved: bool,
}

/// The most people `search_people` gives.
const MOST_PEOPLE: usize = 50;

#[uniffi::export]
impl Engine {
    /// Takes Apple Contacts in place of those handed over before, all at once: call it
    /// with every card after each read, only while the user has Apple Contacts on and
    /// access is allowed. Keeps the first 50,000 with an address, each identifier once,
    /// names on one line and cut. How many are kept. An unchanged set is not written again.
    /// Disk, no network.
    pub fn set_system_contacts(&self, contacts: Vec<SystemContact>) -> Result<u32> {
        let contacts = contacts.into_iter().map(Into::into).collect();
        Ok(self.system_book()?.set(contacts)?.contacts)
    }

    /// Forgets every card handed over, and their photos: call it when the user turns Apple
    /// Contacts off or access is denied or restricted. `clear_kept_mail` and removing the
    /// last account do it too. Disk, no network.
    pub fn clear_system_contacts(&self) -> Result<()> {
        self.system_book()?.clear();
        Ok(())
    }

    /// How many cards are kept. Disk the first time (and the Keychain), no network.
    pub fn system_contacts_count(&self) -> Result<u32> {
        Ok(u32::try_from(self.system_book()?.count()).unwrap_or(u32::MAX))
    }

    /// The people a search field offers for what is typed, best first: Apple Contacts (by a
    /// word of their name, nickname or organisation, or the start of an address), then the
    /// people the accounts write with. Each address once, never the user's own; at most
    /// `limit` (and 50); nothing for a query with a search word such as `from:`. Choosing
    /// one searches mail exchanged with them (`people_search_query`). Disk, no network.
    pub fn search_people(&self, query: String, limit: u32) -> Vec<FoundPerson> {
        let limit = (limit as usize).min(MOST_PEOPLE);
        let accounts = self.accounts();
        let mine: Vec<String> = accounts.iter().map(|a| a.email.to_lowercase()).collect();
        let saved = self.saved_matches(&query, limit);
        let open: Vec<_> = accounts
            .iter()
            .filter_map(|a| self.connect(&a.id).ok())
            .collect();
        let books = open.iter().filter_map(|open| open.client.contacts());
        let books: Vec<_> = books.collect();
        contacts::people(&query, saved, books.iter().map(|b| &***b), &mine, limit)
            .into_iter()
            .map(|found| FoundPerson {
                name: found.person.name,
                address: found.person.address,
                organization: found.organization,
                saved: found.saved,
            })
            .collect()
    }
}

impl Engine {
    /// Apple Contacts as handed over, opened from their store on first use. Disk and
    /// Keychain.
    pub(crate) fn system_book(&self) -> Result<Arc<SystemBook>> {
        let mut slot = locked(&self.system);
        if let Some(book) = slot.as_ref() {
            return Ok(book.clone());
        }
        let book = Arc::new(SystemBook::open_shared()?);
        *slot = Some(book.clone());
        Ok(book)
    }

    /// The photo on the user's own card when it lists the account's address. None when the
    /// book cannot be opened. Disk.
    pub(crate) fn card_photo(&self, account_id: &str) -> Option<Vec<u8>> {
        let email = self.account(account_id).ok()??.email;
        self.system_book().ok()?.my_photo(&[email])
    }

    /// The cards that match `query`, enough for `limit` once the user's own are left out.
    /// None when the book cannot be opened.
    pub(crate) fn saved_matches(&self, query: &str, limit: usize) -> Vec<system_contacts::Match> {
        self.system_book()
            .map(|book| book.matches(query, limit.saturating_mul(4)))
            .unwrap_or_default()
    }
}

impl From<SystemContact> for system_contacts::SystemContact {
    fn from(contact: SystemContact) -> Self {
        system_contacts::SystemContact {
            identifier: contact.identifier,
            name: contact.name,
            given: contact.given,
            family: contact.family,
            nickname: contact.nickname,
            organization: contact.organization,
            emails: contact
                .emails
                .into_iter()
                .map(|email| system_contacts::Email {
                    address: email.address,
                    label: email.label,
                })
                .collect(),
            thumbnail: contact.thumbnail,
            is_me: contact.is_me,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::{engine, fake_account};
    use crate::types::{
        AccountPhoto, Authenticity, AvatarSourceId, MailHeld, SenderPictureRequest,
    };

    /// A PNG's signature and header, `side` pixels square: enough for its size to be read.
    fn png(side: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend_from_slice(&side.to_be_bytes());
        bytes.extend_from_slice(&side.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        bytes
    }

    fn card(
        identifier: &str,
        name: &str,
        address: &str,
        thumbnail: Option<Vec<u8>>,
    ) -> SystemContact {
        SystemContact {
            identifier: identifier.into(),
            name: name.into(),
            given: String::new(),
            family: String::new(),
            nickname: String::new(),
            organization: "Orchard Ltd".into(),
            emails: vec![ContactEmail {
                address: address.into(),
                label: "work".into(),
            }],
            thumbnail,
            is_me: false,
        }
    }

    /// The Apple picture kept for `address`, from the device alone (no network: the other
    /// sources on by default are asked only when nothing before them answers).
    fn cached(
        engine: &Engine,
        address: &str,
        authenticity: Authenticity,
    ) -> Option<AvatarSourceId> {
        engine
            .cached_sender_pictures(vec![SenderPictureRequest {
                address: address.into(),
                authenticity,
                pixels: 64,
            }])
            .remove(0)
            .map(|p| p.source)
    }

    // One test: the engine and its Apple Contacts are shared by every test.
    #[test]
    fn apple_contacts_feed_suggestions_search_and_pictures_until_cleared() {
        // The screener's test has contacts of its own there.
        let _held = crate::engine::locked(&crate::engine::tests::PREFERENCES);
        let engine = engine();
        let (id, _) = fake_account(&engine, "me@orchard-self.example");
        let kept = engine
            .set_system_contacts(vec![
                card(
                    "1",
                    "Quince Orchardson",
                    "quince@orchard.example",
                    Some(png(64)),
                ),
                card("2", "Pear Orchardson", "pear@orchard.example", None),
                card("3", "No Address", "nowhere", None),
                SystemContact {
                    is_me: true,
                    ..card("me", "Me Myself", "ME@orchard-self.example", Some(png(128)))
                },
            ])
            .unwrap();
        assert_eq!((kept, engine.system_contacts_count().unwrap()), (3, 3));

        let suggested = engine
            .suggest_contacts(id.clone(), "orchardson".into(), Vec::new())
            .unwrap();
        assert_eq!(
            suggested
                .iter()
                .map(|p| (p.name.as_str(), p.address.as_str()))
                .collect::<Vec<_>>(),
            [
                ("Pear Orchardson", "pear@orchard.example"),
                ("Quince Orchardson", "quince@orchard.example")
            ]
        );
        let found = engine.search_people("pear orch".into(), 10);
        assert_eq!(
            found
                .first()
                .map(|f| (f.address.as_str(), f.organization.as_str(), f.saved)),
            Some(("pear@orchard.example", "Orchard Ltd", true))
        );
        assert!(
            engine.search_people("myself".into(), 10).is_empty(),
            "never mine"
        );

        // The thumbnail is the sender's picture unless the mail failed.
        let picture = engine
            .sender_picture("Quince@Orchard.example".into(), Authenticity::Pass, 64)
            .unwrap()
            .unwrap();
        assert_eq!(
            (picture.source, picture.bytes),
            (AvatarSourceId::Apple, png(64))
        );
        assert_eq!(
            cached(&engine, "quince@orchard.example", Authenticity::Pass),
            Some(AvatarSourceId::Apple)
        );
        assert_eq!(
            cached(&engine, "quince@orchard.example", Authenticity::Unknown),
            Some(AvatarSourceId::Apple)
        );
        assert_eq!(
            cached(&engine, "quince@orchard.example", Authenticity::Fail),
            None
        );

        // The user's own card is the account's picture when the provider has none (the
        // fake's has none, and Gravatar is off by default, so nothing goes to the network).
        assert_eq!(
            engine.kept_account_photo(id.clone()).unwrap(),
            Some(png(128))
        );
        assert_eq!(
            engine.account_photo(id.clone()).unwrap(),
            AccountPhoto::Image { bytes: png(128) }
        );
        assert_eq!(
            engine
                .own_picture("me@orchard-self.example".into(), MailHeld::OwnCopy)
                .map(|p| p.bytes),
            Some(png(128))
        );

        engine.clear_system_contacts().unwrap();
        assert_eq!(engine.system_contacts_count().unwrap(), 0);
        assert_eq!(engine.kept_account_photo(id.clone()).unwrap(), None);
        assert_eq!(
            cached(&engine, "quince@orchard.example", Authenticity::Pass),
            None
        );
        assert!(
            engine
                .search_people("quince orchardson".into(), 10)
                .is_empty()
        );

        // Signing out of the last account forgets them too.
        engine
            .set_system_contacts(vec![card("1", "Quince", "quince@orchard.example", None)])
            .unwrap();
        let others = engine.accounts().len() > 1;
        engine.remove_account(id).unwrap();
        if !others {
            assert_eq!(engine.system_contacts_count().unwrap(), 0);
        } else {
            engine.clear_system_contacts().unwrap();
        }
    }
}
