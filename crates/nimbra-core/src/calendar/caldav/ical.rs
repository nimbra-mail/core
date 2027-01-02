//! iCalendar files (RFC 5545) as a CalDAV server keeps them. A file is read whole and written
//! back with all that was in it, known here or not: what other apps keep there is not lost
//! when Nimbra changes a title.

use anyhow::{Result, anyhow};

/// How far components are looked for in one another. A calendar has two levels, with alarms.
const DEEPEST: usize = 6;
/// The most lines read of one file, and the most parameters of one line.
const MOST_LINES: usize = 200_000;
const MOST_PARAMS: usize = 200;
/// The longest line written, in bytes, as the RFC has it.
const WIDEST: usize = 75;

/// One line: `NAME;PARAM=VALUE:VALUE`, its value as it is written. One that is not written so
/// has no name, and is all value: it is written back as it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Line {
    pub name: String,
    /// Each as it is written, quotes included. Some have no value at all.
    params: Vec<(String, Option<String>)>,
    pub value: String,
}

impl Line {
    pub fn new(name: &str, value: impl Into<String>) -> Self {
        Line {
            name: name.into(),
            params: Vec::new(),
            value: value.into(),
        }
    }

    pub fn text(name: &str, text: &str) -> Self {
        Self::new(name, escaped(text))
    }

    pub fn with(mut self, name: &str, value: &str) -> Self {
        self.set_param(name, value);
        self
    }

    pub fn param(&self, name: &str) -> Option<String> {
        let (_, value) = self.params.iter().find(|(known, _)| known == name)?;
        Some(unquoted(value.as_deref()?))
    }

    /// The names of its parameters.
    pub fn params(&self) -> impl Iterator<Item = &str> {
        self.params.iter().map(|(name, _)| name.as_str())
    }

    /// Whether a parameter is this word, whatever its case.
    pub fn is(&self, name: &str, word: &str) -> bool {
        self.param(name)
            .is_some_and(|value| value.eq_ignore_ascii_case(word))
    }

    pub fn set_param(&mut self, name: &str, value: &str) {
        self.unset_param(name);
        self.params.push((name.into(), Some(quoted(value))));
    }

    pub fn unset_param(&mut self, name: &str) {
        self.params.retain(|(known, _)| known != name);
    }

    /// Its value as text, without the marks it is written with.
    pub fn said(&self) -> String {
        unescaped(&self.value)
    }

    fn parse(text: &str) -> Result<Self> {
        let mut parts = Vec::new();
        let (mut from, mut is_quoted) = (0, false);
        let mut value = None;
        for (at, c) in text.char_indices() {
            match c {
                '"' => is_quoted = !is_quoted,
                ';' if !is_quoted => {
                    if parts.len() > MOST_PARAMS {
                        return Err(anyhow!("this calendar is broken"));
                    }
                    parts.push(&text[from..at]);
                    from = at + 1;
                }
                ':' if !is_quoted => {
                    parts.push(&text[from..at]);
                    value = Some(&text[at + 1..]);
                    break;
                }
                _ => {}
            }
        }
        let mut parts = parts.into_iter();
        let name = parts.next().unwrap_or_default().trim();
        let (Some(value), false) = (value, name.is_empty()) else {
            return Ok(Line::new("", text));
        };
        let params = parts.map(|part| match part.split_once('=') {
            Some((name, value)) => (name.trim().to_ascii_uppercase(), Some(value.to_string())),
            None => (part.trim().to_ascii_uppercase(), None),
        });
        Ok(Line {
            params: params.collect(),
            value: value.to_string(),
            name: name.to_ascii_uppercase(),
        })
    }

    fn write(&self, to: &mut String) {
        let mut line = self.name.clone();
        for (name, value) in &self.params {
            line.push_str(&format!(";{name}"));
            line.extend(value.iter().flat_map(|value| ["=", value]));
        }
        if !self.name.is_empty() {
            line.push(':');
        }
        line.push_str(&self.value);
        let mut width = 0;
        for c in line.chars().filter(|c| !matches!(c, '\r' | '\n')) {
            if width + c.len_utf8() > WIDEST {
                to.push_str("\r\n ");
                width = 1;
            }
            to.push(c);
            width += c.len_utf8();
        }
        to.push_str("\r\n");
    }
}

/// What is between a `BEGIN` and its `END`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Component {
    pub name: String,
    pub lines: Vec<Line>,
    pub inside: Vec<Component>,
}

