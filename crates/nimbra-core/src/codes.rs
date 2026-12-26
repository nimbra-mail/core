//! A sign-in or verification code in a message, for the reader's card with Copy code (as
//! Gmail shows). Read here, from the message's own text: nothing is sent anywhere.
//!
//! A code is 4 to 8 digits (or two even groups, "123 456" or "1234-5678") that the
//! message names as a code, in any language Nimbra speaks:
//! - on a line of its own, under a line that names a code or in a message whose subject
//!   does ("Please enter the following code:", then "319132");
//! - or in the sentence that names it, with no other number between ("Your code is
//!   123456", "123456 is your login code", "認証コードは123456です").
//!
//! A number that is part of something else is never one: a price, a date or time, a phone
//! number, an address, a link or an order "#". Nor is a promo, gift, postal or tracking
//! code. When a message names two different codes, it shows none.
//!
//! Mail is untrusted: only its first `READ` bytes are read, with no regular expressions,
//! and nothing of it is logged.

use crate::mail::{Authenticity, Bin};
use crate::rich::{Block, Kind};

/// How much of a message is read: a code is at its start.
const READ: usize = 6000;
/// How far a code may stand from the word that names it, in characters.
const NEAR: usize = 32;

/// The words for a code, lowercase, as stems: (stem, must start a word, must end one).
const NAMES: &[(&str, bool, bool)] = &[
    // English, French, German, Dutch ("Bestätigungscode", "verificatiecode"), "passcode";
    // not "Codecov" or "encoded".
    ("code", false, true),
    ("one-time password", false, false),
    ("otp", true, true),
    ("pin", true, true),
    // Spanish and Portuguese, Italian ("codice"), Romanian ("codul").
    ("código", true, false),
    ("cod", true, false),
    // Polish, Swedish, Danish, Norwegian, Turkish, Albanian ("kodu", "engangskode").
    ("kod", false, false),
    // Czech and Hungarian, Finnish ("vahvistuskoodi").
    ("kód", false, false),
    ("koodi", false, false),
    // Russian and Ukrainian, Greek.
    ("код", true, false),
    ("κωδικ", true, false),
    // Japanese, Chinese, Korean: written without spaces.
    ("コード", false, false),
    ("認証番号", false, false),
    ("確認番号", false, false),
    ("验证码", false, false),
    ("驗證碼", false, false),
    ("校验码", false, false),
    ("动态码", false, false),
    ("인증번호", false, false),
    ("코드", false, false),
];

/// Words that make the code next to them some other kind ("promo code", "código postal").
const OTHER: &[&str] = &[
    "promo",
    "promotion",
    "promotional",
    "discount",
    "coupon",
    "voucher",
    "gift",
    "referral",
    "invite",
    "zip",
    "postal",
    "post",
    "area",
    "country",
    "tracking",
    "qr",
    "bar",
    "source",
    "rabatt",
    "gutschein",
    "postale",
    "sconto",
    "descuento",
    "desconto",
    "réduction",
    "parrainage",
];

/// Words that do so only before it, a booking's or a program's own ("Hotel code", "Exit
/// code"): after it they are the sentence going on ("Here is your code. Return to the app").
const OTHER_BEFORE: &[&str] = &[
    "hotel",
    "rate",
    "room",
    "property",
    "booking",
    "group",
    "corporate",
    "exit",
    "error",
    "status",
    "return",
    "response",
    "product",
    "item",
    "airport",
    "currency",
    "language",
    "fehler",
];

/// Words that end in "code" but name none ("Unicode", "decode").
const NOT_CODES: &[&str] = &[
    "unicode",
    "encode",
    "decode",
    "geocode",
    "opcode",
    "bytecode",
    "shortcode",
    "timecode",
];

/// Labels of a company's own numbers, tax and register ones, as a footer gives them ("PIB
/// 02239108", "VAT: 12345678"): the number right after one is never a code.
const COMPANY_NUMBERS: &[&str] = &[
    "pib", "oib", "jib", "vat", "nip", "regon", "krs", "cui", "nif", "cif", "siren", "ičo", "ico",
    "dič", "cvr", "kvk", "uid",
];

