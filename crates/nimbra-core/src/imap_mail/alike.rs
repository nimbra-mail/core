//! What many messages have the same of (who wrote them, "to me", a set of labels), kept in
//! memory once for all of them: the index has an entry for every message of a mailbox,
//! hundreds of thousands in a large one.

use super::*;
use std::hash::Hash;
use std::ops::Deref;
use std::sync::{LazyLock, PoisonError};

/// A value shared by every entry with an equal one. Read, compared and stored as the value
/// itself. It never changes in place, as others have it too (`Alike::change`).
pub(super) struct Alike<T: Kind>(Arc<T>);

/// Who a message is to: the list is shared, and so is each person in it with other lists.
pub(super) type People = Alike<Vec<Alike<Person>>>;

/// A kind of value entries share, with the pool its values are in.
pub(super) trait Kind: Eq + Hash + Send + Sync + 'static {
    fn pool() -> &'static Mutex<Pool<Self>>
    where
        Self: Sized;

    /// Lets go of the room it has to grow, before it is kept.
    fn trim(&mut self) {}
}

/// The values in use, and some no longer used, until the next sweep.
pub(super) struct Pool<T> {
    values: HashSet<Arc<T>>,
    /// Those no entry has any more are dropped when it gets this large.
    sweep_at: usize,
}

/// The smallest pool worth a sweep.
const SWEEP: usize = 1024;

impl<T: Kind> Default for Pool<T> {
    fn default() -> Self {
        Pool {
            values: HashSet::new(),
            sweep_at: SWEEP,
        }
    }
}

impl<T: Kind> Pool<T> {
    fn sweep(&mut self) {
        self.values.retain(|kept| Arc::strong_count(kept) > 1);
        let room = self.values.len().saturating_mul(2);
        self.values.shrink_to(room);
        self.sweep_at = room.max(SWEEP);
    }

    fn share(&mut self, mut value: T) -> Arc<T> {
        if let Some(kept) = self.values.get(&value) {
            return kept.clone();
        }
        if self.values.len() >= self.sweep_at {
            self.sweep();
        }
        value.trim();
        let value = Arc::new(value);
        self.values.insert(value.clone());
        value
    }
}

fn sweep_kind<T: Kind>() {
    T::pool()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .sweep();
}

/// Drops values no entry holds any more from every pool, when an account's index goes.
pub(super) fn sweep() {
    // Recipient lists hold people, so sweep them before `Person`.
    sweep_kind::<Vec<Alike<Person>>>();
    sweep_kind::<Person>();
    sweep_kind::<String>();
    sweep_kind::<Vec<String>>();
}

impl Kind for Person {
    fn pool() -> &'static Mutex<Pool<Self>> {
        static POOL: LazyLock<Mutex<Pool<Person>>> = LazyLock::new(Mutex::default);
        &POOL
    }

    fn trim(&mut self) {
        self.name.shrink_to_fit();
        self.address.shrink_to_fit();
    }
}

impl Kind for Vec<Alike<Person>> {
    fn pool() -> &'static Mutex<Pool<Self>> {
        static POOL: LazyLock<Mutex<Pool<Vec<Alike<Person>>>>> = LazyLock::new(Mutex::default);
        &POOL
    }

    fn trim(&mut self) {
        self.shrink_to_fit();
    }
}

impl Kind for String {
    fn pool() -> &'static Mutex<Pool<Self>> {
        static POOL: LazyLock<Mutex<Pool<String>>> = LazyLock::new(Mutex::default);
        &POOL
    }

    fn trim(&mut self) {
        self.shrink_to_fit();
    }
}

impl Kind for Vec<String> {
    fn pool() -> &'static Mutex<Pool<Self>> {
        static POOL: LazyLock<Mutex<Pool<Vec<String>>>> = LazyLock::new(Mutex::default);
        &POOL
    }

    fn trim(&mut self) {
        self.shrink_to_fit();
        self.iter_mut().for_each(Kind::trim);
    }
}

impl<T: Kind> From<T> for Alike<T> {
    fn from(value: T) -> Self {
        let mut pool = T::pool().lock().unwrap_or_else(PoisonError::into_inner);
        Alike(pool.share(value))
    }
}

