//! When people the user invites are busy, and never what they do then: their provider is asked
//! for the times alone. What it does not say is not known (`Seen::Hidden`, `Seen::Unread`),
//! which is never the same as free.

use anyhow::Result;
use chrono::{DateTime, Utc};

/// From when until when.
pub type Span = (DateTime<Utc>, DateTime<Utc>);

/// What the provider says of one person's time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen {
    /// Busy then, and free otherwise: in order, apart from each other, and within what was
    /// asked.
    Busy(Vec<Span>),
    /// The user may not see it, or the provider does not know this person.
    Hidden,
    /// It could not be read this time.
    Unread,
}

impl Seen {
    /// `Unread` when a time could not be read: the person would look free then.
    pub(super) fn of(times: impl IntoIterator<Item = Option<Span>>, asked: Span) -> Self {
        let times: Option<Vec<Span>> = times.into_iter().collect();
        times.map_or(Seen::Unread, |times| Seen::Busy(joined(times, asked)))
    }
}

/// `times` in order, those that touch made one, and nothing outside `asked`.
fn joined(times: Vec<Span>, (first, last): Span) -> Vec<Span> {
    let mut times: Vec<Span> = times
        .into_iter()
        .map(|(from, to)| (from.max(first), to.min(last)))
        .filter(|(from, to)| from < to)
        .collect();
    times.sort();
    let mut joined: Vec<Span> = Vec::new();
    for (from, to) in times {
        match joined.last_mut() {
            Some((_, end)) if from <= *end => *end = to.max(*end),
            _ => joined.push((from, to)),
        }
    }
    joined
}

/// Asks for `people` by groups of `most`, each answered in its order.
pub(super) fn by_groups(
    people: &[String],
    most: usize,
    ask: impl Fn(&[String]) -> Result<Vec<Seen>>,
) -> Result<Vec<Seen>> {
    let mut seen = Vec::with_capacity(people.len());
    for group in people.chunks(most) {
        let mut said = ask(group)?;
        said.resize(group.len(), Seen::Unread);
        seen.extend(said);
    }
    Ok(seen)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    /// The two weeks the tests ask about.
    pub fn asked() -> Span {
        (at("2026-12-21T00:00:00Z"), at("2027-01-04T00:00:00Z"))
    }

    #[test]
    fn times_are_joined_and_kept_to_what_was_asked() {
        let day = |from: &str, to: &str| {
            let at = |hour: &str| at(&format!("2026-12-21T{hour}:00Z"));
            Some((at(from), at(to)))
        };
        let before = Some((at("2026-12-20T22:00:00Z"), at("2026-12-21T01:00:00Z")));
        let seen = Seen::of(
            [
                day("14:00", "15:00"),
                day("09:00", "10:00"),
                day("10:00", "10:30"),
                day("09:15", "09:30"),
                day("11:00", "11:00"),
                before,
            ],
            asked(),
        );
        let expected = [
            day("00:00", "01:00"),
            day("09:00", "10:30"),
            day("14:00", "15:00"),
        ];
        assert_eq!(seen, Seen::Busy(expected.into_iter().flatten().collect()));
    }

    #[test]
    fn a_time_that_cannot_be_read_makes_nobody_free() {
        assert_eq!(Seen::of([None], asked()), Seen::Unread);
        assert_eq!(Seen::of([], asked()), Seen::Busy(Vec::new()));
        let two = ["a".to_string(), "b".to_string()];
        let one = by_groups(&two, 2, |_| Ok(vec![Seen::Hidden])).unwrap();
        assert_eq!(one, [Seen::Hidden, Seen::Unread]);
    }
}
