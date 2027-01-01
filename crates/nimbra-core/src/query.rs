//! Search words as Gmail has them, read once for every kind of account: `from:`, `to:`,
//! `cc:`, `bcc:`, `with:`, `subject:`, `in:` (or `label:`), `is:read`, `is:unread`,
//! `is:starred` (or `is:pinned`), `has:attachment`, `filename:`, `before:`, `after:` (or
//! `since:`), `older_than:`, `newer_than:`, `list:`, `deliveredto:`, `larger:` (or
//! `size:`) and `smaller:` (`10M`, `500K`), plain words, `+word` (that word whole) and
//! "exact phrases", `-` before any of them to leave it out, and `OR` between two to find
//! either. Everything else next to each other must all match. `( )` keeps words together
//! and `{ }` finds any of them, a key before either going to each word in it
//! (`subject:(a b)`, `-{a b}`).
//!
//! A `Query` is what was typed, read: each provider asks its server in its own words
//! (`gmail` here, `imap_mail`, `jmap`), the kept mail is searched with its index
//! (`mailstore`), and a row in memory can be tested (`matches`). Its `Display` is the
//! typed search written the one way every reader takes, dates as `2026-03-15` (`DateWords`
//! reads them in the app's language too).
//!
//! What only Gmail can answer (`label:` aside, `category:`, `is:important`...)
//! is kept as typed for Gmail and left out elsewhere: a search there finds more, never less.

use anyhow::{Result, anyhow, bail};
use chrono::NaiveDate;
use std::fmt;

use crate::listing::Row;

/// The longest search, in bytes. Flat searches written out for an IMAP server stay within
/// the 8192 a command should have at most (RFC 7162 4); expanded queries past that are
/// refused with `TOO_LONG`.
pub const MAX_LEN: usize = 2000;

/// What a search past `MAX_LEN`, or one that grows past a server's command limit, says.
pub(crate) const TOO_LONG: &str = "This search is too long. Use fewer words or conditions.";

/// A search: every group must match.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub groups: Vec<Group>,
}

/// Terms joined by `OR`: any one of them matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group(pub Vec<Term>);

/// One search word, or (`not`) one that must not match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Term {
    pub not: bool,
    pub what: What,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    /// A word, or a phrase (with spaces), anywhere in the message.
    Text(String),
    From(String),
    To(String),
    Cc(String),
    Bcc(String),
    /// Mail from, to or copied to one address.
    With(String),
    Subject(String),
    In(Place),
    Is(Flag),
    Attachment,
    Filename(String),
    /// Before that day began.
    Before(When),
    /// On that day or after.
    Since(When),
    /// That word whole (`+word`), not one it starts.
    Word(String),
    /// Mail from a mailing list, by its List-Id (`list:news@example.com` finds
    /// `news.example.com` too).
    List(String),
    /// Delivered to an address, as its Delivered-To (or X-Original-To) header says.
    DeliveredTo(String),
    /// Larger than this many bytes.
    Larger(u64),
    /// Smaller than this many bytes.
    Smaller(u64),
    /// A word only Gmail answers, as typed.
    Gmail(String),
}

/// A mailbox, by what it is or by the name of a folder or label ("Work/Clients").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Spam,
    /// What is in no other mailbox (Gmail's archive): `in:done` or `in:archive`.
    Done,
    /// Every mailbox, Spam and Trash too.
    Anywhere,
    Named(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flag {
    Read,
    Unread,
    Starred,
}

/// A day: as written, or (`Ago`) counted back from today, as `newer_than:7d` does, so a
/// search kept for later still means the last week.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    Day(NaiveDate),
    /// A count of days (d), weeks (w), months (m) or years (y).
    Ago(u32, char),
}

impl When {
    pub fn day(self, today: NaiveDate) -> Option<NaiveDate> {
        match self {
            When::Day(day) => Some(day),
            When::Ago(n, 'd') => today.checked_sub_days(chrono::Days::new(n.into())),
            When::Ago(n, 'w') => today.checked_sub_days(chrono::Days::new(u64::from(n) * 7)),
            When::Ago(n, 'm') => today.checked_sub_months(chrono::Months::new(n)),
            When::Ago(n, 'y') => today.checked_sub_months(chrono::Months::new(n.checked_mul(12)?)),
            When::Ago(..) => None,
        }
    }
}

/// How dates are read: month names (English always, and the app's language), and whether
/// 3/4/2026 is the 3rd of April (`day_first`) or March 4th.
#[derive(Clone, Debug)]
pub struct DateWords {
    months: Vec<(String, u32)>,
    day_first: bool,
}

const ENGLISH_MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

impl Default for DateWords {
    fn default() -> Self {
        DateWords::new([], false)
    }
}

impl DateWords {
    /// English month names and `names` (each with its month, 1 to 12: full and short
    /// forms, any case).
    pub fn new(names: impl IntoIterator<Item = (String, u32)>, day_first: bool) -> Self {
        let mut months: Vec<(String, u32)> = ENGLISH_MONTHS
            .iter()
            .zip(1..)
            .map(|(name, month)| (name.to_string(), month))
            .collect();
        for (name, month) in names {
            let name = name.trim().trim_end_matches('.').to_lowercase();
            if !name.is_empty() && (1..=12).contains(&month) {
                months.push((name, month));
            }
        }
        DateWords { months, day_first }
    }

    /// The month a word names: a name, or the start of one (three letters or more) that
    /// is of one month only.
    fn month(&self, word: &str) -> Option<u32> {
        let word = word.trim_end_matches('.').to_lowercase();
        if let Some((_, month)) = self.months.iter().find(|(name, _)| *name == word) {
            return Some(*month);
        }
        if word.chars().count() < 3 {
            return None;
        }
        let mut found = self
            .months
            .iter()
            .filter(|(name, _)| name.starts_with(&word))
            .map(|(_, month)| *month);
        let first = found.next()?;
        found.all(|m| m == first).then_some(first)
    }

