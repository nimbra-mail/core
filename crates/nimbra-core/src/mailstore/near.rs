//! What a search finds beside the words as they were typed. The index only knows words by
//! their start: "invoices" is not "invoice" to it, "super nova" not "supernova", and a slip
//! of the finger finds nothing. Always looked for: a word without its plural ending, two
//! words written as one and one as two, and files by their names. With few conversations
//! found by then: words with the one typed inside them, and with none, those a letter or two
//! away. All of it from the index as it is: its words are listed once, and kept (`Words`).

use super::{Found, Query, Result, What, get_value, locked, now_ms, set_value};
use crate::contacts::fold;
use rusqlite::{Connection, Transaction};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Fewer conversations than this found: words with those typed inside them are looked for.
const FEW: usize = 10;
/// The most words found inside or near a typed one: those closest to it in length.
const MOST_NEAR: usize = 40;
/// The longest word of the index looked at: past it they are codes and links.
const LONGEST: usize = 40;
/// The longest word looked for as two: a phrase for each place it can be cut in.
const LONGEST_CUT: usize = 30;
/// The shortest typed word looked for inside the index's, or a slip away from them.
const SHORTEST: usize = 4;
/// How long the index's words are gone by once read, unless much mail was kept since
/// (`Words::stand`): its own are found as typed, not yet when misspelt.
const STANDS_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// The longest word with a digit gone by: past it they are the codes of links, most of the
/// index's words and nothing anyone types.
const LONGEST_CODE: usize = 14;
/// The state key of when the words kept (`keep_words`) were read, and of how much mail.
const WORDS_READ: &str = "near_words_read";

/// The index's own list of its words (`fts5vocab`), made for each connection before it only
/// reads. Nothing is written to the file.
pub(super) fn list_words(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE VIRTUAL TABLE temp.search_words USING fts5vocab('main', 'search', 'row');",
    )
}

/// Where the index's words are kept once read. Not a schema change: older versions do not
/// name it.
pub(super) fn keep_words(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS near_words (length INTEGER PRIMARY KEY, words TEXT NOT NULL);",
    )
}

/// The index's words, in memory. The index is gone through whole to list them, seconds in a
/// mailbox of 80,000 conversations: they are kept in the database too, and read from there.
pub(super) struct Words {
    /// Those of each length (in letters), in order, each after a line break and before one.
    by_length: Vec<String>,
    /// When they were read from the index, and how many threads were kept then.
    read: (i64, i64),
    /// In the database as they are here.
    kept: AtomicBool,
}

/// An account's, once a search needed them, until its database is quiet (`release_memory`).
pub(super) type KeptWords = Mutex<Option<Arc<Words>>>;

impl Words {
    fn read(db: &Connection, threads: i64) -> Result<Words> {
        let mut by_length = vec![String::from("\n"); LONGEST + 1];
        let mut words = db.prepare_cached("SELECT term FROM temp.search_words")?;
        let mut words = words.query([])?;
        while let Some(row) = words.next()? {
            let word = row.get_ref(0)?.as_str()?;
            let length = if word.is_ascii() {
                word.len()
            } else {
                word.chars().count()
            };
            let code = || length > LONGEST_CODE && word.bytes().any(|b| b.is_ascii_digit());
            if (SHORTEST - 1..=LONGEST).contains(&length) && !word.contains('\n') && !code() {
                by_length[length].push_str(word);
                by_length[length].push('\n');
            }
        }
        Ok(Words {
            by_length,
            read: (now_ms(), threads),
            kept: AtomicBool::new(false),
        })
    }

    /// Those in the database, if any still stand.
    fn stored(db: &Connection, threads: i64) -> Result<Option<Words>> {
        let Some(read) = get_value(db, WORDS_READ)?.filter(|read| Self::stand(*read, threads))
        else {
            return Ok(None);
        };
        let mut by_length = vec![String::from("\n"); LONGEST + 1];
        let mut words = db.prepare_cached("SELECT length, words FROM near_words")?;
        let mut words = words.query([])?;
        while let Some(row) = words.next()? {
            let length = usize::try_from(row.get::<_, i64>(0)?).unwrap_or(usize::MAX);
            if let Some(kept) = by_length.get_mut(length) {
                *kept = row.get(1)?;
            }
        }
        Ok(Some(Words {
            by_length,
            read,
            kept: AtomicBool::new(true),
        }))
    }

