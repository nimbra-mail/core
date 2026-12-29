//! A reply's quoted history: the earlier messages it carries under what was written, which
//! the reader folds behind "•••" (as Gmail does).
//!
//! Only history that runs to the end of a message is folded, and only when it is told by
//! how mail clients write it:
//! - an attribution line with a date or address ("On …, Ana <ana@…> wrote:", and its
//!   common translations) over quoted text;
//! - a header block of an earlier message ("From:", then "Sent:", "To:", "Subject:" and
//!   the like, as Outlook writes it, also translated) or an "Original Message" line;
//! - text quoted the way replies quote it: "> " lines, `<blockquote type="cite">`, or the
//!   quote blocks of Gmail, Yahoo and Proton.
//!
//! Anything written after the quote (an answer between quoted lines) keeps it shown, as
//! does a forwarded message, a quote with nothing written above it, and a plain
//! `<blockquote>` with no attribution. When in doubt, all of the message shows.

use scraper::{Html, Node};

use crate::rich::{Block, Kind};

/// One line of a message, as the rules above read it.
#[derive(Default)]
struct Line {
    text: String,
    /// How deep in quotes (`<blockquote>`s) it is.
    quote: u8,
    /// Inside a quote a reply client made (`<blockquote type="cite">`, Gmail's).
    cited: bool,
    /// A dividing line.
    rule: bool,
    picture: bool,
}

impl Line {
    fn blank(&self) -> bool {
        self.text.is_empty() && !self.rule && !self.picture
    }

    /// How deep in quotes it is, "> " lines counted.
    fn depth(&self) -> usize {
        usize::from(self.quote)
            + self
                .text
                .chars()
                .take_while(|&c| c == '>' || c == ' ')
                .filter(|&c| c == '>')
                .count()
    }

    fn quoted(&self) -> bool {
        self.depth() > 0
    }

    /// Quoted as replies quote.
    fn cited(&self) -> bool {
        self.cited || self.text.starts_with('>')
    }
}

/// Where the history at the end of `lines` starts, if there is one and something was
/// written above it.
fn history(lines: &[Line]) -> Option<usize> {
    // The next line with something on it, for every line, found in one pass: looked for from
    // each line, a mail of only blank lines took minutes to open.
    let mut following = vec![None; lines.len()];
    for i in (1..lines.len()).rev() {
        following[i - 1] = if lines[i].blank() {
            following[i]
        } else {
            Some(i)
        };
    }
    let next = |i: usize| following.get(i).copied().flatten();
    // An attribution, alone or with the line before it (plain text wraps a long one).
    let attribution = |i: usize| {
        if !next(i).is_some_and(|j| lines[j].quoted()) {
            return None;
        }
        if is_attribution(&lines[i].text) {
            return Some(i);
        }
        let before = i
            .checked_sub(1)
            .filter(|&b| !lines[b].blank() && !lines[b].quoted())?;
        is_attribution(&format!("{} {}", lines[before].text, lines[i].text)).then_some(before)
    };
    let header = |i: usize| is_original_marker(&lines[i].text) || is_header(lines, i);
    // From each line on, whether there is only history: quotes, their attributions, rules
    // and blank lines, up to an earlier message's header (all under which is that
    // message's).
    let mut history_from = vec![true; lines.len() + 1];
    for (i, line) in lines.iter().enumerate().rev() {
        let attributes = attribution(i).is_some() || attribution(i + 1) == Some(i);
        history_from[i] = header(i)
            || (line.blank() || line.rule || line.quoted() || line.cited || attributes)
                && history_from[i + 1];
    }
    let mut start = (0..lines.len()).find_map(|i| {
        let start = if header(i) || lines[i].cited() {
            i
        } else {
            attribution(i)?
        };
        history_from[start].then_some(start)
    })?;
    // A forwarded message is what was sent, not history: one marked as forwarded above
    // the first header in it, at its depth.
    let depth = lines[start].depth();
    let end = (start..lines.len())
        .find(|&j| header(j))
        .map_or(lines.len(), |j| j + 1);
    if lines[..end]
        .iter()
        .any(|line| line.depth() == depth && is_forward_marker(&line.text))
    {
        return None;
    }
    // The space and dividing line over it go with it.
    while start > 0 && (lines[start - 1].blank() || lines[start - 1].rule) {
        start -= 1;
    }
    lines[..start]
        .iter()
        .any(|line| !line.blank())
        .then_some(start)
}