    /// The first day of what `value` names: a year (2026), a month (2026-03, March 2026,
    /// 3/2026), a day (2026-03-15, 2026/3/15, 15 March 2026, March 15 2026, 15/3/2026 or
    /// 3/15/2026 as `day_first` has it, 2026年3月15日), or today or yesterday.
    pub fn date(&self, value: &str) -> Option<When> {
        let value = value.trim().to_lowercase();
        match value.as_str() {
            "today" => return Some(When::Ago(0, 'd')),
            "yesterday" => return Some(When::Ago(1, 'd')),
            _ => {}
        }
        if let Some(ago) = ago(&value) {
            return Some(ago);
        }
        enum Part {
            Number(u32, usize),
            Month(u32),
        }
        let mut parts = Vec::new();
        let separator = |c: char| !c.is_alphanumeric() || "年月日년월일".contains(c);
        for word in value.split(separator).filter(|w| !w.is_empty()) {
            // "15mar2026": digits and letters apart.
            let mut rest = word;
            while !rest.is_empty() {
                let digits = rest.chars().next()?.is_ascii_digit();
                let end = rest
                    .find(|c: char| c.is_ascii_digit() != digits)
                    .unwrap_or(rest.len());
                let (piece, after) = rest.split_at(end);
                parts.push(if digits {
                    Part::Number(piece.parse().ok()?, piece.len())
                } else {
                    Part::Month(self.month(piece)?)
                });
                rest = after;
            }
        }
        let year = |n: u32, len: usize| (len == 4).then_some(n as i32);
        let day = |y: i32, m: u32, d: u32| NaiveDate::from_ymd_opt(y, m, d).map(When::Day);
        use Part::*;
        match parts.as_slice() {
            [Number(y, 4)] => day(year(*y, 4)?, 1, 1),
            [Number(y, 4), Number(m, _)] | [Number(m, 1 | 2), Number(y, 4)] => {
                day(*y as i32, *m, 1)
            }
            [Number(y, 4), Month(m)] | [Month(m), Number(y, 4)] => day(*y as i32, *m, 1),
            [Number(y, 4), Number(m, _), Number(d, _)]
            | [Number(y, 4), Month(m), Number(d, _)]
            | [Number(d, 1 | 2), Month(m), Number(y, 4)]
            | [Month(m), Number(d, 1 | 2), Number(y, 4)] => day(*y as i32, *m, *d),
            [Number(a, 1 | 2), Number(b, 1 | 2), Number(y, 4)] => {
                let (d, m) = if *a > 12 || (*b <= 12 && self.day_first) {
                    (*a, *b)
                } else {
                    (*b, *a)
                };
                day(*y as i32, m, d)
            }
            _ => None,
        }
    }
}

/// `7d`, `2w`, `3m`, `1y`: days, weeks, months or years back.
fn ago(value: &str) -> Option<When> {
    let unit = value.chars().last()?.to_ascii_lowercase();
    let count: u32 = value.get(..value.len() - 1)?.parse().ok()?;
    "dwmy".contains(unit).then_some(When::Ago(count, unit))
}

/// A word that names a search word of its own (`from:`...), and those Gmail alone has.
fn is_key(key: &str) -> bool {
    matches!(
        key,
        "from"
            | "to"
            | "cc"
            | "bcc"
            | "with"
            | "subject"
            | "in"
            | "label"
            | "is"
            | "has"
            | "filename"
            | "before"
            | "after"
            | "since"
            | "older_than"
            | "newer_than"
            | "older"
            | "newer"
            | "list"
            | "deliveredto"
            | "larger"
            | "smaller"
            | "size"
    ) || gmail_key(key)
}

fn gmail_key(key: &str) -> bool {
    matches!(key, "category" | "rfc822msgid" | "around")
}

/// One piece of what was typed.
#[derive(Debug)]
enum Token {
    Or,
    Word {
        not: bool,
        /// Lowercase, for a known key.
        key: Option<String>,
        value: String,
        /// The value was in quotes.
        quoted: bool,
        /// As typed (without a leading `-`).
        raw: String,
    },
    /// `(` (all of what is in it) or `{` (`any`: one of them), with a `-` or a key before
    /// it: `subject:(a b)` is `subject:a subject:b`.
    Open {
        not: bool,
        key: Option<String>,
        any: bool,
    },
    Close,
}

fn tokens(text: &str) -> Vec<Token> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    // Brackets open: only then does `)` or `}` end a word ("f(x)" is a word).
    let mut depth = 0_usize;
    let quoted_from = |start: usize| -> (String, usize) {
        let end = chars[start..]
            .iter()
            .position(|c| *c == '"')
            .map_or(chars.len(), |k| start + k);
        (
            chars[start..end].iter().collect(),
            (end + 1).min(chars.len()),
        )
    };
    let closes = |c: char, depth: usize| depth > 0 && matches!(c, ')' | '}');
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        if closes(chars[i], depth) {
            tokens.push(Token::Close);
            depth -= 1;
            i += 1;
            continue;
        }
        let not = chars[i] == '-' && chars.get(i + 1).is_some_and(|c| !c.is_whitespace());
        if not {
            i += 1;
        }
        let start = i;
        if matches!(chars[i], '(' | '{') {
            tokens.push(Token::Open {
                not,
                key: None,
                any: chars[i] == '{',
            });
            depth += 1;
            i += 1;
            continue;
        }
        if chars[i] == '"' {
            let (value, next) = quoted_from(i + 1);
            let raw = chars[start..next].iter().collect();
            tokens.push(Token::Word {
                not,
                key: None,
                value,
                quoted: true,
                raw,
            });
            i = next;
            continue;
        }
        let mut j = i;
        let mut word = None;
        // `key:(` or `key:{`: whether it is the brace.
        let mut bracket = None;
        // The word's own brackets, closed in it: "(a f(x))" has the word "f(x)".
        let mut own = 0_usize;
        while j < chars.len() && !chars[j].is_whitespace() && (own > 0 || !closes(chars[j], depth))
        {
            match chars[j] {
                '(' | '{' => own += 1,
                ')' | '}' => own = own.saturating_sub(1),
                _ => {}
            }
            if chars[j] == ':' && word.is_none() {
                let key: String = chars[i..j].iter().collect::<String>().to_lowercase();
                if is_key(&key) {
                    match chars.get(j + 1) {
                        Some('"') => {
                            let (value, next) = quoted_from(j + 2);
                            word = Some((key, value, true));
                            j = next;
                            break;
                        }
                        Some(c @ ('(' | '{')) => {
                            bracket = Some(*c == '{');
                            word = Some((key, String::new(), false));
                            j += 2;
                            break;
                        }
                        _ => word = Some((key, String::new(), false)),
                    }
                }
            }
            j += 1;
        }
        let raw: String = chars[start..j].iter().collect();
        i = j;
        if let (Some((key, ..)), Some(any)) = (&word, bracket) {
            tokens.push(Token::Open {
                not,
                key: Some(key.clone()),
                any,
            });
            depth += 1;
            continue;
        }
        match word {
            Some((key, value, true)) => tokens.push(Token::Word {
                not,
                key: Some(key),
                value,
                quoted: true,
                raw,
            }),
            Some((key, _, false)) => {
                let value = raw[raw.find(':').map_or(0, |k| k + 1)..].to_string();
                tokens.push(Token::Word {
                    not,
                    key: Some(key),
                    value,
                    quoted: false,
                    raw,
                });
            }
            None if raw == "OR" && !not => tokens.push(Token::Or),
            // Gmail's AND is what words side by side are anyway.
            None if raw == "AND" && !not => {}
            None => tokens.push(Token::Word {
                not,
                key: None,
                value: raw.clone(),
                quoted: false,
                raw,
            }),
        }
    }
    tokens
}

/// What was typed, as it nests: brackets inside brackets.
enum Node {
    Term(Term),
    All(Vec<Node>),
    Any(Vec<Node>),
    Not(Box<Node>),
}

/// The most groups, and terms in one, brackets may come to once multiplied out
/// (`Query::groups`): `(a b) OR (c d) OR ...` grows fast.
const MOST_GROUPS: usize = 64;

