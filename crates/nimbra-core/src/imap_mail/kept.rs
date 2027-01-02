//! How the index is kept in the account's store: whole in one record (`INDEX`), and what
//! changed since in a second one (`CHANGES`), so that one message read does not write a
//! large mailbox's whole index again.

use super::*;

/// The store record of what changed since `INDEX` was written. One that belongs to another
/// `INDEX` (`State::id`) is nothing: the index is then as `INDEX` has it.
const CHANGES: &str = "imap-index-changes";

/// An index whose record is smaller than this is always written whole.
const WHOLE_UNDER: usize = 256 * 1024;

/// What changed in the index since `INDEX` was written.
#[derive(Serialize, Deserialize)]
pub(super) struct Since {
    /// The `State::id` of the `INDEX` they changed.
    of: String,
    /// The index now, each folder with only its messages that are new or changed, and the
    /// feed with only what came after.
    index: State,
    /// The feed's oldest position now: what `INDEX` has from before it is dropped.
    log_from: u64,
    /// The messages gone from each folder that is still indexed.
    gone: HashMap<String, Vec<u32>>,
}

/// The index as `INDEX` has it, sharing its messages with the one in use, which is how the
/// ones changed since are told.
pub(super) struct Base {
    id: String,
    /// The `INDEX` it is, to tell another copy of Nimbra's, or one cleared, from it.
    dir: std::path::PathBuf,
    stamp: Option<(SystemTime, u64)>,
    folders: HashMap<String, BTreeMap<u32, listing::Shared<Entry>>>,
    seq: u64,
    /// The size of `INDEX`, and how much was written to `CHANGES` since.
    whole: usize,
    since: usize,
}

impl Base {
    fn of(store: &Store, index: &State, whole: usize) -> Option<Base> {
        (whole >= WHOLE_UNDER && !index.id.is_empty()).then(|| Base {
            id: index.id.clone(),
            dir: store.dir().to_path_buf(),
            stamp: store.stamp(INDEX),
            folders: index
                .folders
                .iter()
                .map(|(name, known)| (name.clone(), known.messages.clone()))
                .collect(),
            seq: index.seq,
            whole,
            since: 0,
        })
    }

    /// Whether `INDEX` in `store` is still the one this is.
    fn stands(&self, store: &Store) -> bool {
        self.dir == store.dir() && self.stamp.is_some() && self.stamp == store.stamp(INDEX)
    }

    /// What changed since. None when most of it is gone: written whole, it is smaller, and
    /// what was forgotten is not kept.
    fn since(&self, index: &State) -> Option<Since> {
        let had: usize = self.folders.values().map(BTreeMap::len).sum();
        let has: usize = index.folders.values().map(|k| k.messages.len()).sum();
        if has < had / 2 {
            return None;
        }
        let mut folders = HashMap::new();
        let mut gone = HashMap::new();
        let none = BTreeMap::new();
        for (name, known) in &index.folders {
            let before = self.folders.get(name).unwrap_or(&none);
            // Both in the order of their UIDs.
            let mut was = before.iter().peekable();
            let mut messages = BTreeMap::new();
            let mut left = Vec::new();
            for (uid, entry) in &known.messages {
                while let Some((old, _)) = was.next_if(|(old, _)| *old < uid) {
                    left.push(*old);
                }
                let same = was
                    .next_if(|(old, _)| *old == uid)
                    .is_some_and(|(_, before)| before.as_ptr() == entry.as_ptr());
                if !same {
                    messages.insert(*uid, entry.clone());
                }
            }
            left.extend(was.map(|(old, _)| *old));
            if !left.is_empty() {
                gone.insert(name.clone(), left);
            }
            let known = Indexed {
                messages,
                group: known.group.clone(),
                settling: known.settling.clone(),
                ..*known
            };
            folders.insert(name.clone(), known);
        }
        let after = index.log.partition_point(|(seq, ..)| *seq <= self.seq);
        Some(Since {
            of: self.id.clone(),
            log_from: index.log.front().map_or(index.seq + 1, |(seq, ..)| *seq),
            gone,
            index: State {
                id: String::new(),
                folders,
                log: index.log.range(after..).cloned().collect(),
                origins: index.origins.clone(),
                kept_from: index.kept_from.clone(),
                known: index.known.clone(),
                namespaces: index.namespaces.clone(),
                tags: index.tags.clone(),
                tags_gone: index.tags_gone.clone(),
                tag_names: index.tag_names.clone(),
                here: index.here.clone(),
                shared_ids: index.shared_ids.clone(),
                sent_at: None,
                gmail_ids: None,
                moved: index.moved.clone(),
                numbered: index.numbered.clone(),
                joined: index.joined.clone(),
                told: Told::default(),
                ..*index
            },
        })
    }
}