/// "On Fri, 4 Dec 2026 at 09:04, Ana <ana@example.com> wrote:" and its translations: a
/// line that ends in a colon, says "wrote" and has a date or an address in it. Zoho writes it
/// between dashes, with no colon ("---- On Fri, 4 Dec 2026 … wrote ----").
pub(crate) fn is_attribution(text: &str) -> bool {
    const WROTE: &str = "\
        wrote|schrieb|a écrit|escribió|ha scritto|schreef|escreveu|skrev|kirjoitti|napisał|\
        napsal|написал|írta|yazdı|写道|寫道|が書きました";
    let text = text.trim_end();
    let dashed = || {
        let inside = text.trim_start().strip_prefix("---")?;
        inside.strip_suffix("---")
    };
    let Some(said) = text.strip_suffix([':', '：']).or_else(dashed) else {
        return false;
    };
    let said = said.to_lowercase();
    text.chars().count() <= 400
        && WROTE.split('|').any(|w| said.contains(w))
        && said.contains(|c: char| c.is_ascii_digit() || c == '@')
}

/// The label of a header line ("From:", "Betreff :"), lowercased.
fn label(text: &str) -> Option<String> {
    let (label, _) = text.split_once([':', '：'])?;
    let label = label.trim().to_lowercase();
    (!label.is_empty() && label.chars().count() <= 20).then_some(label)
}

/// An earlier message's header block as Outlook writes it: a "From:" line, then at least
/// two more of its fields, in any of the common languages.
fn is_header(lines: &[Line], i: usize) -> bool {
    const FROM: &str =
        "from|von|de|van|da|från|fra|od|от|lähettäjä|kimden|发件人|寄件者|差出人|보낸 사람";
    const FIELDS: &str = "\
        sent|date|to|cc|subject|gesendet|datum|an|betreff|envoyé|à|objet|enviado|enviado el|\
        enviada em|fecha|data|para|asunto|assunto|verzonden|aan|onderwerp|inviato|a|oggetto|\
        skickat|till|ämne|sendt|til|emne|wysłano|do|temat|отправлено|дата|кому|тема|lähetetty|\
        vastaanottaja|aihe|gönderildi|tarih|kime|konu|发送时间|收件人|主题|日時|宛先|件名";
    if !label(&lines[i].text).is_some_and(|l| FROM.split('|').any(|f| f == l)) {
        return false;
    }
    lines[i + 1..]
        .iter()
        .filter(|line| !line.blank())
        .take_while(|line| label(&line.text).is_some_and(|l| FIELDS.split('|').any(|f| f == l)))
        .count()
        >= 2
}

/// "-----Original Message-----" and its translations.
fn is_original_marker(text: &str) -> bool {
    let text = text.trim().to_lowercase();
    text.starts_with("-----")
        && ["original", "ursprüngliche", "d'origine", "oorspronkelijk"]
            .iter()
            .any(|word| text.contains(word))
}

/// "---------- Forwarded message ---------", "Begin forwarded message:" and translations.
fn is_forward_marker(text: &str) -> bool {
    let text = text
        .trim_matches(|c: char| c == '-' || c == ':' || c.is_whitespace())
        .to_lowercase();
    text.chars().count() <= 40
        && "forwarded message|weitergeleitete nachricht|weitergeleiteten nachricht|\
            message transféré|message réexpédié|mensaje reenviado|messaggio inoltrato|\
            doorgestuurd bericht|mensagem encaminhada|mensagem reencaminhada|\
            vidarebefordrat meddelande"
            .split('|')
            .any(|marker| text.ends_with(marker))
}

/// A line of only dashes or underscores, as plain text divides a reply from its history.
fn is_rule(text: &str) -> bool {
    text.chars().count() >= 8 && text.chars().all(|c| c == '_' || c == '-')
}

/// Whether a message's own text (outside its quotes) carries another message: a forwarded
/// one ("---------- Forwarded message ---------"), an "Original Message" line, or an earlier
/// message's header block ("From:", "Sent:", "To:"). What follows is someone else's words.
pub fn carries_another_message(blocks: &[Block]) -> bool {
    let lines: Vec<Line> = blocks
        .iter()
        .filter(|block| block.quote == 0)
        .flat_map(|block| block.text.split('\n'))
        .map(|text| Line {
            text: text.trim().to_string(),
            ..Line::default()
        })
        .collect();
    (0..lines.len()).any(|i| {
        let text = &lines[i].text;
        is_forward_marker(text) || is_original_marker(text) || is_header(&lines, i)
    })
}

