//! An event's reminders where a provider keeps several of them, as Google and Zoho do. The
//! app shows and changes one, the last before the event: the others stay as they are.

use serde_json::{Value, json};

/// How a provider writes a list of them.
pub(super) struct Way {
    /// The field that says how the user is told, `popup` for a notification.
    pub kind: &'static str,
    /// How long before the event one is, in minutes. `None` for one that is not before it.
    pub before: fn(&Value) -> Option<u32>,
    /// That long before, as its `minutes` say it.
    pub minutes: fn(u32) -> Value,
}

impl Way {
    /// The one shown: how long before the event the last of `list` is.
    pub fn shown(&self, list: &Value) -> Option<u32> {
        all(list).iter().filter_map(self.before).min()
    }

    /// `list` with the one shown at `chosen`, told the way it was: an email stays an email. The
    /// first of a list is a notification. With none chosen, none is left: another would still
    /// go off.
    pub fn with(&self, list: &Value, chosen: Option<u32>) -> Vec<Value> {
        let Some(minutes) = chosen else {
            return Vec::new();
        };
        let list = all(list);
        // An email at the same time as the notification is another reminder.
        let last = (0..list.len())
            .filter_map(|i| Some(((self.before)(&list[i])?, !self.is_popup(&list[i]), i)))
            .min();
        let last = last.map(|(_, _, i)| i);
        let mut moved = match last {
            Some(i) => list[i].clone(),
            None => json!({self.kind: "popup"}),
        };
        moved["minutes"] = (self.minutes)(minutes);
        let others = list.iter().enumerate().filter(|(i, one)| {
            let is_same = one[self.kind] == moved[self.kind] && (self.before)(one) == chosen;
            last != Some(*i) && !is_same
        });
        let others = others.map(|(_, one)| one.clone());
        let others: Vec<Value> = others.collect();
        std::iter::once(moved).chain(others).collect()
    }

    /// Whether `list` already has `chosen` in place of `was`: the change was made and its
    /// answer lost. The one shown may be another by then, that was before it.
    pub fn is_made(&self, list: &Value, was: Option<u32>, chosen: Option<u32>) -> bool {
        let list = all(list);
        let has = |one: &Value| (self.before)(one) == chosen;
        chosen.is_some()
            && chosen != was
            && list.iter().any(has)
            && !list
                .iter()
                .any(|one| was.is_some() && (self.before)(one) == was)
    }

    fn is_popup(&self, one: &Value) -> bool {
        one[self.kind] == "popup"
    }
}

fn all(list: &Value) -> &[Value] {
    list.as_array().map_or(&[], Vec::as_slice)
}