/// The code to offer on a message (`code`), when it may be offered at all: never one in Spam
/// (`bin`; the app also leaves it out while it shows Spam), one that failed its sender
/// check, or the account's own copy (`own_copy`: sent or a draft).
pub fn offered(
    subject: &str,
    blocks: &[Block],
    authenticity: Authenticity,
    bin: Option<Bin>,
    own_copy: bool,
) -> Option<String> {
    if own_copy || authenticity == Authenticity::Fail || bin == Some(Bin::Spam) {
        return None;
    }
    code(subject, blocks)
}

/// The code the message gives, if it gives exactly one (`subject` and its text are read).
pub fn code(subject: &str, blocks: &[Block]) -> Option<String> {
    // At most `READ` bytes in all, however long the message or any one paragraph of it.
    let mut lines = vec![cut(subject, READ).to_string()];
    let mut left = READ.saturating_sub(lines[0].len());
    for block in blocks {
        if left == 0 {
            break;
        }
        if block.quote > 0 || matches!(block.kind, Kind::Image { .. } | Kind::Rule) {
            continue;
        }
        let text = unlinked(block, left);
        left = left.saturating_sub(text.len().max(1));
        // A paragraph's lines (plain text's, or an HTML <br>'s) are read one by one.
        lines.extend(text.split('\n').map(str::to_string));
    }
    let naming: Vec<bool> = lines.iter().map(|line| !names(line).is_empty()).collect();
    if !naming.contains(&true) {
        return None;
    }
    // Codes on a line of their own outrank those in a sentence. Such a line is a code
    // when the subject names one, or a line just before or after it does (not a number
    // alone far below "Code of conduct").
    let (mut alone, mut inline) = (Vec::new(), Vec::new());
    for (i, line) in lines.iter().enumerate() {
        if let Some(code) = whole_line(line) {
            if naming[0] || (named_near(&lines, &naming, i) && !labelled(&lines, &naming, i)) {
                alone.push(code);
            }
            continue;
        }
        inline.extend(in_sentence(line));
    }
    let pick = |found: Vec<String>| match found.split_first() {
        Some((first, rest)) if rest.iter().all(|c| c == first) => Some(Some(first.clone())),
        Some(_) => Some(None),
        None => None,
    };
    pick(alone).or_else(|| pick(inline)).flatten()
}

/// How many lines with words on them, before a code's own line, may name it.
const LINES_BEFORE: usize = 3;

/// Whether one of the few lines before line `i`, or the one after it, names a code (blank
/// lines are passed over).
fn named_near(lines: &[String], naming: &[bool], i: usize) -> bool {
    let filled = |&j: &usize| !lines[j].trim().is_empty();
    let mut before = (1..i).rev().filter(filled).take(LINES_BEFORE);
    let mut after = (i + 1..lines.len()).filter(filled).take(1);
    before.any(|j| naming[j]) || after.any(|j| naming[j])
}

/// Whether the line before line `i` is a label that is not a code's, so the number under
/// it is that label's value: a table's cells come one per line ("Hotel ID", then "12345").
/// Not asked when the subject names a code: the line may be a greeting or a logo's name.
fn labelled(lines: &[String], naming: &[bool], i: usize) -> bool {
    let Some(j) = (1..i).rev().find(|&j| !lines[j].trim().is_empty()) else {
        return false;
    };
    let line = lines[j].trim();
    !naming[j]
        && (line.ends_with(':')
            || (line.split_whitespace().count() <= 3
                && line.chars().next_back().is_some_and(char::is_alphanumeric)))
}