// ------------------------------------------------------------------ the app's reader

/// The index of the first block of a message's trailing history (see the module).
pub fn history_block(blocks: &[Block]) -> Option<usize> {
    let mut lines = Vec::new();
    let mut first_of = Vec::new();
    for (b, block) in blocks.iter().enumerate() {
        for text in block.text.split('\n') {
            first_of.push(b);
            let text = text.trim().to_string();
            lines.push(Line {
                rule: matches!(block.kind, Kind::Rule) || is_rule(&text),
                picture: matches!(block.kind, Kind::Image { .. }),
                quote: block.quote,
                cited: false,
                text,
            });
        }
    }
    let start = history(&lines)?;
    // A block is shown whole: history starting inside one starts at the next.
    let block = if start == 0 || first_of[start - 1] != first_of[start] {
        first_of[start]
    } else {
        first_of[start] + 1
    };
    (block < blocks.len()).then_some(block)
}

/// How many of `blocks`, from the first, hold what the sender of a message wrote: up to its
/// trailing history (`history_block`), or to a line under their words that says who wrote
/// the rest ("On 4 Dec, Ana wrote:"), as Yahoo quotes a message with no mark on its text.
pub fn written(blocks: &[Block]) -> usize {
    let own = history_block(blocks).unwrap_or(blocks.len());
    let words = |block: &Block| !block.text.trim().is_empty();
    let Some(first) = blocks.iter().position(words) else {
        return own;
    };
    blocks[..own]
        .iter()
        .skip(first + 1)
        .position(|block| block.quote == 0 && block.text.split('\n').any(is_attribution))
        .map_or(own, |at| first + 1 + at)
}

// ------------------------------------------------------------------ emails as sent

const SKIPPED: &[&str] = &[
    "head", "script", "style", "title", "template", "noscript", "svg", "iframe", "object",
];

const BLOCKS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "center",
    "dd",
    "div",
    "dl",
    "dt",
    "figure",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "li",
    "main",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "td",
    "th",
    "tr",
    "ul",
];

/// Classes of the blocks reply clients wrap the quoted message in.
const QUOTE_CLASSES: &[&str] = &["gmail_quote", "yahoo_quoted", "protonmail_quote"];

/// The email's HTML in two pages: without its trailing history (see the module), and
/// that history alone. `None` when it has none.
pub fn split(html: &str) -> Option<(String, String)> {
    let mut own = Html::parse_document(html);
    let (lines, starts) = lines_of(&own);
    let mut cut = starts[history(&lines)?];
    // Its containers go with it while it is the first thing in them (Outlook's line over
    // the header, Gmail's quote block), short of the body.
    while let Some(node) = own.tree.get(cut)
        && let Some(parent) = node.parent()
        && parent
            .value()
            .as_element()
            .is_some_and(|e| !matches!(e.name(), "body" | "html"))
        && node.prev_siblings().all(|n| match n.value() {
            Node::Text(text) => text.trim().is_empty(),
            Node::Element(_) => false,
            _ => true,
        })
    {
        cut = parent.id();
    }
    let mut history = own.clone();
    cut_off(&mut own, cut, true);
    cut_off(&mut history, cut, false);
    Some((own.html(), history.html()))
}

/// Takes out of the body all after `cut` and `cut` itself (`after`), or all before it.
fn cut_off(document: &mut Html, cut: ego_tree::NodeId, after: bool) {
    let Some(node) = document.tree.get(cut) else {
        return;
    };
    let mut gone: Vec<_> = after.then_some(cut).into_iter().collect();
    for n in std::iter::once(node).chain(node.ancestors()) {
        if n.value()
            .as_element()
            .is_some_and(|e| matches!(e.name(), "body" | "html"))
        {
            break;
        }
        if after {
            gone.extend(n.next_siblings().map(|s| s.id()));
        } else {
            gone.extend(n.prev_siblings().map(|s| s.id()));
        }
    }
    for id in gone {
        if let Some(mut node) = document.tree.get_mut(id) {
            node.detach();
        }
    }
}