impl State {
    /// The index with what changed in it `since`.
    fn with(mut self, since: Since) -> State {
        let mut now = since.index;
        for (name, known) in &mut now.folders {
            let Some(before) = self.folders.remove(name) else {
                continue;
            };
            let changed = std::mem::replace(&mut known.messages, before.messages);
            for uid in since.gone.get(name).into_iter().flatten() {
                known.messages.remove(uid);
            }
            known.messages.extend(changed);
        }
        let mut log = self.log;
        log.retain(|(seq, ..)| *seq >= since.log_from);
        log.append(&mut now.log);
        now.log = log;
        now.id = self.id;
        now
    }
}

/// What changed in `index` since `INDEX` in `store` was written, where `base` still is that.
pub(super) fn since(store: &Store, base: Option<&Base>, index: &State) -> Option<Since> {
    base.filter(|base| base.stands(store))?.since(index)
}

/// Keeps what changed since the index was written whole, as long as that, with what was
/// written before of it, is less to write than all of it. Whether it was kept.
pub(super) fn keep_since(
    store: &Store,
    base: &mut Option<Base>,
    since: &Since,
    taken: u64,
) -> Result<bool> {
    let Some(base) = base else { return Ok(false) };
    let json = Json::of(since)?;
    let size = json.len();
    if base.since + size >= base.whole {
        return Ok(false);
    }
    store.save_newest_json(CHANGES, json, taken)?;
    base.since += size;
    // Not when it was cleared or written by another meanwhile.
    Ok(base.stands(store))
}

/// Keeps the index whole.
pub(super) fn keep_whole(
    store: &Store,
    base: &mut Option<Base>,
    mut index: State,
    taken: u64,
) -> Result<()> {
    *base = None;
    index.id = crate::store::random_suffix()?;
    let json = Json::of(&index)?;
    let whole = json.len();
    store.save_newest_json(INDEX, json, taken)?;
    store.remove(CHANGES);
    *base = Base::of(store, &index, whole);
    Ok(())
}

/// The index kept in `store`, and what the next `keep` goes by. Blocking (disk).
pub(super) fn load(store: &Store) -> Option<(State, Option<Base>)> {
    // Read again when another copy of Nimbra wrote it whole between the two records.
    for _ in 0..3 {
        let stamp = store.stamp(INDEX);
        let index = store.load::<State>(INDEX)?;
        let since = store
            .load::<Since>(CHANGES)
            .filter(|since| !index.id.is_empty() && since.of == index.id);
        if store.stamp(INDEX) != stamp {
            continue;
        }
        let size = |stamp: Option<(SystemTime, u64)>| stamp.map_or(0, |(_, size)| size as usize);
        let mut base = Base::of(store, &index, size(stamp));
        let Some(since) = since else {
            return Some((index, base));
        };
        if let Some(base) = &mut base {
            base.since = size(store.stamp(CHANGES));
        }
        return Some((index.with(since), base));
    }
    Some((store.load(INDEX)?, None))
}

#[cfg(test)]
mod tests {
    use super::super::tests::entry;
    use super::*;

    /// An index of `folders` folders of `each` messages, over `WHOLE_UNDER` by far.
    fn index(folders: u32, each: u32) -> State {
        let mut state = State::default();
        for f in 0..folders {
            let mut known = Indexed {
                uid_validity: 7,
                uid_next: each + 1,
                oldest: 1,
                ..Default::default()
            };
            for uid in 1..=each {
                known.messages.insert(uid, message(f, uid));
            }
            state.folders.insert(format!("Folder {f}"), known);
        }
        state
    }

    fn message(folder: u32, uid: u32) -> listing::Shared<Entry> {
        let id = format!("<{folder}.{uid}@example.com>");
        let mut entry = entry(&id, &format!("t{}", uid % 40), i64::from(uid), false);
        entry.snippet = "What the message starts with, as its row shows it. ".repeat(3);
        entry.into()
    }