/// The start of `text`, at most `max` bytes, ending on a character's boundary.
fn cut(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A block's text, up to `max` bytes, with its links' words blanked: a link's text is not
/// a code. Its spans come in order and never overlap (`rich::Block`).
fn unlinked(block: &Block, max: usize) -> String {
    let text = cut(&block.text, max);
    let mut links = block
        .spans
        .iter()
        .filter(|s| s.link.is_some())
        .map(|s| s.range.clone())
        .take_while(|r| r.start < text.len())
        .peekable();
    text.char_indices()
        .map(|(i, ch)| {
            while links.next_if(|r| r.end <= i).is_some() {}
            if links.peek().is_some_and(|r| r.contains(&i)) {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

/// The digits of a line that is only a code ("319132", "319 132", "3 1 9 1 3 2").
fn whole_line(line: &str) -> Option<String> {
    let line = line.trim().trim_end_matches('.');
    if line.is_empty()
        || !line
            .chars()
            .all(|c| c.is_ascii_digit() || c == ' ' || c == '-')
    {
        return None;
    }
    let digits: String = line.chars().filter(char::is_ascii_digit).collect();
    let groups: Vec<&str> = line.split([' ', '-']).filter(|g| !g.is_empty()).collect();
    let even = match groups[..] {
        [_] => true,
        [a, b] => a.len() == b.len(),
        _ => groups.iter().all(|g| g.len() == 1),
    };
    ((4..=8).contains(&digits.len()) && even).then_some(digits)
}

/// Where the line names a code: the byte range of each such word.
fn names(line: &str) -> Vec<std::ops::Range<usize>> {
    let lower = line.to_lowercase();
    // Lowercasing can change byte lengths; such a line is read as it is.
    let text = if lower.len() == line.len() {
        lower.as_str()
    } else {
        line
    };
    let mut found = Vec::new();
    for (stem, starts, ends) in NAMES {
        for (at, _) in text.match_indices(stem) {
            let end = at + stem.len();
            let before = text[..at].chars().next_back();
            let after = text[end..].chars().next();
            let word = text[..at]
                .rsplit(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or_default();
            if (*starts && before.is_some_and(char::is_alphanumeric))
                || (*ends && after.is_some_and(char::is_alphanumeric))
                || NOT_CODES.contains(&[word, stem].concat().as_str())
                || other_kind(text, at, end)
                || (*stem == "otp" && names_the_bank(&text[end..]))
            {
                continue;
            }
            found.push(at..end);
        }
    }
    found
}

/// Whether "otp", with `after` following it, is OTP Bank's name ("OTP banka", "OTP Bank"),
/// not a one-time password.
fn names_the_bank(after: &str) -> bool {
    let next = after.trim_start_matches([' ', '-']);
    next.starts_with("bank") || next.starts_with("banca")
}

/// Whether the number at `start` has a company number's label right before it.
fn company_number(line: &str, start: usize) -> bool {
    let label = line[..start]
        .trim_end_matches(|c: char| !c.is_alphanumeric())
        .rsplit(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or_default()
        .to_lowercase();
    COMPANY_NUMBERS.contains(&label.as_str())
}

/// Whether a word right before or after the code's name makes it another kind of code.
fn other_kind(text: &str, at: usize, end: usize) -> bool {
    let word_before = text[..at]
        .trim_end_matches([' ', '-'])
        .rsplit(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or_default();
    let word_after = text[end..]
        .trim_start_matches(|c: char| c.is_alphanumeric())
        .trim_start_matches([' ', '-'])
        .split(|c: char| !c.is_alphanumeric())
        .find(|w| !w.is_empty() && *w != "de")
        .unwrap_or_default();
    // "Post" and the like name the code only when written apart from it, or as one word
    // ending in "code" ("postcode", "barcode").
    let mut before = OTHER.iter().chain(OTHER_BEFORE);
    OTHER.contains(&word_after) || before.any(|o| *o == word_before || text[..at].ends_with(o))
}

/// The code a sentence names: its one number, near the word for a code, with no
/// sentence's end between them.
fn in_sentence(line: &str) -> Option<String> {
    let names = names(line);
    if names.is_empty() {
        return None;
    }
    // A line of several numbers (backup codes, an order and its total) names none of them.
    let standing: Vec<_> = numbers(line)
        .into_iter()
        .filter(|m| {
            stands_alone(line, m.start, m.end)
                && !year(&line[m.clone()])
                && !company_number(line, m.start)
        })
        .collect();
    let [m] = &standing[..] else {
        return None;
    };
    let near = names.iter().any(|name| {
        let between = if name.end <= m.start {
            line.get(name.end..m.start)
        } else {
            line.get(m.end..name.start)
        };
        between.is_some_and(|between| {
            between.chars().count() <= NEAR
                && !between
                    .chars()
                    .any(|c| c.is_ascii_digit() || matches!(c, '.' | '!' | '?' | '。' | '\n'))
        })
    });
    near.then(|| {
        line[m.clone()]
            .chars()
            .filter(char::is_ascii_digit)
            .collect()
    })
}

/// Where the line has 4 to 8 digits, or two even groups ("123 456", "1234-5678").
fn numbers(line: &str) -> Vec<std::ops::Range<usize>> {
    let bytes = line.as_bytes();
    let run = |from: usize| {
        from + bytes[from..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if !bytes[at].is_ascii_digit() {
            at += 1;
            continue;
        }
        let end = run(at);
        let len = end - at;
        let second = (matches!(len, 3 | 4) && matches!(bytes.get(end), Some(b' ' | b'-')))
            .then(|| run(end + 1))
            .filter(|&e| e - (end + 1) == len);
        match second {
            Some(e) => found.push(at..e),
            None if (4..=8).contains(&len) => found.push(at..end),
            None => {}
        }
        at = second.unwrap_or(end);
    }
    found
}

/// Whether the number is a whole thing of its own: not part of a longer number or word,
/// a price, a time, a date, a phone number, an address or an order number.
fn stands_alone(line: &str, start: usize, end: usize) -> bool {
    let mut back = line[..start].chars().rev();
    let before = back.next();
    let ok_before = match before {
        None => true,
        // Google's "G-123456".
        Some('-') => {
            back.next().is_some_and(|c| c.is_ascii_uppercase())
                && back.next().is_none_or(|c| !c.is_alphanumeric())
        }
        // The last part of a number written in groups, as a phone number's "555 1234".
        Some(' ') => back.next().is_none_or(|c| !c.is_ascii_digit() && c != ')'),
        Some(c) => !joined(c) && !"$€£¥#+./:,@".contains(c),
    };
    let mut ahead = line[end..].chars();
    let ok_after = match ahead.next() {
        None => true,
        // The end of a sentence, not a decimal or a thousands separator.
        Some('.' | ',') => ahead.next().is_none_or(char::is_whitespace),
        // Or its first part.
        Some(' ') => ahead.next().is_none_or(|c| !c.is_ascii_digit()),
        Some(c) => !joined(c) && !"%/:-@€$".contains(c),
    };
    ok_before && ok_after
}

/// A character that would make the number part of a word ("A1234", "1234B"). Chinese,
/// Japanese and Korean write words and numbers together, so theirs do not.
fn joined(c: char) -> bool {
    c.is_alphanumeric()
        && !matches!(c as u32,
            0x3040..=0x30ff | 0x3400..=0x9fff | 0xac00..=0xd7af | 0xf900..=0xfaff | 0xff00..=0xffef)
}

/// A year: in a sentence, "2026" is a date, not a code.
fn year(number: &str) -> bool {
    number.len() == 4 && (number.starts_with("19") || number.starts_with("20"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(lines: &[&str]) -> Vec<Block> {
        crate::rich::from_text(lines.iter().map(|l| l.to_string()).collect())
    }

    fn found(subject: &str, lines: &[&str]) -> Option<String> {
        code(subject, &blocks(lines))
    }

    #[test]
    fn a_code_on_its_own_line_is_found() {
        let twitch = [
            "Hey there,",
            "Someone is trying to log in into Twitch with a new device.",
            "Location: Springfield, United States",
            "IP address: 65.130.39.249",
            "Please enter the following code to complete the login:",
            "319132",
            "Please note that this code will expire on December 11, 2026 10:50:00 pm UTC.",
        ];
        assert_eq!(
            found("Your Twitch Login Verification Code", &twitch),
            Some("319132".into())
        );
        assert_eq!(
            found("Sign in", &["Your code:", "482 913"]),
            Some("482913".into())
        );
        assert_eq!(
            found("Sign in", &["Your code:", "4 8 2 9 1 3"]),
            Some("482913".into())
        );
    }

    #[test]
    fn a_code_in_the_sentence_that_names_it_is_found() {
        let cases = [
            ("", "Your verification code is 482913."),
            ("", "Your one-time passcode: 4829"),
            ("Amazon", "Your One-Time Password is 482913"),
            ("482913 is your Instagram code", ""),
            ("G-482913 is your Google verification code", ""),
            ("", "Ihr Bestätigungscode lautet 482913"),
            ("", "Votre code de vérification est 482913."),
            ("", "Tu código es 482-913"),
            ("", "Ваш код подтверждения: 482913"),
            ("", "認証コードは482913です。"),
            ("", "您的验证码是482913，请勿泄露。"),
            ("", "인증번호 [482913]를 입력하세요"),
            ("", "Din engangskode er 482913"),
        ];
        for (subject, line) in cases {
            let want = if line.contains("4829 ") || line.ends_with("4829") {
                "4829"
            } else {
                "482913"
            };
            assert_eq!(
                found(subject, &[line]),
                Some(want.into()),
                "{subject}{line}"
            );
        }
    }

    #[test]
    fn numbers_that_are_not_codes_are_left() {
        let cases: [(&str, &[&str]); 13] = [
            (
                "Your order #482913 has shipped",
                &["Order #482913", "Tracking code 1Z999"],
            ),
            (
                "Receipt",
                &["Your code for returns is below.", "Total: $1234.00"],
            ),
            ("Save 20% today", &["Use promo code 482913 at checkout."]),
            ("Delivery", &["Postal code 90210, call 1-800-555-1234"]),
            ("Call us", &["Questions about your code?", "555-1234"]),
            ("Your code", &["The code will expire on December 11, 2026."]),
            ("Your code", &["Meet at 10:30, room 4821"]),
            ("Lunch", &["482913"]),
            ("Hi", &["My PIN number changed on 12/04/2026"]),
            (
                "Verification",
                &["Visit example.com/verify/482913 to confirm"],
            ),
            ("Your code", &["Your backup codes: 482913, 551234"]),
            ("Two codes", &["123456", "Your code", "654321"]),
            ("Barcode", &["barcode 482913"]),
        ];
        for (subject, lines) in cases {
            assert_eq!(found(subject, lines), None, "{subject} {lines:?}");
        }
    }

    #[test]
    fn a_linked_number_and_quoted_history_are_not_read() {
        let mut linked = blocks(&["Your code is 482913"]);
        linked[0].spans.push(crate::rich::Span {
            range: 13..19,
            bold: false,
            italic: false,
            code: false,
            link: Some("https://example.com/482913".into()),
        });
        assert_eq!(code("", &linked), None);
        let mut quoted = blocks(&["Your code is 482913"]);
        quoted[0].quote = 1;
        assert_eq!(code("", &quoted), None);
    }

    #[test]
    fn a_paragraph_is_read_line_by_line() {
        // Plain text keeps a paragraph's lines together, as HTML's <br> does.
        assert_eq!(
            found(
                "Sign in",
                &["Your verification code:\n482913\nIt expires soon."]
            ),
            Some("482913".into())
        );
        assert_eq!(
            found("", &["Your verification code is\n482913"]),
            Some("482913".into())
        );
    }

    #[test]
    fn a_number_alone_far_from_the_word_for_a_code_is_not_one() {
        let order = [
            "Thanks for your order!",
            "Order number",
            "48291375",
            "Shipping to",
            "Springfield",
            "Questions?",
            "Read our code of conduct.",
        ];
        assert_eq!(found("Your order", &order), None);
        assert_eq!(
            found(
                "Hello",
                &["Call us on", "555 1234", "if the code does not arrive."]
            ),
            None
        );
        assert_eq!(
            found("Hello", &["Enter the code at checkout or call 555 1234"]),
            None
        );
        assert_eq!(
            found("Hello", &["Enter the code at checkout or call (555) 1234"]),
            None
        );
    }

    #[test]
    fn a_long_message_is_read_only_at_its_start() {
        let mut long = "Your code is 482913. ".to_string();
        long.push_str(&"word https://example.com/x ".repeat(50_000));
        let mut blocks = crate::rich::from_text(vec![long]);
        assert!(blocks[0].spans.len() > 1000);
        let start = std::time::Instant::now();
        assert_eq!(code("", &blocks), Some("482913".into()));
        blocks[0].text.insert_str(0, &"é".repeat(READ));
        assert_eq!(code("", &blocks), None);
        assert!(start.elapsed() < std::time::Duration::from_millis(200));
    }

    #[test]
    fn a_booking_or_a_report_is_not_a_sign_in() {
        let cases: [(&str, &[&str]); 7] = [
            (
                "Reservation confirmation",
                &["SynXis hotel id", "12345", "Rate Code", "RACK"],
            ),
            (
                "Your booking code",
                &["Hotel ID", "12345", "Arrival: May 3"],
            ),
            ("Reservation", &["Hotel code: 12345"]),
            ("Reservation", &["Rate code RACK, hotel id 12345"]),
            ("Build failed", &["Exit code", "12345"]),
            ("Weekly report", &["Unicode error in hotel id 12345"]),
            ("Weekly report", &["Encoded payload for hotel 12345"]),
        ];
        for (subject, lines) in cases {
            assert_eq!(found(subject, lines), None, "{subject} {lines:?}");
        }
        assert_eq!(
            found("Ihr Anmeldecode", &["Ihr Anmeldecode lautet 482913"]),
            Some("482913".into())
        );
    }

    #[test]
    fn a_bank_named_otp_and_its_tax_number_are_not_a_code() {
        let footer = "\u{200b}OTP banka AD Podgorica, PIB 02239108, Bulevar revolucije 17\u{200b}";
        assert_eq!(found("Tvoja 2026. u brojkama", &["490", footer]), None);
        // Each reason is enough by itself.
        assert_eq!(found("", &["OTP banka AD Podgorica 02239108"]), None);
        assert_eq!(
            found("", &["Your code is sent by Acme, VAT: 02239108"]),
            None
        );
        // The bank's name in the subject does not make a number alone a code.
        assert_eq!(found("OTP Bank", &["Hello", "02239108"]), None);
        // Its real codes, and one-time passwords, still are.
        assert_eq!(
            found("OTP banka", &["Your code is 482913", footer]),
            Some("482913".into())
        );
        assert_eq!(found("", &["Your OTP is 482913"]), Some("482913".into()));
    }

    #[test]
    fn a_sign_in_code_is_found_whatever_line_is_over_it() {
        let subject = "Your verification code";
        for line in ["Hi Mira", "Acme", "Use this to sign in:"] {
            let code = found(subject, &[line, "482913"]);
            assert_eq!(code, Some("482913".into()), "{line}");
        }
        for line in [
            "Here is your code: 482913. Return to the app to enter it.",
            "482913 is your code. Return to the app.",
        ] {
            assert_eq!(found("Sign in", &[line]), Some("482913".into()), "{line}");
        }
    }

    #[test]
    fn the_same_code_twice_is_one_code() {
        assert_eq!(
            found("482913 is your code", &["Your code is 482913.", "482913"]),
            Some("482913".into())
        );
    }

    #[test]
    fn no_code_is_offered_on_mail_that_is_doubtful_or_the_accounts_own() {
        let blocks = crate::rich::from_text(vec!["Your code is 123456".into()]);
        let offer = |authenticity, bin, own| offered("Sign in", &blocks, authenticity, bin, own);
        let code = Some("123456".to_string());
        assert_eq!(offer(Authenticity::Pass, None, false), code);
        assert_eq!(offer(Authenticity::Unknown, None, false), code);
        assert_eq!(offer(Authenticity::Pass, Some(Bin::Trash), false), code);
        assert_eq!(offer(Authenticity::Fail, None, false), None);
        assert_eq!(offer(Authenticity::Pass, Some(Bin::Spam), false), None);
        assert_eq!(offer(Authenticity::Pass, None, true), None);
    }
}