impl Component {
    pub fn new(name: &str) -> Self {
        Component {
            name: name.into(),
            lines: Vec::new(),
            inside: Vec::new(),
        }
    }

    /// The first calendar in `text`.
    pub fn parse(text: &str) -> Result<Self> {
        let mut open: Vec<Component> = Vec::new();
        for text in unfolded(text).take(MOST_LINES) {
            if text.trim().is_empty() {
                continue;
            }
            let line = Line::parse(&text)?;
            match line.name.as_str() {
                "BEGIN" => {
                    let name = line.value.trim().to_ascii_uppercase();
                    if open.len() >= DEEPEST || (open.is_empty() && name != "VCALENDAR") {
                        return Err(anyhow!("this is not a calendar"));
                    }
                    open.push(Component::new(&name));
                }
                "END" => {
                    let done = open
                        .pop()
                        .ok_or_else(|| anyhow!("this is not a calendar"))?;
                    if !line.value.trim().eq_ignore_ascii_case(&done.name) {
                        return Err(anyhow!("this calendar is broken"));
                    }
                    match open.last_mut() {
                        Some(around) => around.inside.push(done),
                        None => return Ok(done),
                    }
                }
                _ => {
                    if let Some(open) = open.last_mut() {
                        open.lines.push(line);
                    }
                }
            }
        }
        Err(anyhow!("this calendar is cut short"))
    }

    pub fn write(&self) -> String {
        let mut text = String::new();
        self.write_to(&mut text);
        text
    }

    fn write_to(&self, to: &mut String) {
        Line::new("BEGIN", &self.name[..]).write(to);
        for line in &self.lines {
            line.write(to);
        }
        for inside in &self.inside {
            inside.write_to(to);
        }
        Line::new("END", &self.name[..]).write(to);
    }

    pub fn get(&self, name: &str) -> Option<&Line> {
        self.lines.iter().find(|line| line.name == name)
    }

    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Line> {
        self.lines.iter().filter(move |line| line.name == name)
    }

    /// Its text, `""` when it has none.
    pub fn said(&self, name: &str) -> String {
        self.get(name).map(Line::said).unwrap_or_default()
    }

    /// Whether it says this word, whatever its case.
    pub fn is(&self, name: &str, word: &str) -> bool {
        self.get(name)
            .is_some_and(|line| line.value.trim().eq_ignore_ascii_case(word))
    }

    /// Puts `line` where the one of its name was, and takes any other of that name away.
    pub fn set(&mut self, line: Line) {
        let name = line.name.clone();
        match self.lines.iter_mut().find(|known| known.name == name) {
            Some(known) => *known = line,
            None => return self.lines.push(line),
        }
        let mut is_first = true;
        self.lines
            .retain(|known| known.name != name || std::mem::take(&mut is_first));
    }

    pub fn unset(&mut self, names: &[&str]) {
        self.lines
            .retain(|line| !names.contains(&line.name.as_str()));
    }

    /// Sets a text, or takes it away when it is empty.
    pub fn set_text(&mut self, name: &str, text: &str) {
        match text.trim().is_empty() {
            true => self.unset(&[name]),
            false => self.set(Line::text(name, text)),
        }
    }

    pub fn children<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Component> {
        self.inside.iter().filter(move |inside| inside.name == name)
    }
}

/// The lines of a file, those that were folded made one again.
fn unfolded(text: &str) -> impl Iterator<Item = String> {
    let lines = text.trim_start_matches('\u{feff}').split('\n');
    let mut lines = lines
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .peekable();
    std::iter::from_fn(move || {
        let mut whole = lines.next()?.to_string();
        while let Some(more) = lines.peek().and_then(|line| line.strip_prefix([' ', '\t'])) {
            whole.push_str(more);
            lines.next();
        }
        Some(whole)
    })
}

fn unescaped(text: &str) -> String {
    let mut said = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n' | 'N') => said.push('\n'),
                Some(other) => said.push(other),
                None => {}
            },
            c => said.push(c),
        }
    }
    said
}

fn escaped(text: &str) -> String {
    let mut written = String::with_capacity(text.len());
    for c in text.replace("\r\n", "\n").chars() {
        match c {
            '\\' | ';' | ',' => written.extend(['\\', c]),
            '\n' | '\r' => written.push_str("\\n"),
            c if c.is_control() && c != '\t' => {}
            c => written.push(c),
        }
    }
    written
}