    /// Whether words read then, of so many threads, still do: not for ever, nor once a
    /// quarter more mail is kept, as while a mailbox is being downloaded.
    fn stand((at, of): (i64, i64), threads: i64) -> bool {
        (0..STANDS_MS).contains(&(now_ms() - at)) && threads <= of + of / 4 + 10
    }

    /// Those in memory, else in the database, else read now. Not given up on half way, and
    /// one read at a time: the search for the next key waits for them, and has them.
    fn of(db: &Connection, kept: &KeptWords) -> Result<Arc<Words>> {
        let mut kept = locked(kept);
        let threads = db
            .prepare_cached("SELECT count(*) FROM threads")?
            .query_row([], |row| row.get(0))?;
        if let Some(words) = kept.as_ref().filter(|w| Self::stand(w.read, threads)) {
            return Ok(words.clone());
        }
        let words = Arc::new(match Self::stored(db, threads)? {
            Some(words) => words,
            None => Self::read(db, threads)?,
        });
        *kept = Some(words.clone());
        Ok(words)
    }

    /// Whether they are still to be kept (`keep`), told once.
    pub(super) fn unkept(&self) -> bool {
        !self.kept.swap(true, Ordering::Relaxed)
    }

    pub(super) fn keep(&self, tx: &Transaction) -> Result<()> {
        let mut put =
            tx.prepare_cached("INSERT OR REPLACE INTO near_words (length, words) VALUES (?1, ?2)")?;
        for (length, words) in (0_i64..).zip(&self.by_length) {
            put.execute((length, words))?;
        }
        set_value(tx, WORDS_READ, &self.read)
    }

    /// The shortest words with `typed` inside them, past their start (its own search finds
    /// those that start so). None when there is no word with it at all.
    fn around(&self, typed: &str, length: usize) -> Option<Vec<String>> {
        let mut found = Vec::new();
        let mut known = false;
        for words in self.by_length.iter().skip(length) {
            let mut from = 0;
            while let Some(at) = words[from..].find(typed).map(|at| from + at) {
                let start = words[..at].rfind('\n').map_or(0, |n| n + 1);
                let end = words[at..].find('\n').map_or(words.len(), |n| at + n);
                if start == at {
                    known = true;
                } else {
                    found.push(words[start..end].to_string());
                    if found.len() == MOST_NEAR {
                        return Some(found);
                    }
                }
                from = end;
            }
        }
        (known || !found.is_empty()).then_some(found)
    }

    /// The words the fewest slips away from `typed`.
    fn slipped(&self, typed: &[char]) -> Vec<String> {
        let mut most = slips_for(typed);
        let mut found = Vec::new();
        if most == 0 {
            return found;
        }
        // Those of its own length first: a nearer one leaves fewer to look at.
        let lengths =
            (0..=most).flat_map(|n| [typed.len().checked_sub(n), typed.len().checked_add(n)]);
        let mut looked = HashSet::new();
        for length in lengths.flatten().filter(|n| *n <= LONGEST) {
            if !looked.insert(length) || typed.len().abs_diff(length) > most {
                continue;
            }
            for word in self.by_length[length].split('\n').filter(|w| !w.is_empty()) {
                if let Some(n) = slips_between(typed, word, most) {
                    // The nearest alone: two letters away only when none is one away.
                    if n < most {
                        found.clear();
                        most = n;
                    }
                    found.push(word.to_string());
                }
            }
        }
        found.sort_by_key(|word| word.len());
        found.truncate(MOST_NEAR);
        found
    }
}