    /// Everything the index holds, for two to be compared.
    fn all(state: &State) -> serde_json::Value {
        let mut all = serde_json::to_value(state).unwrap();
        all.as_object_mut().unwrap().remove("id");
        all
    }

    fn loaded(store: &Store) -> serde_json::Value {
        all(&load(store).expect("kept").0)
    }

    fn save(store: &Store, base: &mut Option<Base>, state: &State) {
        if let Some(since) = since(store, base.as_ref(), state)
            && keep_since(store, base, &since, store.snapshot()).unwrap()
        {
            return;
        }
        keep_whole(store, base, state.clone(), store.snapshot()).unwrap();
    }

    fn flip(state: &mut State, folder: &str, uid: u32) {
        let known = state.folders.get_mut(folder).unwrap();
        let message = known.messages.get_mut(&uid).unwrap();
        message.seen = !message.seen;
        let thread = message.thread.clone();
        state.note(&thread, Arrival::No);
    }

    #[test]
    fn one_change_writes_little_and_reads_back_whole() {
        let store = Store::temp();
        let mut state = index(3, 1_000);
        let mut base = None;
        save(&store, &mut base, &state);
        let whole = store.stamp(INDEX).unwrap();
        for uid in 1..20 {
            flip(&mut state, "Folder 1", uid);
            save(&store, &mut base, &state);
            assert_eq!(store.stamp(INDEX), Some(whole), "not written again");
            assert!(store.stamp(CHANGES).unwrap().1 < whole.1 / 50);
            assert_eq!(loaded(&store), all(&state));
        }
    }

    /// Every kind of change there is to the index, in any order, with launches between: what
    /// is read back is always the index as it was last saved.
    #[test]
    fn whatever_changes_reads_back_as_saved() {
        let mut roll = 7u64;
        let mut roll = |most: u32| {
            roll = roll
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (roll >> 33) as u32 % most
        };
        let store = Store::temp();
        let mut state = index(4, 400);
        let mut base = None;
        save(&store, &mut base, &state);
        let (mut small, mut wholes) = (0, 0);
        for step in 0..150u32 {
            for _ in 0..=roll(4) {
                let folder = format!("Folder {}", roll(5));
                let uid = 1 + roll(400);
                match roll(12) {
                    0..=3 if state.folders.contains_key(&folder) => {
                        let known = state.folders.get_mut(&folder).unwrap();
                        known.messages.insert(uid, message(9, step * 10 + uid));
                    }
                    4 | 5 => state.forget_uids(&[(folder, vec![uid, uid + 1])]),
                    6 => {
                        // Numbered anew by the server.
                        let mut known = index(1, 300).folders.remove("Folder 0").unwrap();
                        known.uid_validity = step;
                        state.folders.insert(folder, known);
                    }
                    7 if state.folders.len() > 3 => {
                        state.folders.remove(&folder);
                    }
                    8 => {
                        state.kept_from.insert(format!("t{uid}"), BTreeMap::new());
                        state.tags_gone.insert(format!("k{uid}"));
                    }
                    9 => {
                        for _ in 0..roll(3) * 2_000 {
                            state.note("t1", Arrival::Inbox);
                        }
                    }
                    _ => {
                        let has = state
                            .folders
                            .get(&folder)
                            .map(|k| k.messages.contains_key(&uid));
                        if has == Some(true) {
                            flip(&mut state, &folder, uid);
                        }
                    }
                }
            }
            let before = store.stamp(INDEX);
            save(&store, &mut base, &state);
            if store.stamp(INDEX) == before {
                small += 1
            } else {
                wholes += 1
            }
            assert_eq!(loaded(&store), all(&state), "step {step}");
            if roll(10) == 0 {
                (state, base) = load(&store).unwrap();
            }
        }
        assert!(small > 40 && wholes > 3, "both ways: {small} and {wholes}");
    }

    /// Changes add up to no more than the index before it is written whole again, so they
    /// never cost more than writing it each time did.
    #[test]
    fn many_changes_end_up_in_the_whole_index() {
        let store = Store::temp();
        let mut state = index(1, 3_000);
        let mut base = None;
        save(&store, &mut base, &state);
        let first = store.stamp(INDEX);
        let (mut written, mut saves) = (0, 0);
        while store.stamp(INDEX) == first {
            for _ in 0..50 {
                saves += 1;
                flip(&mut state, "Folder 0", saves);
            }
            save(&store, &mut base, &state);
            written += store.stamp(CHANGES).map_or(0, |(_, size)| size);
        }
        assert!(written < first.unwrap().1);
        assert!(
            !store.has_record(CHANGES).unwrap(),
            "taken into the whole index"
        );
        assert_eq!(loaded(&store), all(&state));
    }

