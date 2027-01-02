//! Tags on a server that keeps no keywords of a client's own (no `\*` in the inbox's
//! PERMANENTFLAGS, as Exchange's): kept on this device alone, in a record of the account's
//! store (`TAGS_HERE`), and never sent.
//!
//! - A tag is on a message by its Message-ID (`Entry::message_id`), so it stays on it when
//!   the message is moved, here or by another client, and when the index is made afresh.
//! - The index has them where it has a server's keywords (`Entry::keywords`), so rows,
//!   counts, searches and a tag's mailbox read both alike. What the server says of keywords
//!   is then not read: another client's are no tags here.
//! - An account with such tags keeps them so, also when its server takes keywords later:
//!   they are not written there by themselves.

use super::*;
use crate::backup::TagBackup;

/// The store record of the tags kept here. Not part of the index, which may be dropped and
/// made afresh from the server: these are nowhere else.
pub(super) const TAGS_HERE: &str = "tags-here";

/// Message-IDs in one search at most.
const IDS_AT_ONCE: usize = 32;

/// The tags kept on this device.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct TagsHere {
    /// Each tag's name as it was given, by key (`keyword_key`).
    #[serde(default)]
    names: BTreeMap<String, String>,
    /// Each tagged message's tags by key, sorted, by its Message-ID.
    #[serde(default)]
    on: HashMap<String, Vec<String>>,
}

/// A change of some messages' tags (`plan_relabel`), made once the server has the rest.
pub(super) struct Tagging {
    /// Their Message-IDs.
    pub(super) messages: Vec<String>,
    /// The keys put on and taken off.
    pub(super) add: Vec<String>,
    pub(super) remove: Vec<String>,
}

impl TagsHere {
    pub(super) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// A message's tags, by key.
    pub(super) fn of(&self, message_id: &str) -> &[String] {
        self.on.get(message_id).map_or(&[], Vec::as_slice)
    }

    /// Each tag's keyword and name by key, as `Client::known_tags` gives them.
    pub(super) fn known(&self) -> BTreeMap<String, (String, String)> {
        self.names
            .iter()
            .map(|(key, name)| (key.clone(), (key.clone(), name.clone())))
            .collect()
    }

    fn having<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.on
            .iter()
            .filter(move |(_, keys)| keys.iter().any(|k| k == key))
            .map(|(id, _)| id.as_str())
    }

    fn change(&mut self, tagging: &Tagging) {
        // One deleted since it was asked for is made again, as a server's would be.
        for key in &tagging.add {
            self.names
                .entry(key.clone())
                .or_insert_with(|| tag_name(key));
        }
        for id in &tagging.messages {
            let mut keys = self.on.remove(id).unwrap_or_default();
            keys.retain(|key| !tagging.remove.contains(key));
            for key in &tagging.add {
                if !keys.contains(key) && keys.len() < KEYWORDS_A_MESSAGE {
                    keys.push(key.clone());
                }
            }
            if !keys.is_empty() {
                keys.sort_unstable();
                self.on.insert(id.clone(), keys);
            }
        }
    }

    /// Takes the tag `key` away, with `to` (a key and its name) in its place where given.
    fn replace(&mut self, key: &str, to: Option<(&str, &str)>) {
        self.names.remove(key);
        if let Some((to, name)) = to {
            self.names.insert(to.to_string(), name.to_string());
        }
        for keys in self.on.values_mut() {
            let before = keys.len();
            keys.retain(|k| k != key);
            if let Some((to, _)) = to
                && keys.len() < before
                && !keys.iter().any(|k| k == to)
            {
                keys.push(to.to_string());
                keys.sort_unstable();
            }
        }
        self.on.retain(|_, keys| !keys.is_empty());
    }

    /// Renames the tag `key` to `name`, whose key is `to`: another only where more than the
    /// case of its letters changed.
    fn rename(&mut self, key: &str, to: &str, name: &str) {
        if key == to {
            self.names.insert(key.to_string(), name.to_string());
        } else {
            self.replace(key, Some((to, name)));
        }
    }

    /// Gives a folder's indexed messages the tags they have here and no others. The
    /// threads of those that changed.
    pub(super) fn put_on(&self, known: &mut Indexed) -> Vec<String> {
        // A shared mailbox's messages have none (`copy_labels`).
        if known.group.is_some() {
            return Vec::new();
        }
        let mut threads = Vec::new();
        for entry in known.messages.values_mut() {
            let tags = self.of(&entry.message_id);
            if entry.keywords != tags {
                entry.keywords = tags.to_vec();
                threads.push(entry.thread.clone());
            }
        }
        threads
    }
}