/// A parameter's value without its quotes, and with what RFC 6868 writes otherwise.
fn unquoted(value: &str) -> String {
    let value = value.trim().trim_matches('"');
    let mut said = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        let other = match (c, chars.peek()) {
            ('^', Some('n')) => '\n',
            ('^', Some('\'')) => '"',
            ('^', Some('^')) => '^',
            _ => {
                said.push(c);
                continue;
            }
        };
        chars.next();
        said.push(other);
    }
    said
}

fn quoted(value: &str) -> String {
    let mut written = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '^' => written.push_str("^^"),
            '"' => written.push_str("^'"),
            '\n' => written.push_str("^n"),
            c if c.is_control() => {}
            c => written.push(c),
        }
    }
    match written.contains([':', ';', ',']) {
        true => format!("\"{written}\""),
        false => written,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nX-WR-CALNAME:Work\r\nBEGIN:VEVENT\r\n\
        UID:1\r\nSUMMARY;LANGUAGE=en:Lunch\\, then\\ncoffee\r\nATTENDEE;CN=\"Kovac; Leo\";\
        X-NUM-GUESTS=0:mailto:leo@example.org\r\nX-MOZ-GENERATION:3\r\nBEGIN:VALARM\r\n\
        TRIGGER:-PT15M\r\nACTION:DISPLAY\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn a_file_is_written_back_with_all_that_was_in_it() {
        let read = Component::parse(FILE).unwrap();
        assert_eq!(Component::parse(&read.write()).unwrap(), read);
        let event = read.children("VEVENT").next().unwrap();
        assert_eq!(event.said("SUMMARY"), "Lunch, then\ncoffee");
        let guest = event.get("ATTENDEE").unwrap();
        assert_eq!(guest.param("CN").as_deref(), Some("Kovac; Leo"));
        assert_eq!(guest.value, "mailto:leo@example.org");
        assert!(read.write().contains("X-MOZ-GENERATION:3"));
    }

    #[test]
    fn what_is_not_understood_is_written_back_as_it_was() {
        let odd = "X-ODD;FLAG;A=1:yes\r\nNo colon at all\r\nX-Q;A=\"b:c\r\n:no name\r\n";
        let text = FILE.replace("X-MOZ", &format!("{odd}X-MOZ"));
        let written = Component::parse(&text).unwrap().write();
        for line in odd.lines() {
            assert!(written.contains(&format!("\r\n{line}\r\n")), "{line}");
        }
        let endless = format!(
            "BEGIN:VCALENDAR\r\nX{}:1\r\nEND:VCALENDAR",
            ";A=1".repeat(9_000)
        );
        assert!(Component::parse(&endless).is_err());
    }

    #[test]
    fn long_lines_are_folded_between_letters() {
        let title = "Réunion à l'été, ".repeat(20);
        let mut event = Component::new("VCALENDAR");
        event.set_text("SUMMARY", &title);
        let text = event.write();
        assert!(text.split("\r\n").all(|line| line.len() <= WIDEST));
        assert_eq!(Component::parse(&text).unwrap().said("SUMMARY"), title);
    }

    #[test]
    fn what_someone_typed_cannot_add_a_line() {
        let mut event = Component::new("VCALENDAR");
        event.set_text("SUMMARY", "Hi\r\nATTENDEE:mailto:eve@example.org");
        event.set(Line::new("ORGANIZER", "mailto:a@b.c").with("CN", "A\"\r\nX:1;Y=2"));
        let read = Component::parse(&event.write()).unwrap();
        assert_eq!(read.lines.len(), 2);
        assert_eq!(read.lines[1].param("CN").as_deref(), Some("A\"\nX:1;Y=2"));
    }

    #[test]
    fn what_is_no_calendar_is_refused() {
        for text in [
            "",
            "<html></html>",
            "BEGIN:VCARD\nEND:VCARD",
            "BEGIN:VCALENDAR\nBEGIN:VEVENT\nEND:VCALENDAR",
            "BEGIN:VCALENDAR\nVERSION:2.0",
            &"BEGIN:VCALENDAR\n".repeat(50),
        ] {
            assert!(Component::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_value_takes_the_place_of_every_one_of_its_name() {
        let mut event = Component::new("VEVENT");
        for value in ["1", "2", "3"] {
            event.lines.push(Line::new("SEQUENCE", value));
        }
        event.set(Line::new("SEQUENCE", "4"));
        assert_eq!(event.lines, [Line::new("SEQUENCE", "4")]);
    }
}