impl<T: Kind + FromIterator<A>, A> FromIterator<A> for Alike<T> {
    fn from_iter<I: IntoIterator<Item = A>>(iter: I) -> Self {
        iter.into_iter().collect::<T>().into()
    }
}

impl From<Vec<Person>> for People {
    fn from(people: Vec<Person>) -> Self {
        people.into_iter().map(Alike::from).collect()
    }
}

impl<T: Kind + Clone> Alike<T> {
    /// Takes the value `change` makes of this one. The other entries keep theirs.
    pub(super) fn change(&mut self, change: impl FnOnce(&mut T)) {
        let mut value = T::clone(self);
        change(&mut value);
        *self = value.into();
    }
}

impl<T: Kind + Default> Default for Alike<T> {
    fn default() -> Self {
        T::default().into()
    }
}

impl<T: Kind> Clone for Alike<T> {
    fn clone(&self) -> Self {
        Alike(self.0.clone())
    }
}

impl<T: Kind> Deref for Alike<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Kind> PartialEq for Alike<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl<T: Kind> Eq for Alike<T> {}

impl<T: Kind> Hash for Alike<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl<T: Kind + std::fmt::Debug> std::fmt::Debug for Alike<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl<'a, T: Kind> IntoIterator for &'a Alike<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;
    fn into_iter(self) -> Self::IntoIter {
        (&*self.0).into_iter()
    }
}

impl<T: Kind + Serialize> Serialize for Alike<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de, T: Kind + Deserialize<'de>> Deserialize<'de> for Alike<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(name: &str) -> Person {
        Person {
            name: name.into(),
            address: format!("{name}@example.com"),
        }
    }

    #[test]
    fn equal_values_are_kept_once_read_from_disk_too() {
        let one: People = vec![person("alike-ana"), person("alike-ben")].into();
        let other: People = vec![person("alike-ana"), person("alike-ben")].into();
        let json = serde_json::to_string(&one).unwrap();
        assert_eq!(json, serde_json::to_string(&*one).unwrap());
        let read: People = serde_json::from_str(&json).unwrap();
        assert!(Arc::ptr_eq(&one.0, &other.0) && Arc::ptr_eq(&one.0, &read.0));
        let apart: People = vec![person("alike-ana")].into();
        assert!(one != apart && Arc::ptr_eq(&one[0].0, &apart[0].0));
    }

    #[test]
    fn a_change_to_one_entrys_labels_leaves_the_others() {
        let mut one: Alike<Vec<String>> = vec!["INBOX".into(), "alike-work".into()].into();
        let other = one.clone();
        one.change(|labels| labels.retain(|label| label != "INBOX"));
        assert_eq!(*one, ["alike-work"]);
        assert_eq!(*other, ["INBOX", "alike-work"]);
    }

    #[test]
    fn values_no_entry_has_any_more_are_let_go() {
        let mut pool = Pool::default();
        let used = pool.share("used".to_string());
        for n in 0..SWEEP * 10 {
            pool.share(format!("gone {n}"));
        }
        assert!(pool.values.len() <= SWEEP);
        assert!(Arc::ptr_eq(&used, &pool.share("used".to_string())));
    }

    #[test]
    fn sweep_drops_people_only_held_by_dropped_lists() {
        let gone: People = vec![person("alike-sweep-gone")].into();
        let kept: People = vec![person("alike-sweep-kept")].into();
        let domain: Alike<String> = "alike-sweep-gone.example".to_string().into();
        let labels: Alike<Vec<String>> = vec!["alike-sweep-gone".to_string()].into();
        assert_eq!(Arc::strong_count(&gone.0), 2);
        assert_eq!(Arc::strong_count(&gone[0].0), 2);
        let gone_list = Arc::downgrade(&gone.0);
        let gone_person = Arc::downgrade(&gone[0].0);
        let gone_domain = Arc::downgrade(&domain.0);
        let gone_labels = Arc::downgrade(&labels.0);
        drop((gone, domain, labels));

        sweep();
        assert!(gone_list.upgrade().is_none());
        assert!(gone_person.upgrade().is_none());
        assert!(gone_domain.upgrade().is_none());
        assert!(gone_labels.upgrade().is_none());
        assert_eq!(Arc::strong_count(&kept.0), 2);
        assert_eq!(Arc::strong_count(&kept[0].0), 2);
    }
}