/// How deep brackets may nest before `nodes` refuses the search, keeping recursion shallow
/// on background worker threads.
const MOST_DEPTH: usize = 32;

/// Reads tokens from `at` up to the `Close` of an open bracket (or the end): the words
/// side by side, each of them perhaps either of several (`OR`). A word without a key of
/// its own takes `key`, the one before the bracket.
fn nodes(
    tokens: &[Token],
    at: &mut usize,
    key: Option<&str>,
    words: &DateWords,
    depth: usize,
) -> Result<Vec<Node>> {
    let mut all: Vec<Node> = Vec::new();
    let mut or = false;
    while let Some(token) = tokens.get(*at) {
        *at += 1;
        let node = match token {
            Token::Close => break,
            Token::Or => {
                or = !all.is_empty();
                continue;
            }
            Token::Open { not, key: own, any } => {
                if depth >= MOST_DEPTH {
                    bail!("This search has too many brackets and ORs to combine.");
                }
                let inner = nodes(tokens, at, own.as_deref().or(key), words, depth + 1)?;
                if inner.is_empty() {
                    continue;
                }
                let node = if *any {
                    // In braces each one is enough; an `OR` among them says the same.
                    Node::Any(
                        inner
                            .into_iter()
                            .flat_map(|n| match n {
                                Node::Any(each) => each,
                                n => vec![n],
                            })
                            .collect(),
                    )
                } else {
                    Node::All(inner)
                };
                if *not {
                    Node::Not(Box::new(node))
                } else {
                    node
                }
            }
            Token::Word {
                not,
                key: own,
                value,
                quoted,
                raw,
            } => {
                let (key, raw) = match (own, key) {
                    (None, Some(key)) => (Some(key), format!("{key}:{raw}")),
                    _ => (own.as_deref(), raw.clone()),
                };
                let mut value = value.clone();
                // A date of several words not in quotes: "since:15 March 2026".
                if let Some("before" | "after" | "since") = key
                    && !quoted
                    && words.date(&value).is_none()
                {
                    let mut joined = value.clone();
                    for (k, next) in tokens[*at..].iter().take(2).enumerate() {
                        let Token::Word {
                            not: false,
                            key: None,
                            quoted: false,
                            value: next,
                            ..
                        } = next
                        else {
                            break;
                        };
                        joined = format!("{joined} {next}");
                        if words.date(&joined).is_some() {
                            value = joined;
                            *at += k + 1;
                            break;
                        }
                    }
                }
                let Some(what) = what(key, &value, *quoted, &raw, words)? else {
                    continue;
                };
                Node::Term(Term { not: *not, what })
            }
        };
        match all.last_mut() {
            Some(Node::Any(either)) if or => either.push(node),
            Some(last) if or => {
                let first = std::mem::replace(last, Node::All(Vec::new()));
                *last = Node::Any(vec![first, node]);
            }
            _ => all.push(node),
        }
        or = false;
    }
    // An `OR` chain was read into `Any`: a lone bracket's own `Any` stays as it is.
    Ok(all)
}

/// A node as groups that must all match, each by one of its terms (`not`: the node left
/// out, its terms turned round). Errors past `MOST_GROUPS`.
fn groups(node: &Node, not: bool) -> Result<Vec<Vec<Term>>> {
    let too_many = || anyhow!("This search has too many brackets and ORs to combine.");
    Ok(match node {
        Node::Term(term) => vec![vec![Term {
            not: term.not != not,
            what: term.what.clone(),
        }]],
        Node::Not(node) => groups(node, !not)?,
        Node::All(nodes) | Node::Any(nodes) => {
            if matches!(node, Node::All(_)) != not {
                let mut all = Vec::new();
                for node in nodes {
                    let more = groups(node, not)?;
                    if all.len() + more.len() > MOST_GROUPS {
                        return Err(too_many());
                    }
                    all.extend(more);
                }
                all
            } else {
                // Any of them: each of their groups with each of the others'.
                let mut all = vec![Vec::new()];
                for node in nodes {
                    let each = groups(node, not)?;
                    if all.len().saturating_mul(each.len()) > MOST_GROUPS {
                        return Err(too_many());
                    }
                    let mut next = Vec::with_capacity(all.len() * each.len());
                    for group in &all {
                        for more in &each {
                            let mut joined: Vec<Term> = group.clone();
                            for term in more {
                                if !joined.contains(term) {
                                    joined.push(term.clone());
                                }
                            }
                            if joined.len() > MOST_GROUPS {
                                return Err(too_many());
                            }
                            next.push(joined);
                        }
                    }
                    all = next;
                }
                all
            }
        }
    })
}

impl Query {
    /// What was typed, read with English dates (and the form `Display` writes).
    pub fn parse(text: &str) -> Result<Query> {
        Query::parse_with(text, &DateWords::default())
    }