fn quoted(word: &str) -> String {
    format!("\"{}\"", word.replace('"', "\"\""))
}

/// A search's words, as looked for: any of `others` for each beside it.
#[derive(Default)]
pub(super) struct Near {
    /// By the word as typed, pieces of an FTS5 query.
    others: Vec<(String, Vec<String>)>,
}

impl Near {
    /// The FTS5 query of `text` (`exact`) or of what is near it.
    pub(super) fn or(&self, text: &str, exact: String) -> String {
        match self.others.iter().find(|(word, _)| word == text) {
            Some((_, others)) if !others.is_empty() => {
                format!("({exact} OR {})", others.join(" OR "))
            }
            _ => exact,
        }
    }

    fn add(&mut self, text: &str, other: String) {
        match self.others.iter_mut().find(|(word, _)| word == text) {
            Some((_, others)) if others.contains(&other) => {}
            Some((_, others)) => others.push(other),
            None => self.others.push((text.to_string(), vec![other])),
        }
    }

    /// Other ways to write the words typed.
    fn written(texts: &[&str]) -> Near {
        let mut near = Near::default();
        for text in texts {
            let word = fold(text);
            // Two words written as one ("supernova" for "super-nova"), and one as two.
            let parts: Vec<&str> = word.split(['-', '.', '_', '\'', '’']).collect();
            if parts.len() > 1 && parts.iter().all(|p| p.len() > 1 && is_word(p)) {
                near.add(text, format!("{}*", quoted(&parts.concat())));
            }
            if !is_word(&word) {
                continue;
            }
            if let Some(one) = singular(&word) {
                near.add(text, quoted(one));
            }
            if word.chars().count() > LONGEST_CUT {
                continue;
            }
            for (at, _) in word.char_indices() {
                let (left, right) = word.split_at(at);
                if left.chars().count() >= 3 && right.chars().count() >= 3 {
                    near.add(text, quoted(&format!("{left} {right}")));
                }
            }
        }
        for pair in texts.windows(2) {
            let (left, right) = (fold(pair[0]), fold(pair[1]));
            let long = |word: &str| is_word(word) && word.chars().count() >= 3;
            if long(&left) && long(&right) {
                let one = format!("{}*", quoted(&format!("{left}{right}")));
                near.add(pair[0], one.clone());
                near.add(pair[1], one);
            }
        }
        near
    }

    /// Adds the index's words with one typed inside them and, for one it has nothing of,
    /// those a slip away from it.
    fn add_from_index(&mut self, words: &Words, texts: &[&str]) -> Result<()> {
        for text in texts {
            let typed = fold(text);
            let letters: Vec<char> = typed.chars().collect();
            let near = words
                .around(&typed, letters.len())
                .unwrap_or_else(|| words.slipped(&letters));
            for word in near {
                self.add(text, quoted(&word));
            }
            crate::quota::go_on()?;
        }
        Ok(())
    }
}