impl State {
    /// Whether the account's tags are kept on this device rather than on its server: the
    /// server takes none, or did not when those kept here were made.
    pub(super) fn tags_here(&self) -> bool {
        self.keywords_ok == Some(false) || !self.here.is_empty()
    }

    /// Takes a change of whether the server takes keywords (`keywords_ok`) or of the tags
    /// kept here (`here`), and brings the index in line. Whether the server's keywords are
    /// to be read from now on, where they were not: every folder's flags are then due
    /// (`Indexed::keywords_read`).
    pub(super) fn change_here(&mut self, change: impl FnOnce(&mut State)) -> bool {
        let before = self.tags_here();
        change(self);
        if self.tags_here() {
            self.put_tags_here();
            return false;
        }
        if before {
            self.put_tags_here();
            for known in self.folders.values_mut() {
                known.keywords_read = false;
            }
        }
        before
    }

    /// Gives every indexed message its tags kept here, each thread changed going in the feed.
    fn put_tags_here(&mut self) {
        let here = self.here.clone();
        let threads: BTreeSet<String> = self
            .folders
            .values_mut()
            .flat_map(|known| here.put_on(known))
            .collect();
        for thread in threads {
            self.note(&thread, Arrival::No);
        }
    }
}

impl Client {
    /// Whether the account keeps its tags on this device alone (`State::tags_here`).
    pub(super) fn tags_here(&self) -> bool {
        self.reads_keywords() && self.state.lock().unwrap().tags_here()
    }

    /// Whether the keywords the server says are the messages' tags, and read into the index.
    pub(super) fn reads_server_keywords(&self) -> bool {
        self.reads_keywords() && !self.tags_here()
    }

    /// Changes the tags kept here: in the store first, so none shows that is not kept.
    fn change_tags_here(&self, change: impl FnOnce(&mut TagsHere)) -> Result<()> {
        {
            let _one = self.tagging.lock().unwrap();
            let store = self.store.lock().unwrap().clone();
            let kept = match store {
                Some(store) => store.update(TAGS_HERE, change)?,
                None => {
                    let mut kept = (*self.state.lock().unwrap().here).clone();
                    change(&mut kept);
                    kept
                }
            };
            let mut state = self.state.lock().unwrap();
            state.change_here(|state| state.here = Arc::new(kept));
        }
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.save();
        Ok(())
    }