    /// What was typed, with dates read as `words` has them. Empty, or longer than
    /// `MAX_LEN`, is an error, as is `with:` and what is not one address. Brackets are
    /// multiplied out into groups (`(a b) OR c` is `a OR c` and `b OR c`).
    pub fn parse_with(text: &str, words: &DateWords) -> Result<Query> {
        // Each run of spaces or line breaks is one space: none reaches a server's command.
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            bail!("Type something to search for.");
        }
        if text.len() > MAX_LEN {
            bail!("{TOO_LONG}");
        }
        let tokens = tokens(&text);
        let mut at = 0;
        let mut query = Query::default();
        // A `)` too many ends only what came before it: the rest is read on.
        while at < tokens.len() {
            let nodes = nodes(&tokens, &mut at, None, words, 0)?;
            query
                .groups
                .extend(groups(&Node::All(nodes), false)?.into_iter().map(Group));
            if query.groups.len() > MOST_GROUPS {
                bail!("This search has too many brackets and ORs to combine.");
            }
        }
        Ok(query)
    }
    /// Nothing to search for (only `from:` with nothing after it, say).
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// Every term, in every group.
    pub fn terms(&self) -> impl Iterator<Item = &Term> {
        self.groups.iter().flat_map(|g| &g.0)
    }

    /// `from:me`, `to:me`, `cc:me` and `bcc:me` as the account's own addresses (`own`, its
    /// own first), as Gmail reads them, for servers that would take "me" as text and find
    /// anyone whose name has it. Either of them where "me" was one word; each left out
    /// where it was left out on its own; unchanged without any address.
    pub fn with_me(&self, own: &[&str]) -> Query {
        let own: Vec<&str> = own
            .iter()
            .map(|a| a.trim())
            .filter(|a| !a.is_empty())
            .collect();
        let me = |what: &What| match what {
            What::From(v) | What::To(v) | What::Cc(v) | What::Bcc(v) => {
                v.eq_ignore_ascii_case("me")
            }
            _ => false,
        };
        let as_address = |what: &What, address: &str| match what {
            What::From(_) => What::From(address.to_string()),
            What::To(_) => What::To(address.to_string()),
            What::Cc(_) => What::Cc(address.to_string()),
            What::Bcc(_) => What::Bcc(address.to_string()),
            other => other.clone(),
        };
        if own.is_empty() || !self.terms().any(|t| me(&t.what)) {
            return self.clone();
        }
        let mut groups = Vec::new();
        for group in &self.groups {
            match group.0.as_slice() {
                // None of them: a group each.
                [term] if term.not && me(&term.what) => {
                    groups.extend(own.iter().map(|address| {
                        Group(vec![Term {
                            not: true,
                            what: as_address(&term.what, address),
                        }])
                    }));
                }
                terms => groups.push(Group(
                    terms
                        .iter()
                        .flat_map(|term| match (me(&term.what), term.not) {
                            (false, _) => vec![term.clone()],
                            // Left out beside others: its own address alone.
                            (true, true) => vec![Term {
                                not: true,
                                what: as_address(&term.what, own[0]),
                            }],
                            (true, false) => own
                                .iter()
                                .map(|address| Term {
                                    not: false,
                                    what: as_address(&term.what, address),
                                })
                                .collect(),
                        })
                        .collect(),
                )),
            }
        }
        Query { groups }
    }

    /// Whether it says where to look (`in:`): then no mailbox is looked in by default.
    pub fn has_place(&self) -> bool {
        self.terms().any(|t| matches!(t.what, What::In(_)))
    }

    /// The search in Gmail's own words, for its API and its IMAP servers (X-GM-RAW):
    /// `with:` as `{from: to: cc:}`, `in:` a label as `label:`, dates as the moment the day
    /// began here (`midnight`, seconds), which Gmail takes as it is.
    pub fn gmail(&self, today: NaiveDate, midnight: impl Fn(NaiveDate) -> i64) -> String {
        let term = |term: &Term| -> String {
            let not = if term.not { "-" } else { "" };
            let text = match &term.what {
                What::With(a) => format!("{{from:{a} to:{a} cc:{a}}}"),
                What::In(Place::Done) => {
                    // Out of the inbox, Gmail's archive (and its opposite).
                    return if term.not { "in:inbox" } else { "-in:inbox" }.to_string();
                }
                What::In(Place::Named(name)) => {
                    format!("label:{}", name.replace([' ', '/'], "-").replace('"', ""))
                }
                What::Is(Flag::Starred) => "is:starred".to_string(),
                // Bytes: what Gmail's K and M are needn't be ours.
                What::Larger(n) => format!("larger:{n}"),
                What::Smaller(n) => format!("smaller:{n}"),
                // A day Gmail would read in its own time zone, or not at all (0d).
                What::Since(when) => match when.day(today) {
                    Some(day) => format!("after:{}", midnight(day)),
                    None => return String::new(),
                },
                What::Before(when) => match when.day(today) {
                    Some(day) => format!("before:{}", midnight(day)),
                    None => return String::new(),
                },
                other => written(other),
            };
            format!("{not}{text}")
        };
        self.join(term)
    }

    /// The terms written with `term`, groups apart by spaces and `OR` within them.
    fn join(&self, term: impl Fn(&Term) -> String) -> String {
        self.groups
            .iter()
            .map(|g| g.0.iter().map(&term).collect::<Vec<_>>().join(" OR "))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Whether a row matches: `Some(true)` if it surely does, `Some(false)` if it surely
    /// does not, `None` when what is known of it here cannot tell (a word not in its
    /// subject, people or preview may be in its text). `text` is the row's `haystack`.
    /// `label` gives the label id a named `in:` is on this row's account.
    pub fn matches(
        &self,
        row: &Row,
        text: &str,
        today: NaiveDate,
        label: impl Fn(&str) -> Option<String>,
    ) -> Option<bool> {
        let day = chrono::DateTime::from_timestamp_millis(row.timestamp_ms)
            .map(|t| t.with_timezone(&chrono::Local).date_naive());
        let has_label = |id: &str| row.labels.iter().any(|l| l == id);
        let one = |what: &What| -> Option<bool> {
            // Only what was found is sure: the rest may be where this cannot see.
            let found = |yes: bool| yes.then_some(true);
            // Its people are all known once every message's headers are (`loaded`); before,
            // only the latest sender is. Bcc never is: others' copies don't show it.
            let known = |yes: bool| if row.loaded { Some(yes) } else { found(yes) };
            match what {
                What::Text(word) => found(starts_a_word(text, &word.to_lowercase())),
                What::Word(word) => found(has_word(text, &word.to_lowercase())),
                What::From(who) => known(people(row, Field::From, who)),
                What::To(who) => known(people(row, Field::To, who)),
                What::Cc(who) => known(people(row, Field::Cc, who)),
                What::Bcc(who) => found(people(row, Field::Bcc, who)),
                // A whole address, as the servers find it.
                What::With(who) => known(headers(row).any(|h| {
                    std::iter::once(&h.from)
                        .chain(&h.to)
                        .chain(&h.cc)
                        .any(|p| p.address.eq_ignore_ascii_case(who))
                })),
                What::Subject(words) => {
                    Some(row.subject.to_lowercase().contains(&words.to_lowercase()))
                }
                What::Is(Flag::Unread) => Some(row.unread),
                What::Is(Flag::Read) => Some(!row.unread),
                What::Is(Flag::Starred) => Some(row.starred),
                // An invitation is a file too, though its row shows only its calendar. No
                // files says there is none either: a row kept before invitations were told
                // apart counted one as a file.
                What::Attachment => match (row.has_attachments, row.has_invite) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (files, _) => files,
                },
                What::Filename(name) => {
                    let name = name.to_lowercase();
                    found(attachments(row).any(|a| a.to_lowercase().contains(&name)))
                }
                What::In(place) => match place {
                    Place::Inbox => Some(has_label("INBOX")),
                    Place::Sent => Some(has_label("SENT")),
                    Place::Drafts => Some(has_label("DRAFT")),
                    Place::Trash => Some(has_label("TRASH")),
                    Place::Spam => Some(has_label("SPAM")),
                    Place::Anywhere => Some(true),
                    Place::Done => None,
                    Place::Named(name) => label(name).map(|id| has_label(&id)),
                },
                What::Since(when) => Some(day? >= when.day(today)?),
                What::Before(when) => Some(day? < when.day(today)?),
                // Not on a row: its headers and size are the message's.
                What::List(_)
                | What::DeliveredTo(_)
                | What::Larger(_)
                | What::Smaller(_)
                | What::Gmail(_) => None,
            }
        };
        let mut all = Some(true);
        for group in &self.groups {
            let mut any = Some(false);
            for term in &group.0 {
                let mut answer = one(&term.what);
                if term.not {
                    answer = answer.map(|yes| !yes);
                }
                any = match (any, answer) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                };
            }
            all = match (all, any) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            };
        }
        all
    }
}

/// Whether a word of `text` starts with `word`, as the kept mail's search and the servers'
/// find it: "x11" finds "X11" and "x11rb", never "libx11".
pub fn starts_a_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        text[..at]
            .chars()
            .next_back()
            .is_none_or(|before| !before.is_alphanumeric())
    })
}