/// `matching` with what is near its words, and the rows with a file named so.
pub(super) fn widened(
    db: &Connection,
    kept: &KeptWords,
    query: &Query,
    matching: Found,
) -> Result<Found> {
    let Found::Words { words, .. } = &matching else {
        return Ok(matching);
    };
    // A phrase is searched as it is.
    let one = |text: &str| !text.contains(char::is_whitespace);
    let mut texts: Vec<&str> = Vec::new();
    // The people and subject words are settled by each row, which has them as typed.
    let mut within: Vec<&str> = Vec::new();
    for group in &query.groups {
        for term in group.0.iter().filter(|term| !term.not) {
            match &term.what {
                What::Text(text) if one(text) && !texts.contains(&text.as_str()) => {
                    texts.push(text);
                }
                What::From(v) | What::To(v) | What::Cc(v) | What::Subject(v)
                    if one(v) && !within.contains(&v.as_str()) =>
                {
                    within.push(v);
                }
                _ => {}
            }
        }
    }
    if texts.is_empty() && within.is_empty() {
        return Ok(matching);
    }
    texts.truncate(super::SEARCH_WORDS);
    // Words of an `OR` are not beside each other: none are joined.
    let beside = query.groups.iter().all(|group| group.0.len() == 1);
    let mut near = if beside {
        Near::written(&texts)
    } else {
        let mut near = Near::default();
        for text in &texts {
            near.others.extend(Near::written(&[text]).others);
        }
        near
    };
    let named = rows_with_files(db, query)?;
    let asked = |near: &Near| super::fts_query(query, near).map(|(words, _)| words);
    let mut words = asked(&near).unwrap_or_else(|| words.clone());
    // How many the index has, up to `most`.
    let count = |words: &str, most: usize| -> Result<usize> {
        let count: i64 = db
            .prepare_cached(
                "SELECT count(*) FROM (SELECT 1 FROM search WHERE search MATCH ?1 LIMIT ?2)",
            )?
            .query_row((words, most as i64), |row| row.get(0))?;
        Ok(count as usize)
    };
    let found = count(&words, FEW)? + named.len();
    if found < FEW {
        crate::quota::go_on()?;
        for text in within {
            if !texts.contains(&text) {
                texts.push(text);
            }
        }
        // An address, or a word too short or too long, has none near it.
        texts.retain(|text| may_be_near(&fold(text)));
        texts.truncate(super::SEARCH_WORDS);
        if !texts.is_empty() {
            near.add_from_index(&*Words::of(db, kept)?, &texts)?;
        }
        if let Some(wider) = asked(&near)
            // What was typed stays on the first page: listed by date, it would be lost among
            // more than that.
            && (found == 0 || count(&wider, crate::listing::PAGE + 1)? <= crate::listing::PAGE)
        {
            words = wider;
        }
    }
    Ok(Found::Words { words, named })
}

/// The rows with a file whose name has every word searched for. None for a search that
/// leaves words out, or has an `OR`: only the index settles those.
fn rows_with_files(db: &Connection, query: &Query) -> Result<Vec<i64>> {
    let mut asked = Vec::new();
    for group in &query.groups {
        match group.0.as_slice() {
            [term] => match &term.what {
                What::Text(text) if !term.not => asked.push(fold(text)),
                What::Text(_) | What::Word(_) | What::With(_) => return Ok(Vec::new()),
                // What narrows the index beside words is settled by each row.
                _ => {}
            },
            _ => return Ok(Vec::new()),
        }
    }
    if asked.is_empty() {
        return Ok(Vec::new());
    }
    // Their names are kept with their accents. From an index of their own (`keep_files`).
    let mut names = db.prepare_cached("SELECT name_folded, thread FROM files")?;
    let mut names = names.query([])?;
    let mut rows = HashSet::new();
    let mut read = 0_usize;
    while let Some(file) = names.next()? {
        read += 1;
        if read.is_multiple_of(4096) {
            crate::quota::go_on()?;
        }
        if is_named(&fold(file.get_ref(0)?.as_str()?), &asked) {
            rows.insert(file.get(1)?);
        }
    }
    Ok(rows.into_iter().collect())
}

/// Whether a file's name (`fold`ed) has every word `asked`: where one of its own words starts
/// or, from five letters on, anywhere. Its extension counts beside another word, never alone:
/// "pdf" is no search for every PDF.
fn is_named(name: &str, asked: &[String]) -> bool {
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, extension),
        _ => (name, ""),
    };
    // A picture of the message's own ("image001.png"), as mail programs name them.
    let own = stem
        .strip_prefix("image")
        .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()));
    if own {
        return false;
    }
    let in_stem = |word: &String| {
        crate::query::starts_a_word(stem, word)
            || word.chars().count() > 4 && stem.contains(word.as_str())
    };
    asked.iter().any(in_stem) && asked.iter().all(|word| in_stem(word) || word == extension)
}

/// Whether the index's words are looked through for those near `word`.
fn may_be_near(word: &str) -> bool {
    is_word(word) && (SHORTEST..=LONGEST).contains(&word.chars().count())
}