    /// Takes up the tags in the store, written there by an import (`add_tags`).
    pub(super) fn read_tags_here(&self) {
        if !self.reads_keywords() {
            return;
        }
        {
            let _one = self.tagging.lock().unwrap();
            let Some(store) = self.store.lock().unwrap().clone() else {
                return;
            };
            let here = store.load(TAGS_HERE).unwrap_or_default();
            let mut state = self.state.lock().unwrap();
            state.change_here(|state| state.here = Arc::new(here));
        }
        self.writes.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn create_tag_here(&self, name: &str) -> Result<Label> {
        let key = keyword_key(&tag_keyword(name)?);
        {
            let state = self.state.lock().unwrap();
            if let Some(name) = state.here.names.get(&key) {
                return Ok(Label::tag(tag_id(&key), name.clone()));
            }
            if state.here.names.len() >= TAGS_MOST {
                bail!("There are too many tags to make another.");
            }
        }
        let name = name.trim();
        self.change_tags_here(|here| {
            here.names.insert(key.clone(), name.to_string());
        })?;
        Ok(Label::tag(tag_id(&key), name))
    }

    pub(super) fn rename_tag_here(&self, key: &str, name: &str) -> Result<()> {
        let to = keyword_key(&tag_keyword(name)?);
        self.change_tags_here(|here| here.rename(key, &to, name.trim()))
    }

    pub(super) fn delete_tag_here(&self, key: &str) -> Result<()> {
        self.change_tags_here(|here| here.replace(key, None))
    }

    pub(super) fn tag_here(&self, taggings: &[Tagging]) -> Result<()> {
        if taggings.is_empty() {
            return Ok(());
        }
        self.change_tags_here(|here| taggings.iter().for_each(|tagging| here.change(tagging)))
    }

    /// `tagged_uids` for a tag kept here: those indexed in the folder, and (where the folder
    /// is not indexed whole and up to date) the tag's other messages not indexed there,
    /// searched for by Message-ID, and not again in a folder that has none of them
    /// (`looked_here`).
    pub(super) fn tagged_uids_here(
        &self,
        connection: &mut Connection,
        folder: &Folder,
        key: &str,
    ) -> Result<HashSet<u32>> {
        let mailbox = Self::select(connection, &folder.name)?;
        if mailbox.exists == 0 || folder.shared.is_some() {
            return Ok(HashSet::new());
        }
        let validity = mailbox.uid_validity.unwrap_or(0);
        let next = mailbox.uid_next.unwrap_or(0);
        let (mut found, missing) = {
            let state = self.state.lock().unwrap();
            let mut found = HashSet::new();
            let mut indexed = HashSet::new();
            if let Some(known) = state
                .folders
                .get(&folder.name)
                .filter(|known| known.uid_validity == validity)
            {
                for (uid, entry) in &known.messages {
                    if entry.keywords.iter().any(|k| k == key) {
                        found.insert(*uid);
                        indexed.insert(entry.message_id.as_str());
                    }
                }
                if known.complete && next != 0 && known.uid_next == next {
                    return Ok(found);
                }
            }
            let looked = self.looked_here.lock().unwrap();
            let made_up = format!("@{MADE_UP_DOMAIN}>");
            let missing: Vec<((String, u32, String), String)> = state
                .here
                .having(key)
                .filter(|id| !indexed.contains(id) && !id.ends_with(&made_up))
                .map(|id| (folder.name.clone(), validity, id.to_string()))
                .filter(|look| !looked.contains(look))
                .filter_map(|look| {
                    let criteria = format!("HEADER Message-ID {}", quote(&look.2).ok()?);
                    Some((look, criteria))
                })
                .collect();
            (found, missing)
        };
        for batch in missing.chunks(IDS_AT_ONCE).flat_map(by_length) {
            crate::quota::go_on()?;
            let there = Self::uid_search(connection, &any_of(batch))?;
            // One that is there is indexed next, and not missing any more.
            if there.is_empty() {
                let mut looked = self.looked_here.lock().unwrap();
                looked.extend(batch.iter().map(|(look, _)| look.clone()));
            }
            found.extend(there);
        }
        Ok(found)
    }
}

/// The tags kept in an account's store, for a backup. Blocking (disk).
pub(crate) fn tags_for_backup(store: &Store) -> Vec<TagBackup> {
    let here = store.load::<TagsHere>(TAGS_HERE).unwrap_or_default();
    let tags = here.names.iter().map(|(key, name)| {
        let mut messages: Vec<String> = here.having(key).map(str::to_string).collect();
        messages.sort_unstable();
        TagBackup {
            name: name.clone(),
            messages,
        }
    });
    tags.collect()
}

/// Adds a backup's tags to those kept in an account's store. The file is not trusted: a
/// name no tag can have and an id that is no Message-ID are passed over. Blocking (disk).
pub(crate) fn add_tags(store: &Store, tags: &[TagBackup]) -> Result<()> {
    store.update(TAGS_HERE, |here: &mut TagsHere| {
        for tag in tags {
            let Ok(keyword) = tag_keyword(&tag.name) else {
                continue;
            };
            let key = keyword_key(&keyword);
            if !here.names.contains_key(&key) && here.names.len() >= TAGS_MOST {
                continue;
            }
            here.names
                .entry(key.clone())
                .or_insert_with(|| tag.name.trim().to_string());
            let mut messages = tag.messages.clone();
            messages.retain(|id| crate::mail::is_message_id(id));
            here.change(&Tagging {
                messages,
                add: vec![key],
                remove: Vec::new(),
            });
        }
    })?;
    Ok(())
}