/// What a row's words are searched in (`Query::matches`), lowercased: its sender, subject,
/// preview, people and the names of its files.
pub fn haystack(row: &Row) -> String {
    let mut text = format!(
        "{} {} {} {} {}",
        row.sender, row.sender_address, row.subject, row.snippet, row.participants
    );
    for header in headers(row) {
        for person in std::iter::once(&header.from)
            .chain(&header.to)
            .chain(&header.cc)
        {
            text.push(' ');
            text.push_str(&person.name);
            text.push(' ');
            text.push_str(&person.address);
        }
    }
    for name in attachments(row) {
        text.push(' ');
        text.push_str(name);
    }
    text.to_lowercase()
}

#[derive(Clone, Copy)]
enum Field {
    From,
    To,
    Cc,
    Bcc,
}

fn headers(row: &Row) -> impl Iterator<Item = &crate::listing::Header> {
    std::iter::once(&row.header).chain(row.earlier.iter().map(|e| &e.header))
}

fn attachments(row: &Row) -> impl Iterator<Item = &str> {
    headers(row).flat_map(|h| h.attachments.iter().map(|a| a.name.as_str()))
}

/// Whether someone in `field` of any of the row's messages has `who` in their name or
/// address (the sender of its row too, for From).
fn people(row: &Row, field: Field, who: &str) -> bool {
    let who = who.to_lowercase();
    let has = |p: &crate::mail::Person| {
        p.address.to_lowercase().contains(&who) || p.name.to_lowercase().contains(&who)
    };
    if matches!(field, Field::From)
        && (row.sender_address.to_lowercase().contains(&who)
            || row.sender.to_lowercase().contains(&who))
    {
        return true;
    }
    headers(row).any(|h| match field {
        Field::From => has(&h.from),
        Field::To => h.to.iter().any(has),
        Field::Cc => h.cc.iter().any(has),
        Field::Bcc => h.bcc.iter().any(has),
    })
}

/// Today, here.
pub fn today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

/// When a day began here, in seconds (Gmail's `after:` and `before:` take it as it is).
pub fn midnight(day: NaiveDate) -> i64 {
    let start = day.and_hms_opt(0, 0, 0).unwrap_or_default();
    start
        .and_local_timezone(chrono::Local)
        .earliest()
        .unwrap_or_else(|| start.and_utc().into())
        .timestamp()
}

/// One search word read: `None` for one with nothing to search for yet (`from:`).
fn what(
    key: Option<&str>,
    value: &str,
    quoted: bool,
    raw: &str,
    words: &DateWords,
) -> Result<Option<What>> {
    let text = |value: &str| (!value.is_empty()).then(|| What::Text(value.to_string()));
    let Some(key) = key else {
        return Ok(match value.strip_prefix('+') {
            Some(word) if !quoted && !word.is_empty() => Some(What::Word(word.to_string())),
            _ => text(value),
        });
    };
    if value.trim().is_empty() {
        // Typed so far: the key and nothing after it.
        return Ok(None);
    }
    let value = value.to_string();
    let lower = value.to_lowercase();
    Ok(Some(match key {
        "from" => What::From(value),
        "to" => What::To(value),
        "cc" => What::Cc(value),
        "bcc" => What::Bcc(value),
        "with" => {
            let address = crate::mail::searchable_address(&value)
                .ok_or_else(|| anyhow!("Search with: for one email address."))?;
            What::With(address.to_string())
        }
        "subject" => What::Subject(value),
        "list" => What::List(value),
        "deliveredto" => What::DeliveredTo(value),
        "larger" | "size" | "smaller" => match (key, bytes(&lower)) {
            ("smaller", Some(n)) => What::Smaller(n),
            (_, Some(n)) => What::Larger(n),
            (_, None) => return Ok(text(raw)),
        },
        "filename" => What::Filename(value),
        "in" | "label" => match lower.as_str() {
            "inbox" => What::In(Place::Inbox),
            "sent" => What::In(Place::Sent),
            "drafts" | "draft" => What::In(Place::Drafts),
            "trash" | "bin" => What::In(Place::Trash),
            "spam" | "junk" => What::In(Place::Spam),
            "done" | "archive" => What::In(Place::Done),
            "anywhere" => What::In(Place::Anywhere),
            "starred" => What::Is(Flag::Starred),
            "snoozed" | "important" | "chats" | "scheduled" => What::Gmail(raw.to_string()),
            _ => What::In(Place::Named(value)),
        },
        "is" => match lower.as_str() {
            "read" => What::Is(Flag::Read),
            "unread" => What::Is(Flag::Unread),
            "starred" | "pinned" | "flagged" => What::Is(Flag::Starred),
            _ => What::Gmail(raw.to_string()),
        },
        "has" => match lower.as_str() {
            "attachment" | "attachments" => What::Attachment,
            _ => What::Gmail(raw.to_string()),
        },
        "before" | "after" | "since" | "older_than" | "newer_than" | "older" | "newer" => {
            let relative = key.ends_with("_than");
            let when = if relative {
                ago(&lower)
            } else {
                words.date(&value)
            };
            match (key, when) {
                ("before" | "older_than" | "older", Some(when)) => What::Before(when),
                (_, Some(when)) => What::Since(when),
                // Not a date: the words as typed.
                (_, None) if quoted => return Ok(text(&value)),
                (_, None) => return Ok(text(raw)),
            }
        }
        _ => What::Gmail(raw.to_string()),
    }))
}

/// A size as Gmail writes it: bytes, or with K, M or G (1024 each) after, a B too.
fn bytes(value: &str) -> Option<u64> {
    let value = value.strip_suffix('b').unwrap_or(value);
    let (number, unit) = match value.find(|c: char| !c.is_ascii_digit()) {
        Some(at) => value.split_at(at),
        None => (value, ""),
    };
    let unit: u64 = match unit {
        "" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => return None,
    };
    number.parse::<u64>().ok()?.checked_mul(unit)
}

/// A size in bytes written in the largest unit it is whole in (`10M`).
fn size(n: u64) -> String {
    [(1 << 30, "G"), (1 << 20, "M"), (1 << 10, "K")]
        .into_iter()
        .find(|(unit, _)| n > 0 && n.is_multiple_of(*unit))
        .map_or(n.to_string(), |(unit, name)| format!("{}{name}", n / unit))
}

/// Whether `word` is a whole word of `text` (both lowercase), as `+word` asks.
pub fn has_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        let alone = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
        alone(text[..at].chars().next_back()) && alone(text[at + word.len()..].chars().next())
    })
}

/// Whether a List-Id header (`list`) is the one `list:` asks for: as typed, or with its
/// `@` as the `.` List-Id has (`news@example.com` is `news.example.com`).
pub fn on_list(list: &str, asked: &str) -> bool {
    let (list, asked) = (list.to_lowercase(), asked.to_lowercase());
    list.contains(&asked) || list.contains(&asked.replace('@', "."))
}