fn is_word(word: &str) -> bool {
    !word.is_empty() && word.chars().all(char::is_alphanumeric)
}

/// `word` without its plural ending, when it is long enough to have one.
fn singular(word: &str) -> Option<&str> {
    let one = word.strip_suffix(['s', 'x'])?;
    (one.chars().count() >= 4 && one.chars().all(char::is_alphabetic)).then_some(one)
}

/// How many slips a word this long is allowed: none in a short one or a number, where
/// another is another word.
fn slips_for(word: &[char]) -> usize {
    match word.len() {
        _ if !word.iter().all(|c| c.is_alphabetic()) => 0,
        0..5 => 0,
        5..9 => 1,
        _ => 2,
    }
}

/// How many letters are added, left out, changed or swapped with the next between `typed`
/// and `word`. None past `most`.
fn slips_between(typed: &[char], word: &str, most: usize) -> Option<usize> {
    // Asked of every word there is: most are not of its length.
    let length = if word.is_ascii() {
        word.len()
    } else {
        word.chars().count()
    };
    if length > LONGEST || typed.len().abs_diff(length) > most {
        return None;
    }
    let mut letters = ['\0'; LONGEST];
    for (letter, c) in letters.iter_mut().zip(word.chars()) {
        *letter = c;
    }
    let word = &letters[..length];
    let mut before = [0; LONGEST + 1];
    let mut last: [usize; LONGEST + 1] = std::array::from_fn(|n| n);
    for (i, a) in typed.iter().enumerate() {
        let mut row = [0; LONGEST + 1];
        row[0] = i + 1;
        let mut least_yet = row[0];
        for (j, b) in word.iter().enumerate() {
            let mut least = (last[j] + usize::from(a != b))
                .min(last[j + 1] + 1)
                .min(row[j] + 1);
            if i > 0 && j > 0 && *a == word[j - 1] && typed[i - 1] == *b {
                least = least.min(before[j - 1] + 1);
            }
            row[j + 1] = least;
            least_yet = least_yet.min(least);
        }
        if least_yet > most {
            return None;
        }
        before = std::mem::replace(&mut last, row);
    }
    Some(last[length]).filter(|n| *n <= most)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slips(typed: &str, word: &str) -> Option<usize> {
        slips_between(&typed.chars().collect::<Vec<_>>(), word, 2)
    }

    #[test]
    fn slips_are_counted() {
        assert_eq!(slips("facture", "facture"), Some(0));
        assert_eq!(slips("facutre", "facture"), Some(1), "swapped");
        assert_eq!(slips("factre", "facture"), Some(1), "left out");
        assert_eq!(slips("faccture", "facture"), Some(1), "added");
        assert_eq!(slips("fadture", "facture"), Some(1), "changed");
        assert_eq!(slips("voiture", "facture"), None);
        assert_eq!(slips("facture", "factures2026"), None);
    }

    #[test]
    fn short_words_and_numbers_allow_none() {
        let allowed = |word: &str| slips_for(&word.chars().collect::<Vec<_>>());
        assert_eq!(allowed("lots"), 0);
        assert_eq!(allowed("fa12345"), 0);
        assert_eq!(allowed("devis"), 1);
        assert_eq!(allowed("programme"), 2);
    }

    #[test]
    fn a_file_is_named_by_the_start_of_its_words() {
        let named = |name: &str, asked: &str| {
            let asked: Vec<String> = asked.split(' ').map(fold).collect();
            is_named(&fold(name), &asked)
        };
        assert!(named("Devis_R\u{e9}sidence-2026.pdf", "devis residence"));
        assert!(named("Devis_R\u{e9}sidence-2026.pdf", "devis pdf"));
        assert!(!named("Devis_R\u{e9}sidence-2026.pdf", "pdf"));
        assert!(!named("page1.png", "age"));
        assert!(!named("image001.png", "image"));
        assert!(named("FA0012345.pdf", "12345"));
        assert!(named("notes", "notes"));
    }
}