    /// Killed between writing the index whole and dropping the changes it took in: those
    /// belong to the index before, and are left out.
    #[test]
    fn changes_of_an_index_before_are_left_out() {
        let store = Store::temp();
        let mut state = index(2, 1_000);
        let mut base = None;
        save(&store, &mut base, &state);
        flip(&mut state, "Folder 0", 5);
        save(&store, &mut base, &state);
        let changes = store.dir().join(format!("{CHANGES}.bin"));
        let before = std::fs::read(&changes).unwrap();
        flip(&mut state, "Folder 0", 5);
        flip(&mut state, "Folder 0", 6);
        save(&store, &mut None, &state);
        std::fs::write(&changes, before).unwrap();
        assert_eq!(loaded(&store), all(&state));
        // And the next save after such a launch is not lost.
        let (mut state, mut base) = load(&store).unwrap();
        flip(&mut state, "Folder 1", 9);
        save(&store, &mut base, &state);
        assert_eq!(loaded(&store), all(&state));
    }

    /// Changes that cannot be read (a disk fault) leave the index as it was written whole,
    /// whose feed is behind what the lists have: they are listed afresh (`HistoryExpired`).
    #[test]
    fn unreadable_changes_leave_the_whole_index() {
        let store = Store::temp();
        let mut state = index(1, 2_000);
        let mut base = None;
        save(&store, &mut base, &state);
        let whole = all(&state);
        flip(&mut state, "Folder 0", 5);
        save(&store, &mut base, &state);
        std::fs::write(store.dir().join(format!("{CHANGES}.bin")), b"broken").unwrap();
        assert_eq!(loaded(&store), whole);
    }

    /// Another copy of Nimbra, an older version, or a cleared store: the index is written
    /// whole again, never only as changes of one that is not there.
    #[test]
    fn changes_are_only_written_beside_their_own_index() {
        let store = Store::temp();
        let mut state = index(1, 2_000);
        let mut base = None;
        save(&store, &mut base, &state);
        // An older version keeps it without an id.
        let mut older = serde_json::to_value(load(&store).unwrap().0).unwrap();
        older.as_object_mut().unwrap().remove("id");
        older["seq"] = 40.into();
        store.save(INDEX, &older).unwrap();
        assert_eq!(load(&store).unwrap().0.seq, 40);
        assert!(load(&store).unwrap().1.is_none());
        flip(&mut state, "Folder 0", 5);
        save(&store, &mut base, &state);
        assert_eq!(loaded(&store), all(&state));

        store.remove(INDEX);
        flip(&mut state, "Folder 0", 6);
        save(&store, &mut base, &state);
        assert_eq!(loaded(&store), all(&state));

        // Another account's.
        let other = Store::temp();
        flip(&mut state, "Folder 0", 7);
        save(&other, &mut base, &state);
        assert_eq!(loaded(&other), all(&state));
    }

    /// What was forgotten is not left behind in the index written before.
    #[test]
    fn an_index_mostly_forgotten_is_written_whole() {
        let store = Store::temp();
        let mut state = index(3, 1_000);
        let mut base = None;
        save(&store, &mut base, &state);
        let before = store.stamp(INDEX).unwrap().1;
        state.folders.retain(|name, _| name == "Folder 1");
        save(&store, &mut base, &state);
        assert!(store.stamp(INDEX).unwrap().1 < before / 2);
        assert_eq!(loaded(&store), all(&state));
    }

    /// A small mailbox's index is written whole each time, as before.
    #[test]
    fn a_small_index_is_always_whole() {
        let store = Store::temp();
        let mut state = index(1, 50);
        let mut base = None;
        for uid in 1..5 {
            flip(&mut state, "Folder 0", uid);
            save(&store, &mut base, &state);
            assert!(!store.has_record(CHANGES).unwrap());
            assert_eq!(all(&store.load::<State>(INDEX).unwrap()), all(&state));
        }
    }
}