/// The lines of an email's body, and the node each starts at (a block, a `<br>`, the
/// first text after a block), for cutting there.
fn lines_of(document: &Html) -> (Vec<Line>, Vec<ego_tree::NodeId>) {
    /// A walk of the body in document order, by a stack: mail can nest elements deeper
    /// than a thread's stack can follow.
    enum Step<'a> {
        Enter(ego_tree::NodeRef<'a, Node>),
        Leave { quote: u8, cited: u32 },
    }
    struct Lines {
        lines: Vec<Line>,
        starts: Vec<ego_tree::NodeId>,
        line: Line,
        start: Option<ego_tree::NodeId>,
        quote: u8,
        cited: u32,
    }
    impl Lines {
        /// Ends the line (kept if it starts at a node) and begins the next, at `start`.
        fn next(&mut self, start: Option<ego_tree::NodeId>) {
            let line = std::mem::take(&mut self.line);
            if let Some(at) = std::mem::replace(&mut self.start, start) {
                self.lines.push(line);
                self.starts.push(at);
            }
            self.line.quote = self.quote;
            self.line.cited = self.cited > 0;
        }
    }
    let mut out = Lines {
        lines: Vec::new(),
        starts: Vec::new(),
        line: Line::default(),
        start: None,
        quote: 0,
        cited: 0,
    };
    let Some(body) = document
        .root_element()
        .children()
        .find(|n| n.value().as_element().is_some_and(|e| e.name() == "body"))
    else {
        return (Vec::new(), Vec::new());
    };
    let mut steps: Vec<Step> = body.children().rev().map(Step::Enter).collect();
    while let Some(step) = steps.pop() {
        let node = match step {
            Step::Enter(node) => node,
            Step::Leave { quote, cited } => {
                (out.quote, out.cited) = (quote, cited);
                out.next(None);
                continue;
            }
        };
        let element = match node.value() {
            Node::Text(text) => {
                for word in text.split_whitespace() {
                    if !out.line.text.is_empty() {
                        out.line.text.push(' ');
                    }
                    out.line.text.push_str(word);
                    out.start.get_or_insert(node.id());
                }
                continue;
            }
            Node::Element(element) => element,
            _ => continue,
        };
        let name = element.name();
        let hidden = element.attr("style").is_some_and(|style| {
            let style = style.replace(char::is_whitespace, "").to_lowercase();
            style.contains("display:none") || style.contains("visibility:hidden")
        });
        if SKIPPED.contains(&name) || hidden {
            continue;
        }
        let quote_class = element.classes().any(|c| QUOTE_CLASSES.contains(&c));
        match name {
            "br" => out.next(Some(node.id())),
            "hr" => {
                out.next(Some(node.id()));
                out.line.rule = true;
                out.next(None);
            }
            "img" => {
                // 1x1 and similar are tracking pixels, not content.
                let tiny = |attr| {
                    element
                        .attr(attr)
                        .and_then(|v| v.trim_end_matches("px").parse::<u32>().ok())
                        .is_some_and(|v| v <= 3)
                };
                if !tiny("width") && !tiny("height") {
                    out.line.picture = true;
                    out.start.get_or_insert(node.id());
                }
            }
            _ if BLOCKS.contains(&name) || quote_class => {
                steps.push(Step::Leave {
                    quote: out.quote,
                    cited: out.cited,
                });
                if name == "blockquote" {
                    out.quote = out.quote.saturating_add(1);
                }
                if quote_class || name == "blockquote" && element.attr("type") == Some("cite") {
                    out.cited += 1;
                }
                out.next(Some(node.id()));
                steps.extend(node.children().rev().map(Step::Enter));
            }
            _ => steps.extend(node.children().rev().map(Step::Enter)),
        }
    }
    out.next(None);
    for line in &mut out.lines {
        line.rule |= is_rule(&line.text);
    }
    (out.lines, out.starts)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text an email shows once its history is left out.
    fn shown(html: &str) -> String {
        let (html, _) = split(html).expect("history left out");
        let document = Html::parse_document(&html);
        let text = document.root_element().text().collect::<Vec<_>>().join(" ");
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn gmail() {
        let html = "<div dir=\"ltr\">Thanks, see you then.<div><br></div><div>Ana</div></div><br>\
            <div class=\"gmail_quote gmail_quote_container\"><div dir=\"ltr\" class=\"gmail_attr\">\
            On Fri, Dec 4, 2026 at 9:04 AM Ben Ortiz &lt;ben@example.com&gt; wrote:<br></div>\
            <blockquote class=\"gmail_quote\" style=\"margin:0px 0px 0px 0.8ex;border-left:1px solid \
            rgb(204,204,204);padding-left:1ex\"><div dir=\"ltr\">Lunch on Friday?</div></blockquote></div>";
        assert_eq!(shown(html), "Thanks, see you then. Ana");
        let cut = split(html).unwrap().0;
        assert!(!cut.contains("gmail_quote") && !cut.contains("Lunch"));
        // The history alone, for under the toggle.
        let (_, history) = split(html).unwrap();
        assert!(history.contains("Lunch") && !history.contains("Thanks"));
    }

    #[test]
    fn apple_mail() {
        // The attribution is inside the quote.
        let html = "<html><body dir=\"auto\"><div dir=\"ltr\">Running late, 10:30?</div>\
            <div dir=\"ltr\"><br><blockquote type=\"cite\">On Dec 4, 2026, at 10:02 AM, Ben Ortiz \
            &lt;ben@example.com&gt; wrote:<br><br></blockquote></div><blockquote type=\"cite\">\
            <div dir=\"ltr\">Hi Ana<div>Are we on for 10?</div></div></blockquote></body></html>";
        assert_eq!(shown(html), "Running late, 10:30?");
    }

    #[test]
    fn outlook_desktop() {
        let html = "<html><body lang=EN-US><div class=WordSection1><p class=MsoNormal>Sounds good.\
            <o:p></o:p></p><p class=MsoNormal><o:p>&nbsp;</o:p></p><div><div style='border:none;\
            border-top:solid #E1E1E1 1.0pt;padding:3.0pt 0in 0in 0in'><p class=MsoNormal><b>From:</b> \
            Ben Ortiz &lt;ben@example.com&gt;<br><b>Sent:</b> Sunday, December 22, 2019 7:09 AM<br>\
            <b>To:</b> Ana Lima &lt;ana@example.com&gt;<br><b>Subject:</b> Follow-up<o:p></o:p></p>\
            </div></div><p class=MsoNormal>Can we move the call?<o:p></o:p></p></div></body></html>";
        assert_eq!(shown(html), "Sounds good.");
        // The bordered line over the header goes too.
        assert!(!split(html).unwrap().0.contains("border-top"));
    }

    #[test]
    fn outlook_on_the_web_and_its_translations() {
        let html = "<div dir=\"ltr\">Noted.</div><div id=\"appendonsend\"></div>\
            <hr style=\"display:inline-block;width:98%\" tabindex=\"-1\"><div id=\"divRplyFwdMsg\" \
            dir=\"ltr\"><font face=\"Calibri, sans-serif\"><b>From:</b> Ben Ortiz<br><b>Sent:</b> \
            Friday, December 4, 2026 9:04 AM<br><b>To:</b> Ana Lima<br><b>Subject:</b> Re: Plan</font>\
            <div>&nbsp;</div></div><div>Old text</div>";
        assert_eq!(shown(html), "Noted.");
        assert!(!split(html).unwrap().0.contains("<hr"));
        let html = "<p>Danke.</p><p><b>Von:</b> Ben Ortiz<br><b>Gesendet:</b> Freitag, 4. Dezember \
            2026 09:04<br><b>An:</b> Ana Lima<br><b>Betreff:</b> Plan</p><p>Alt</p>";
        assert_eq!(shown(html), "Danke.");
        let html = "<p>Merci.</p><p><b>De :</b> Ben Ortiz<br><b>Envoyé :</b> vendredi 4 décembre \
            2026 09:04<br><b>À :</b> Ana Lima<br><b>Objet :</b> Plan</p><p>Ancien</p>";
        assert_eq!(shown(html), "Merci.");
    }

    #[test]
    fn thunderbird_yahoo_and_proton() {
        let html = "<p>Fine by me.</p><div class=\"moz-cite-prefix\">On 12/4/26 9:04 AM, Ben Ortiz \
            wrote:<br></div><blockquote type=\"cite\" cite=\"mid:1@example.com\">Lunch?</blockquote>";
        assert_eq!(shown(html), "Fine by me.");
        let html = "<div>Yes!</div><div id=\"yahoo_quoted_1\" class=\"yahoo_quoted\"><div>On Friday, \
            December 4, 2026, 09:04:11 AM PST, Ben Ortiz &lt;ben@example.com&gt; wrote:</div><div>\
            Lunch?</div></div>";
        assert_eq!(shown(html), "Yes!");
        let html = "<div>Sure.</div><div class=\"protonmail_quote\">On Friday, December 4th, 2026 at \
            9:04 AM, Ben Ortiz &lt;ben@example.com&gt; wrote:<br><blockquote class=\"protonmail_quote\" \
            type=\"cite\">Lunch?</blockquote></div>";
        assert_eq!(shown(html), "Sure.");
    }

    #[test]
    fn other_languages_say_who_wrote() {
        for attribution in [
            "Am Fr., 4. Dez. 2026 um 09:04 Uhr schrieb Ben Ortiz &lt;ben@example.com&gt;:",
            "Le ven. 4 déc. 2026 à 09:04, Ben Ortiz &lt;ben@example.com&gt; a écrit :",
            "El vie, 4 dic 2026 a las 9:04, Ben Ortiz (&lt;ben@example.com&gt;) escribió:",
            "Op vr 4 dec 2026 om 09:04 schreef Ben Ortiz &lt;ben@example.com&gt;:",
        ] {
            let html = format!("<p>Ok.</p><div>{attribution}</div><blockquote>Old</blockquote>");
            assert_eq!(shown(&html), "Ok.", "{attribution}");
        }
    }

    #[test]
    fn nested_history_goes_from_the_first_quote() {
        let html = "<p>Agreed.</p><p><b>From:</b> Ben<br><b>Sent:</b> Friday<br><b>To:</b> Ana</p>\
            <p>Why not?</p><p><b>From:</b> Ana<br><b>Sent:</b> Thursday<br><b>To:</b> Ben</p><p>No.</p>";
        assert_eq!(shown(html), "Agreed.");
    }

    /// A mail of a few hundred kilobytes of blank lines froze the app for minutes.
    #[test]
    fn a_mail_of_blank_lines_opens_at_once() {
        let blank = "<br>".repeat(50_000);
        let started = std::time::Instant::now();
        assert!(split(&format!("<p>Hi</p>{blank}<p>Bye</p>")).is_none());
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn what_is_not_history_is_shown() {
        for html in [
            // No quote at all.
            "<p>Hello</p><p>See you Friday.</p>",
            // Answers between quoted lines.
            "<p>On Fri, Dec 4, 2026 at 9:04 AM Ben &lt;ben@example.com&gt; wrote:</p>\
             <blockquote type=\"cite\">Lunch?</blockquote><p>Yes.</p>\
             <blockquote type=\"cite\">Where?</blockquote><p>Downtown.</p>",
            // A quote of something, with no attribution.
            "<p>As the saying goes:</p><blockquote>Less is more.</blockquote>",
            "<p>Here is what Ben wrote:</p><blockquote>Less is more.</blockquote>",
            // Nothing written above it.
            "<div class=\"gmail_quote\">On Fri, Dec 4, 2026 Ben &lt;ben@example.com&gt; wrote:\
             <blockquote>Lunch?</blockquote></div>",
            // Forwarded, by Gmail, Apple Mail and as plain text.
            "<div dir=\"ltr\">FYI<br><br><div class=\"gmail_quote\"><div dir=\"ltr\" \
             class=\"gmail_attr\">---------- Forwarded message ---------<br>From: <b>Stripe</b> \
             &lt;billing@example.com&gt;<br>Date: Fri, Dec 4, 2026 at 9:04 AM<br>Subject: Receipt\
             <br>To: &lt;ana@example.com&gt;<br></div><br><p>Your receipt</p></div></div>",
            "<div>FYI</div><div><br><blockquote type=\"cite\"><div>Begin forwarded message:</div>\
             <br><div><b>From: </b>Stripe</div><div><b>Subject: </b>Receipt</div><div><b>Date: \
             </b>December 4, 2026</div><div><b>To: </b>Ana</div><br><div>Your receipt</div>\
             </blockquote></div>",
        ] {
            assert_eq!(split(html), None, "{html}");
        }
    }

    #[test]
    fn a_reply_to_a_forward_leaves_out_the_forward() {
        let html = "<div>Paid, thanks.</div><div class=\"gmail_quote\"><div class=\"gmail_attr\">On \
            Fri, Dec 4, 2026 at 9:04 AM Ben &lt;ben@example.com&gt; wrote:</div><blockquote \
            class=\"gmail_quote\"><div>FYI</div><div class=\"gmail_quote\"><div class=\"gmail_attr\">\
            ---------- Forwarded message ---------<br>From: Stripe<br>Date: Fri<br>Subject: Receipt\
            </div><p>Your receipt</p></div></blockquote></div>";
        assert_eq!(shown(html), "Paid, thanks.");
    }

    #[test]
    fn the_end_of_inline_answers_is_left_out() {
        let html = "<p>On Fri, Dec 4, 2026 Ben &lt;ben@example.com&gt; wrote:</p>\
             <blockquote type=\"cite\">Lunch?</blockquote><p>Yes.</p>\
             <blockquote type=\"cite\">Where?<br>Ben</blockquote>";
        assert!(shown(html).ends_with("Lunch? Yes."));
    }

    fn texts(blocks: &[Block]) -> Vec<&str> {
        blocks.iter().map(|b| b.text.as_str()).collect()
    }

    fn own(blocks: &[Block]) -> Vec<&str> {
        texts(&blocks[..history_block(blocks).expect("history found")])
    }

    #[test]
    fn plain_text() {
        let blocks = crate::rich::from_text(vec![
            "Hi Ana,".into(),
            "Works for me.".into(),
            "On Fri, Dec 4, 2026 at 9:04 AM Ben Ortiz <ben@example.com>\nwrote:".into(),
            "> Lunch on Friday?\n>\n> Ben".into(),
        ]);
        assert_eq!(own(&blocks), ["Hi Ana,", "Works for me."]);
        let blocks = crate::rich::from_text(vec![
            "Noted.".into(),
            "-----Original Message-----\nFrom: Ben\nSent: Friday\nTo: Ana".into(),
            "Old".into(),
        ]);
        assert_eq!(own(&blocks), ["Noted."]);
        let blocks = crate::rich::from_text(vec![
            "Noted.".into(),
            "________________________________".into(),
            "From: Ben\nSent: Friday\nTo: Ana\nSubject: Plan".into(),
            "Old".into(),
        ]);
        assert_eq!(own(&blocks), ["Noted."]);
        // Interleaved, forwarded, or nothing above it: shown whole.
        for paragraphs in [
            vec!["> Lunch?", "Yes.", "> Where?", "Downtown."],
            vec![
                "FYI",
                "---------- Forwarded message ---------\nFrom: Stripe\nDate: Fri\nTo: Ana",
            ],
            vec!["> Lunch?"],
        ] {
            let blocks = crate::rich::from_text(paragraphs.iter().map(|p| p.to_string()).collect());
            assert_eq!(history_block(&blocks), None, "{paragraphs:?}");
        }
    }

    #[test]
    fn what_was_written_ends_where_someone_else_s_words_start() {
        let written = |paragraphs: &[&str]| {
            super::written(&crate::rich::from_text(
                paragraphs.iter().map(|p| p.to_string()).collect(),
            ))
        };
        let said = "On Fri, Dec 4, 2026, Ben Ortiz <ben@example.com> wrote:";
        assert_eq!(written(&["Fine.", said, "Lunch?"]), 1);
        assert_eq!(written(&["Fine.", said, "> Lunch?"]), 1);
        // Nothing above it, or none: all of it.
        assert_eq!(written(&[said, "Lunch?"]), 2);
        assert_eq!(written(&["Fine.", "Lunch?"]), 2);
    }

    #[test]
    fn the_app_s_reader() {
        // As the app's reader has an Outlook reply: one block for the header's lines.
        let blocks = crate::rich::from_html(
            "<p>Sounds good.</p><div style='border-top:solid #E1E1E1 1.0pt'><p><b>From:</b> Ben\
             <br><b>Sent:</b> Friday<br><b>To:</b> Ana</p></div><p>Old</p>",
        );
        assert_eq!(own(&blocks), ["Sounds good."]);
        // And Thunderbird's, with its quote.
        let blocks = crate::rich::from_html(
            "<p>Fine.</p><div class=\"moz-cite-prefix\">On 12/4/26 9:04 AM, Ben wrote:</div>\
             <blockquote type=\"cite\"><p>Lunch?</p></blockquote>",
        );
        assert_eq!(own(&blocks), ["Fine."]);
    }
}