/// A value as written: bare when it can be, in quotes when it has spaces or would read as
/// something else (its own quotes are dropped: nothing searches for them).
fn value(value: &str) -> String {
    let bare = !value.is_empty()
        && !value.contains(|c: char| c.is_whitespace() || c == '"')
        && !value.starts_with(['-', '+', '(', '{'])
        && value != "OR"
        && value != "AND"
        && value
            .split_once(':')
            .is_none_or(|(key, _)| !is_key(&key.to_lowercase()));
    if bare {
        value.to_string()
    } else {
        format!("\"{}\"", value.replace('"', ""))
    }
}

/// A term as `Display` writes it, without its `-`.
fn written(what: &What) -> String {
    let day = |key: &str, when: &When| match when {
        When::Day(day) => format!("{key}:{}", day.format("%Y-%m-%d")),
        When::Ago(n, unit) => {
            let key = if key == "before" {
                "older_than"
            } else {
                "newer_than"
            };
            format!("{key}:{n}{unit}")
        }
    };
    match what {
        What::Text(text) => value(text),
        What::From(v) => format!("from:{}", value(v)),
        What::To(v) => format!("to:{}", value(v)),
        What::Cc(v) => format!("cc:{}", value(v)),
        What::Bcc(v) => format!("bcc:{}", value(v)),
        What::With(v) => format!("with:{v}"),
        What::Subject(v) => format!("subject:{}", value(v)),
        What::In(place) => format!("in:{}", place),
        What::Is(Flag::Read) => "is:read".to_string(),
        What::Is(Flag::Unread) => "is:unread".to_string(),
        What::Is(Flag::Starred) => "is:starred".to_string(),
        What::Attachment => "has:attachment".to_string(),
        What::Filename(v) => format!("filename:{}", value(v)),
        // As typed: quotes after the + would be part of the word.
        What::Word(v) => format!("+{v}"),
        What::List(v) => format!("list:{}", value(v)),
        What::DeliveredTo(v) => format!("deliveredto:{}", value(v)),
        What::Larger(n) => format!("larger:{}", size(*n)),
        What::Smaller(n) => format!("smaller:{}", size(*n)),
        What::Before(when) => day("before", when),
        What::Since(when) => day("after", when),
        What::Gmail(raw) => raw.clone(),
    }
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Place::Inbox => "inbox",
            Place::Sent => "sent",
            Place::Drafts => "drafts",
            Place::Trash => "trash",
            Place::Spam => "spam",
            Place::Done => "done",
            Place::Anywhere => "anywhere",
            Place::Named(name) => return f.write_str(&value(name)),
        })
    }
}

impl fmt::Display for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.join(|t| format!("{}{}", if t.not { "-" } else { "" }, written(&t.what))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn a_word_is_found_where_a_word_starts_never_inside_one() {
        let found = |text: &str| starts_a_word(text, "x11");
        assert!(found("linux/x11: menus"));
        assert!(found("bump x11rb to 0.13"));
        assert!(found("x11 at the start"));
        assert!(!found("libx11 and wayland"));
    }

    fn read(text: &str) -> Query {
        Query::parse_with(text, &DateWords::default()).unwrap()
    }

    fn written(text: &str) -> String {
        read(text).to_string()
    }

    #[test]
    fn me_is_the_accounts_own_addresses() {
        let own = ["me@example.org", "alias@example.org"];
        let mine = |text: &str| read(text).with_me(&own).to_string();
        assert_eq!(
            mine("from:me invoice"),
            read("from:me@example.org OR from:alias@example.org invoice").to_string()
        );
        assert_eq!(
            mine("TO:Me"),
            read("to:me@example.org OR to:alias@example.org").to_string()
        );
        assert_eq!(
            mine("-from:me"),
            read("-from:me@example.org -from:alias@example.org").to_string()
        );
        assert_eq!(
            mine("-from:me OR is:starred"),
            read("-from:me@example.org OR is:starred").to_string()
        );
        // A name with "me" in it, or no address to put in, stays as typed.
        assert_eq!(mine("from:megan"), written("from:megan"));
        assert_eq!(read("from:me").with_me(&[]).to_string(), written("from:me"));
    }

    #[test]
    fn the_example_reads_as_five_terms_all_of_which_match() {
        let query = read("from:john subject:invoice has:attachment since:2026 -is:read");
        let terms: Vec<&Term> = query.terms().collect();
        assert_eq!(query.groups.len(), 5);
        assert_eq!(terms[0].what, What::From("john".into()));
        assert_eq!(terms[1].what, What::Subject("invoice".into()));
        assert_eq!(terms[2].what, What::Attachment);
        assert_eq!(terms[3].what, What::Since(When::Day(day(2026, 1, 1))));
        assert!(terms[4].not && terms[4].what == What::Is(Flag::Read));
    }

    #[test]
    fn phrases_or_and_minus_are_read_as_gmail_has_them() {
        assert_eq!(
            written("\"big  sale\" from:ana OR from:ben -newsletter"),
            "\"big sale\" from:ana OR from:ben -newsletter"
        );
        let query = read("from:ana OR from:ben invoice");
        assert_eq!(query.groups.len(), 2);
        assert_eq!(query.groups[0].0.len(), 2);
        // A quoted value keeps its spaces; a stray OR is no term.
        assert_eq!(
            read("OR subject:\"q3 report\" OR").groups,
            vec![Group(vec![Term {
                not: false,
                what: What::Subject("q3 report".into())
            }])]
        );
        // Lowercase or is a word, as Gmail has it.
        assert_eq!(read("cats or dogs").groups.len(), 3);
    }

    #[test]
    fn a_key_with_nothing_after_it_is_still_being_typed() {
        assert!(read("from:").is_empty());
        assert_eq!(written("invoice to:"), "invoice");
    }

    #[test]
    fn words_that_only_look_like_keys_are_words() {
        assert_eq!(
            read("re:hello 10:30")
                .terms()
                .map(|t| &t.what)
                .collect::<Vec<_>>(),
            [&What::Text("re:hello".into()), &What::Text("10:30".into())]
        );
        assert_eq!(written("\"from:ana\""), "\"from:ana\"");
    }

    #[test]
    fn places_and_flags_have_their_aliases() {
        assert_eq!(
            written("label:Work in:JUNK in:archive is:pinned in:starred"),
            "in:Work in:spam in:done is:starred is:starred"
        );
        assert_eq!(
            written("in:\"Travel/2026 trips\""),
            "in:\"Travel/2026 trips\""
        );
        // Gmail's own: kept as typed.
        assert_eq!(
            written("category:promotions is:important larger:5M"),
            "category:promotions is:important larger:5M"
        );
    }

    #[test]
    fn dates_are_read_in_many_forms() {
        let words = DateWords::default();
        let at = |text: &str| words.date(text);
        assert_eq!(at("2026"), Some(When::Day(day(2026, 1, 1))));
        assert_eq!(at("2026-03"), Some(When::Day(day(2026, 3, 1))));
        assert_eq!(at("2026/3/15"), Some(When::Day(day(2026, 3, 15))));
        assert_eq!(at("2026.03.15"), Some(When::Day(day(2026, 3, 15))));
        assert_eq!(at("March 2026"), Some(When::Day(day(2026, 3, 1))));
        assert_eq!(at("mar-2026"), Some(When::Day(day(2026, 3, 1))));
        assert_eq!(at("15 March 2026"), Some(When::Day(day(2026, 3, 15))));
        assert_eq!(at("Mar 15, 2026"), Some(When::Day(day(2026, 3, 15))));
        assert_eq!(at("15mar2026"), Some(When::Day(day(2026, 3, 15))));
        assert_eq!(at("2026年3月15日"), Some(When::Day(day(2026, 3, 15))));
        // Month first unless told otherwise; a day past 12 says which it is.
        assert_eq!(at("3/4/2026"), Some(When::Day(day(2026, 3, 4))));
        assert_eq!(at("15/3/2026"), Some(When::Day(day(2026, 3, 15))));
        assert_eq!(at("yesterday"), Some(When::Ago(1, 'd')));
        assert_eq!(at("7d"), Some(When::Ago(7, 'd')));
        for not in ["soon", "2026-13", "31/31/2026", "march", "ma 2026", "3/15"] {
            assert_eq!(at(not), None, "{not}");
        }
    }

    #[test]
    fn dates_are_read_in_the_apps_language_too() {
        let french = DateWords::new([("mars".to_string(), 3), ("déc.".to_string(), 12)], true);
        let at = |text: &str| french.date(text);
        assert_eq!(at("15 mars 2026"), Some(When::Day(day(2026, 3, 15))));
        assert_eq!(at("déc 2025"), Some(When::Day(day(2025, 12, 1))));
        assert_eq!(at("3/4/2026"), Some(When::Day(day(2026, 4, 3))));
        // "mar" starts March and mars alike: the same month.
        assert_eq!(at("mar 2026"), Some(When::Day(day(2026, 3, 1))));
    }

    #[test]
    fn a_date_of_several_words_needs_no_quotes() {
        assert_eq!(
            written("since:15 March 2026 invoice"),
            "after:2026-03-15 invoice"
        );
        assert_eq!(written("before:march 2026"), "before:2026-03-01");
        assert_eq!(written("after:\"1 jan 2026\""), "after:2026-01-01");
        // Not a date: words.
        assert_eq!(written("since:whenever"), "\"since:whenever\"");
        assert_eq!(
            written("newer_than:7d older_than:1y"),
            "newer_than:7d older_than:1y"
        );
    }

    #[test]
    fn with_takes_one_address_only() {
        assert_eq!(written("WITH:\"ana@example.com\""), "with:ana@example.com");
        for hostile in ["with:ana", "with:a}label:x{@example.com"] {
            assert!(Query::parse(hostile).is_err(), "{hostile}");
        }
        assert!(Query::parse("   ").is_err());
    }

    #[test]
    fn a_search_too_long_says_so() {
        assert_eq!(MAX_LEN, 2000);
        assert!(Query::parse(&"x".repeat(MAX_LEN)).is_ok());
        let error = Query::parse(&"x".repeat(MAX_LEN + 1)).unwrap_err();
        assert!(error.to_string().contains("too long"), "{error}");
        let empty = Query::parse("   ").unwrap_err();
        assert!(empty.to_string().contains("Type something"), "{empty}");
    }

    #[test]
    fn deep_brackets_and_cartesian_or_blowups_are_refused() {
        let deep = format!("{}a", "(".repeat(MAX_LEN - 1));
        assert!(Query::parse(&deep).is_err());

        // 64 groups of 64 terms OR'd with many repeated groups would multiply into millions
        // of terms if `groups` did not stop early.
        let sixty_two: String = (0..62)
            .map(|n| format!("w{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        let left = format!("((a a a a a a a a) OR (b b b b b b b b) OR {{{sixty_two}}})");
        let unit = "(a a a a) OR (a a a a) OR (a a a a) ";
        let count = (MAX_LEN - left.len() - 6) / unit.len();
        let right = unit.repeat(count);
        let query = format!("{left} OR ({right})");
        assert!(query.len() <= MAX_LEN, "{}", query.len());
        assert!(Query::parse(&query).is_err());
    }

    #[test]
    fn what_is_written_reads_back_the_same() {
        for text in [
            "from:\"Ana Lima\" -subject:re OR is:unread",
            "in:\"Work/Clients\" filename:report.pdf before:2026-03-15",
            "\"-x\" \"OR\" \"a:b\" -\"quoted phrase\"",
        ] {
            let once = read(text);
            assert_eq!(read(&once.to_string()), once, "{text}");
        }
    }

    #[test]
    fn gmail_is_asked_in_its_own_words() {
        let query = read(
            "with:ana@example.com in:\"Work/Big clients\" is:pinned since:2026-03-01 -in:done older_than:2d",
        );
        assert_eq!(
            query.gmail(day(2026, 12, 11), |d| d
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp()),
            "{from:ana@example.com to:ana@example.com cc:ana@example.com} \
             label:Work-Big-clients is:starred after:1772323200 in:inbox before:1796774400"
        );
    }

    fn row() -> Row {
        let mut row = Row {
            sender: "Ana Lima".into(),
            sender_address: "ana@example.com".into(),
            subject: "Invoice for March".into(),
            snippet: "Please find attached".into(),
            unread: true,
            labels: vec!["INBOX".into(), "fWork".into()],
            has_attachments: Some(true),
            timestamp_ms: day(2026, 3, 15)
                .and_hms_opt(12, 0, 0)
                .unwrap()
                .and_local_timezone(chrono::Local)
                .unwrap()
                .timestamp_millis(),
            ..Row::default()
        };
        row.header.to = vec![crate::mail::Person {
            name: "Ben".into(),
            address: "ben@example.com".into(),
        }];
        row
    }

    #[test]
    fn a_row_matches_what_is_known_of_it_and_no_more() {
        let row = row();
        let text = haystack(&row);
        let today = day(2026, 12, 11);
        let label = |name: &str| (name.eq_ignore_ascii_case("work")).then(|| "fWork".to_string());
        let matches = |q: &str| read(q).matches(&row, &text, today, label);
        assert_eq!(
            matches("from:ana subject:invoice is:unread has:attachment"),
            Some(true)
        );
        assert_eq!(
            matches("in:inbox in:work since:2026-03 before:2026-04"),
            Some(true)
        );
        assert_eq!(matches("to:ben attached"), Some(true));
        // Surely not.
        assert_eq!(matches("is:read"), Some(false));
        assert_eq!(matches("-from:ana"), Some(false));
        assert_eq!(matches("in:trash"), Some(false));
        assert_eq!(matches("since:2026-04"), Some(false));
        assert_eq!(matches("invoice -attached"), Some(false));
        // Not known here: a word may be in its text, Bcc is not known, nor Gmail's own.
        assert_eq!(matches("budget"), None);
        assert_eq!(matches("-budget"), None);
        assert_eq!(matches("from:ben"), None);
        assert_eq!(matches("category:updates"), None);
        assert_eq!(matches("in:nowhere"), None);
        // OR: one sure match is enough.
        assert_eq!(matches("budget OR invoice"), Some(true));
        assert_eq!(matches("is:read OR in:trash"), Some(false));
    }

    #[test]
    fn an_invitation_is_an_attachment_and_older_rows_still_say_none() {
        let today = day(2026, 12, 11);
        let matches = |files, invite, q: &str| {
            let row = Row {
                has_attachments: files,
                has_invite: invite,
                ..row()
            };
            read(q).matches(&row, &haystack(&row), today, |_| None)
        };
        // An invitation alone shows only its calendar, but is a file to search.
        assert_eq!(
            matches(Some(false), Some(true), "has:attachment"),
            Some(true)
        );
        assert_eq!(matches(Some(true), None, "has:attachment"), Some(true));
        assert_eq!(
            matches(Some(false), Some(false), "-has:attachment"),
            Some(true)
        );
        // Kept before invitations were told apart: no files was no invitation either.
        assert_eq!(matches(Some(false), None, "-has:attachment"), Some(true));
        assert_eq!(matches(None, Some(false), "has:attachment"), None);
        assert_eq!(matches(None, None, "has:attachment"), None);
    }

    #[test]
    fn a_row_with_its_messages_settles_its_people() {
        let mut row = row();
        let today = day(2026, 12, 11);
        let matches = |row: &Row, q: &str| read(q).matches(row, &haystack(row), today, |_| None);
        // Only the latest sender is known before its messages are: anyone else may be in them.
        assert_eq!(matches(&row, "-from:bob"), None);
        assert_eq!(matches(&row, "invoice -from:bob"), None);
        row.loaded = true;
        assert_eq!(matches(&row, "-from:bob"), Some(true));
        assert_eq!(matches(&row, "invoice -from:bob"), Some(true));
        assert_eq!(matches(&row, "from:bob"), Some(false));
        assert_eq!(matches(&row, "-from:ana"), Some(false));
        assert_eq!(matches(&row, "to:ben -cc:ben"), Some(true));
        assert_eq!(matches(&row, "-to:ben"), Some(false));
        assert_eq!(matches(&row, "-with:bob@example.com"), Some(true));
        assert_eq!(matches(&row, "with:ben@example.com"), Some(true));
        // OR: a sure no on each side is a sure no, and one sure yes is enough.
        assert_eq!(matches(&row, "from:bob OR is:read"), Some(false));
        assert_eq!(matches(&row, "-from:bob OR is:read"), Some(true));
        assert_eq!(matches(&row, "from:bob OR budget"), None);
        // Bcc is never all known.
        assert_eq!(matches(&row, "-bcc:bob"), None);
    }

    #[test]
    fn brackets_group_words_and_braces_find_any_of_them() {
        let read = |typed: &str| Query::parse(typed).unwrap().to_string();
        assert_eq!(
            read("subject:(invoice receipt)"),
            "subject:invoice subject:receipt"
        );
        assert_eq!(
            read("from:amazon (refund OR return)"),
            "from:amazon refund OR return"
        );
        assert_eq!(read("{from:amy from:david}"), "from:amy OR from:david");
        assert_eq!(read("subject:{a b}"), "subject:a OR subject:b");
        assert_eq!(read("-{a b}"), "-a -b");
        assert_eq!(read("-(a b)"), "-a OR -b");
        assert_eq!(
            read("-subject:(a \"b c\")"),
            "-subject:a OR -subject:\"b c\""
        );
        // Either of two pairs: each of one with each of the other.
        assert_eq!(read("(a b) OR (c d)"), "a OR c a OR d b OR c b OR d");
        assert_eq!(read("from:(a OR b) c"), "from:a OR from:b c");
        assert_eq!(read("{a b} OR c"), "a OR b OR c");
        // Brackets with nothing in them, or left open, or a word's own: as typed.
        assert_eq!(read("() a"), "a");
        assert_eq!(read("(a b"), "a b");
        assert_eq!(read("f(x) a)"), "f(x) a)");
        // A word's own brackets, inside others.
        assert_eq!(read("subject:(f(x) y)"), "subject:f(x) subject:y");
        // In quotes they are text, and stay in quotes to be read so again.
        for typed in ["\"(a\"", "subject:\"{a\"", "\"+cat\""] {
            assert_eq!(read(typed), typed);
        }
        // Gmail's own words keep their key.
        assert_eq!(read("category:(promotions)"), "category:promotions");
        // What it writes reads the same again.
        for typed in ["subject:(a b) OR c", "{x y} -(z w)", "list:(a OR b)"] {
            let once = Query::parse(typed).unwrap();
            assert_eq!(Query::parse(&once.to_string()).unwrap(), once, "{typed}");
        }
        let many = "(a b c d e f) OR (g h i j k l) OR (m n o p q r)";
        assert!(Query::parse(many).is_err());
    }

    #[test]
    fn list_size_delivered_and_whole_words_are_read() {
        let one = |typed: &str| Query::parse(typed).unwrap().groups[0].0[0].what.clone();
        assert_eq!(
            one("list:news@example.com"),
            What::List("news@example.com".into())
        );
        assert_eq!(
            one("deliveredto:me@x.test"),
            What::DeliveredTo("me@x.test".into())
        );
        assert_eq!(one("larger:10M"), What::Larger(10 << 20));
        assert_eq!(one("size:500k"), What::Larger(500 << 10));
        assert_eq!(one("smaller:1000"), What::Smaller(1000));
        assert_eq!(one("smaller:2MB"), What::Smaller(2 << 20));
        assert_eq!(one("larger:big"), What::Text("larger:big".into()));
        assert_eq!(one("+cat"), What::Word("cat".into()));
        assert_eq!(one("\"+cat\""), What::Text("+cat".into()));
        assert_eq!(one("+"), What::Text("+".into()));
        let read = |typed: &str| Query::parse(typed).unwrap().to_string();
        assert_eq!(
            read("larger:10485760 smaller:1500 +cat"),
            "larger:10M smaller:1500 +cat"
        );
        let gmail = Query::parse("larger:10M list:a@b.c +cat")
            .unwrap()
            .gmail(today(), midnight);
        assert_eq!(gmail, "larger:10485760 list:a@b.c +cat");
        assert!(has_word("a cat sat", "cat") && !has_word("category", "cat"));
        assert!(on_list("News <news.example.com>", "news@example.com"));
        assert!(!on_list("<other.example.com>", "news@example.com"));
        // A whole word on a row: found, or not known.
        let row = row();
        let text = haystack(&row);
        let matches = |typed: &str| {
            Query::parse(typed)
                .unwrap()
                .matches(&row, &text, today(), |_| None)
        };
        assert_eq!(matches("+invoice"), Some(true));
        assert_eq!(matches("+invo"), None);
        assert_eq!(matches("larger:1"), None);
    }
}
