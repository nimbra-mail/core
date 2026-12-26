//! Signatures: the HTML a signature may hold, and the forms it is shown and sent in.
//!
//! A signature is pasted from anywhere (another mail app, a web page, a generator), so it is
//! treated like mail from a stranger. It is parsed by a real HTML parser (html5ever, through
//! `scraper`) and written out again from an allowlist: simple formatting, tables, links to
//! `http`, `https` and `mailto`, and images from `http` or `https`. Scripts, styles, frames,
//! forms, SVG and the like go with everything in them; every `on…` handler, class and id goes;
//! inline styles keep a short list of plain properties whose values cannot load or run
//! anything. What comes out is all this app ever stores, sends or shows.
//!
//! The editor and the Preview load nothing remote, so there each image is a small
//! placeholder (`for_display`); only the message that is sent has the real images.

use scraper::{ElementRef, Html, Node};

/// The longest a signature's name may be, in characters.
pub const NAME_LIMIT: usize = 60;
/// The most HTML a signature may have, in bytes (after cleaning).
pub const HTML_LIMIT: usize = 20 * 1024;
/// Anything longer is not even parsed: it could never fit.
const INPUT_LIMIT: usize = 256 * 1024;
/// Elements nested deeper than this are flattened to their text.
const MAX_DEPTH: usize = 48;
/// A forwarded message's limits (`clean_message`): mail is longer and nests deeper (tables
/// in tables) than a signature, and keeps its own pictures.
const MESSAGE_INPUT_LIMIT: usize = 4 * 1024 * 1024;
const MESSAGE_LIMIT: usize = 2 * 1024 * 1024;
const MESSAGE_DEPTH: usize = 128;

/// Dropped with everything inside them.
const DROPPED: &[&str] = &[
    "script",
    "style",
    "head",
    "title",
    "meta",
    "link",
    "base",
    "template",
    "iframe",
    "frame",
    "frameset",
    "object",
    "embed",
    "applet",
    "param",
    "svg",
    "math",
    "noscript",
    "noembed",
    "noframes",
    "form",
    "input",
    "button",
    "select",
    "option",
    "optgroup",
    "textarea",
    "label",
    "fieldset",
    "legend",
    "datalist",
    "output",
    "video",
    "audio",
    "source",
    "track",
    "canvas",
    "picture",
    "map",
    "area",
    "dialog",
    "portal",
    "xmp",
    "plaintext",
    "listing",
];

/// Kept, with the attributes `attribute` allows. Anything else is unwrapped: its text stays.
const KEPT: &[&str] = &[
    "p",
    "div",
    "span",
    "br",
    "hr",
    "b",
    "strong",
    "i",
    "em",
    "u",
    "s",
    "strike",
    "small",
    "big",
    "sub",
    "sup",
    "a",
    "ul",
    "ol",
    "li",
    "blockquote",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "pre",
    "code",
    "font",
    "center",
    "img",
    "table",
    "thead",
    "tbody",
    "tfoot",
    "tr",
    "td",
    "th",
];

/// How a signature's own pictures (`signature_pictures`) stand on a line of text: the
/// text beside one centred on it, in every form the signature takes (kept, shown, sent),
/// whatever style it came with.
const PICTURE_STYLE: &str = "vertical-align:middle";

/// What the formatted text editor (`editor.html`) keeps: a signature made only of these can
/// be edited there without losing anything.
const SIMPLE: &[&str] = &[
    "p",
    "div",
    "br",
    "b",
    "strong",
    "i",
    "em",
    "u",
    "s",
    "strike",
    "span",
    "font",
    "a",
    "ul",
    "ol",
    "li",
    "blockquote",
    "h1",
    "h2",
    "h3",
    "pre",
    "code",
    // Only the signature's own pictures (`signature_pictures`): see `open_tag`.
    "img",
    // Only a picture beside the text (`beside`): see `fits_text_editor`.
    "table",
    "tbody",
    "tr",
    "td",
];

/// A picture beside the text, as the text editor lays it out (`editor.html`): a table of
/// one row, the picture in the first cell, the text in the second, centred on each other.
/// The only table the text editor keeps (`fits_text_editor`).
fn beside(picture: &str, text: &str) -> String {
    format!(
        "<table border=\"0\" cellpadding=\"0\" cellspacing=\"0\"><tbody><tr><td valign=\"middle\" style=\"padding-right:16px\">{picture}</td><td valign=\"middle\">{text}</td></tr></tbody></table>"
    )
}

/// Kept in a forwarded message as well (`Profile::Message`): table columns and captions.
const MESSAGE_KEPT: &[&str] = &["colgroup", "col", "caption"];

/// Elements with no end tag.
const VOID: &[&str] = &["br", "hr", "img", "col"];

/// Kept in a forwarded message's styles as well, with the same value check: what email
/// templates lean on. `background` only with a plain value (never `url(`, which the value
/// check refuses), and Outlook's own `mso-` properties.
const MESSAGE_STYLE_PROPERTIES: &[&str] = &[
    "background",
    "font",
    "float",
    "clear",
    "text-indent",
    "text-shadow",
    "box-shadow",
    "list-style",
    "list-style-type",
    "list-style-position",
    "opacity",
    "overflow",
    "overflow-x",
    "overflow-y",
    "table-layout",
    "word-break",
    "word-wrap",
    "overflow-wrap",
    "box-sizing",
    "border-top-left-radius",
    "border-top-right-radius",
    "border-bottom-left-radius",
    "border-bottom-right-radius",
    "border-top-color",
    "border-right-color",
    "border-bottom-color",
    "border-left-color",
    "border-top-style",
    "border-right-style",
    "border-bottom-style",
    "border-left-style",
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
    "direction",
    "font-variant-numeric",
    "-webkit-text-size-adjust",
    "-ms-text-size-adjust",
];

/// The class a forwarded message's own styles are kept to (`clean_message`): they style
/// what it holds, never what is written above it.
const FORWARDED: &str = "nimbra-forwarded";
/// The most of a forwarded message's style sheet that is kept, after cleaning.
const CSS_LIMIT: usize = 256 * 1024;

/// Inline style properties that are kept (with a value `style_value` accepts).
const STYLE_PROPERTIES: &[&str] = &[
    "color",
    "background-color",
    "font-family",
    "font-size",
    "font-weight",
    "font-style",
    "font-variant",
    "text-decoration",
    "text-transform",
    "text-align",
    "line-height",
    "letter-spacing",
    "vertical-align",
    "white-space",
    "margin",
    "margin-top",
    "margin-right",
    "margin-bottom",
    "margin-left",
    "padding",
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
    "border",
    "border-top",
    "border-right",
    "border-bottom",
    "border-left",
    "border-color",
    "border-style",
    "border-width",
    "border-radius",
    "border-collapse",
    "border-spacing",
    "width",
    "height",
    "max-width",
    "min-width",
    "max-height",
    "min-height",
    "display",
];

/// What a signature is being cleaned for.
#[derive(Clone, Copy, PartialEq)]
enum Profile {
    /// Stored and sent: everything allowed, real images.
    Full,
    /// Shown in the editor or the Preview: the same, with each image a placeholder.
    Display,
    /// Saved from the formatted text editor: only what that editor keeps.
    Simple,
    /// A message being forwarded: as `Full`, with larger limits, and its own pictures
    /// (`data:` images, which is how a message's embedded images are kept when read).
    Message,
}

/// The signature's HTML with everything unsafe or unknown taken out (see the module notes).
pub fn clean(html: &str) -> String {
    sanitize(html, Profile::Full)
}

/// A message from someone else, as it goes out in a forward: the same allowlist as a
/// signature (no scripts, styles, frames, forms, handlers, classes or ids; links to
/// `http`, `https` and `mailto` only), with room for a whole message and its embedded
/// pictures (`data:image/png|jpeg|gif|webp;base64`). A whole document is fine: its head is
/// left out and its body kept, its plain background colour on the wrapper. Empty when it
/// is over 4 MB.
pub fn clean_message(html: &str) -> String {
    if html.len() > MESSAGE_INPUT_LIMIT {
        return String::new();
    }
    let body = sanitize(html, Profile::Message);
    if body.trim().is_empty() {
        return String::new();
    }
    // Its style sheets, cleaned rule by rule and kept to the message (`clean_css`).
    let document = Html::parse_document(html);
    let sheets = scraper::Selector::parse("style").expect("a valid selector");
    let mut css = String::new();
    for sheet in document.select(&sheets) {
        css.push_str(&clean_css(&sheet.text().collect::<String>()));
        if css.len() > CSS_LIMIT {
            css.clear();
            break;
        }
    }
    let style = if css.is_empty() {
        String::new()
    } else {
        format!("<style>{css}</style>")
    };
    let background = scraper::Selector::parse("body")
        .ok()
        .and_then(|body| document.select(&body).next())
        .and_then(|body| page_background(body.value()))
        .map(|colour| format!(" style=\"background-color:{colour}\""))
        .unwrap_or_default();
    format!("<div class=\"{FORWARDED}\"{background}>{style}{body}</div>")
}

/// The page's background, from the body's `background-color` or `background` style or
/// its `bgcolor`, when it is a plain colour (`color`): never a picture or anything else.
fn page_background(body: &scraper::node::Element) -> Option<String> {
    let styled = body.attr("style").and_then(|style| {
        style
            .split(';')
            .filter_map(|declaration| {
                let (property, value) = declaration.split_once(':')?;
                let property = property.trim().to_ascii_lowercase();
                matches!(property.as_str(), "background" | "background-color").then(|| value.trim())
            })
            .next_back()
            .map(str::to_string)
    });
    let colour = styled.or_else(|| body.attr("bgcolor").map(|v| v.trim().to_string()))?;
    color(&colour).then_some(colour)
}

/// A message saved as a template (`Settings::save_template`): what a forwarded message
/// keeps (no scripts, styles, frames, forms or handlers; links to `http`, `https` and
/// `mailto` only; its pictures as `data:` images, or by their web address), without the
/// wrapper a forward gets.
/// Empty when it is over 4 MB.
pub fn clean_template(html: &str) -> String {
    sanitize(html, Profile::Message)
}

/// What the formatted text editor wrote, kept to what that editor can load again: WebKit
/// sometimes adds styled spans as lines are joined, which would otherwise make the next
/// load refuse it.
pub fn clean_simple(html: &str) -> String {
    sanitize(html, Profile::Simple)
}

/// For the composer and the Preview, which load nothing remote: clean, and each image a
/// small placeholder with its description.
pub fn for_display(html: &str) -> String {
    for_display_with(html, crate::signature_images::data_uri)
}

/// `for_display`, with each image whose copy `image` has (as a `data:` address) shown as
/// that picture; the others stay placeholders.
pub fn for_display_with(html: &str, image: impl Fn(&str) -> Option<String>) -> String {
    const OPEN: &str = "<span class=\"nimbra-image\" data-src=\"";
    let shown = sanitize(html, Profile::Display);
    let mut out = String::with_capacity(shown.len());
    let mut rest = shown.as_str();
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        // The placeholder runs to its own end tag (its label is escaped text).
        let Some(end) = tail.find("</span>").map(|i| i + "</span>".len()) else {
            break;
        };
        let placeholder = &tail[..end];
        let attr = |name: &str| {
            let key = format!(" {name}=\"");
            let from = placeholder.find(&key)? + key.len();
            let len = placeholder[from..].find('"')?;
            Some(unescape(&placeholder[from..from + len]))
        };
        let label = placeholder
            .find('>')
            .map(|i| &placeholder[i + 1..placeholder.len() - "</span>".len()])
            .unwrap_or("");
        match attr("data-src").and_then(|src| image(&src)) {
            Some(data) if data.starts_with("data:image/") => {
                out.push_str(&format!(
                    "<img class=\"nimbra-picture\" src=\"{}\" alt=\"{}\"",
                    escape_attr(&data),
                    label.replace('"', "&quot;")
                ));
                for (data_attr, attr_name) in [("data-w", "width"), ("data-h", "height")] {
                    if let Some(value) = attr(data_attr).and_then(|v| dimension(&v)) {
                        out.push_str(&format!(" {attr_name}=\"{value}\""));
                    }
                }
                if attr("data-src")
                    .is_some_and(|src| crate::signature_pictures::id_of(&src).is_some())
                {
                    out.push_str(&format!(" style=\"{PICTURE_STYLE}\""));
                }
                out.push('>');
            }
            _ => out.push_str(placeholder),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// The `src` of each image the signature keeps, in order, once each.
fn sources(html: &str) -> Vec<String> {
    let html = clean(html);
    let fragment = Html::parse_fragment(&html);
    let mut sources: Vec<String> = Vec::new();
    for element in fragment
        .root_element()
        .descendants()
        .filter_map(ElementRef::wrap)
    {
        if element.value().name() == "img"
            && let Some(src) = element.value().attr("src")
            && !sources.iter().any(|s| s == src)
        {
            sources.push(src.to_string());
        }
    }
    sources
}

/// The web addresses of the signature's images (those it keeps), in order, at most 10.
/// Its own pictures (`signature_pictures`) are not among them: they are never downloaded.
pub fn image_sources(html: &str) -> Vec<String> {
    sources(html)
        .into_iter()
        .filter(|src| crate::signature_pictures::id_of(src).is_none())
        .take(10)
        .collect()
}

/// The ids of the signature's own pictures (`signature_pictures`), wherever they are in
/// its text, in order, once each.
pub fn pictures(html: &str) -> Vec<String> {
    sources(html)
        .iter()
        .filter_map(|src| crate::signature_pictures::id_of(src).map(str::to_string))
        .collect()
}

/// The signature's HTML with a picture kept the old way (`Signature::picture`) put into the
/// text itself, at the size it was shown: beside the text as the text editor lays a picture
/// out there (`beside`), or on a line of its own at the start. Written as `clean` writes it
/// (and the text editor keeps it, `clean_simple`); the text as it was when the picture is
/// not a kept one.
pub fn inline_picture(html: &str, picture: &crate::settings::SignaturePicture) -> String {
    let src = crate::signature_pictures::src(&picture.id);
    if crate::signature_pictures::id_of(&src).is_none() {
        return html.to_string();
    }
    let (width, height) = picture_size(picture);
    let alt = escape_attr(&picture.alt.chars().take(200).collect::<String>());
    let img = format!("<img src=\"{src}\" alt=\"{alt}\" width=\"{width}\" height=\"{height}\">");
    let text = html.trim();
    let placed = match picture.placement {
        crate::settings::PicturePlacement::Beside if !text.is_empty() => beside(&img, text),
        _ => format!("<div>{img}</div>{text}"),
    };
    clean(&placed)
}

/// The size a signature's picture kept the old way is shown at, in CSS pixels: as tall as
/// its size says (never taller than the picture itself), at most 300 wide.
pub fn picture_size(picture: &crate::settings::SignaturePicture) -> (u32, u32) {
    let (w, h) = (picture.width.max(1), picture.height.max(1));
    let mut height = picture.size.height().min(h);
    let mut width = (u64::from(w) * u64::from(height)).div_ceil(u64::from(h)) as u32;
    if width > 300 {
        width = 300;
        height = ((u64::from(h) * 300).div_ceil(u64::from(w)) as u32).max(1);
    }
    (width.max(1), height)
}

/// A signature as it comes back from a message: a draft's from the server, or the one the
/// composer's page shows, where each of its pictures is a `data:` image. Each is made the
/// kept picture it was again (`signature_pictures::adopt`), so it is the signature it was
/// saved with. Cleaned.
pub fn from_message(html: &str) -> String {
    from_message_with(html, crate::signature_pictures::adopt)
}

fn from_message_with(html: &str, adopt: impl Fn(&[u8]) -> Option<String>) -> String {
    use base64::Engine as _;
    const OPEN: &str = "src=\"data:image/";
    if !html.contains(OPEN) {
        return clean(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find(OPEN) {
        let value_start = at + "src=\"".len();
        out.push_str(&rest[..value_start]);
        let Some(len) = rest[value_start..].find('"') else {
            rest = &rest[value_start..];
            break;
        };
        let value = &rest[value_start..value_start + len];
        let adopted = value
            .split_once(";base64,")
            .filter(|(kind, _)| {
                matches!(
                    kind.to_ascii_lowercase().as_str(),
                    "data:image/png" | "data:image/jpeg" | "data:image/jpg"
                )
            })
            .and_then(|(_, data)| base64::engine::general_purpose::STANDARD.decode(data).ok())
            .and_then(|bytes| adopt(&bytes));
        match adopted {
            Some(id) => out.push_str(&crate::signature_pictures::src(&id)),
            None => out.push_str(value),
        }
        rest = &rest[value_start + len..];
    }
    out.push_str(rest);
    clean(&out)
}

fn unescape(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Whether the formatted text editor can edit this signature without dropping anything
/// (images from the web, tables, styles, fonts and the like are only kept by the HTML
/// view). Its own pictures (`signature_pictures`) it places and sizes itself, and lays
/// one out beside the text (`beside`).
pub fn fits_text_editor(html: &str) -> bool {
    let html = clean(html);
    let fragment = Html::parse_fragment(&html);
    fragment
        .root_element()
        .descendants()
        .filter_map(ElementRef::wrap)
        .skip(1)
        .all(|element| {
            let name = element.value().name();
            SIMPLE.contains(&name)
                && (name != "table" || beside_layout(element))
                && element.value().attrs().all(|(attr, _)| {
                    attr == "style" && edited_style(element.value().attr("style").unwrap_or(""))
                        || name == "a" && attr == "href"
                        || name == "font" && matches!(attr, "color" | "size" | "face")
                        || name == "table"
                            && matches!(attr, "border" | "cellpadding" | "cellspacing")
                        || name == "td" && attr == "valign"
                        || name == "img"
                            && matches!(
                                attr,
                                "src" | "alt" | "width" | "height" | "border" | "style"
                            )
                            && element
                                .value()
                                .attr("src")
                                .is_some_and(|src| crate::signature_pictures::id_of(src).is_some())
                })
        })
}

/// Whether `table` is a picture beside the text (`beside`): one row of two cells, a
/// signature's own picture in the first.
fn beside_layout(table: ElementRef) -> bool {
    let rows: Vec<ElementRef> = table
        .descendants()
        .filter_map(ElementRef::wrap)
        .filter(|e| e.value().name() == "tr")
        .collect();
    let [row] = rows.as_slice() else {
        return false;
    };
    let cells: Vec<ElementRef> = row
        .children()
        .filter_map(ElementRef::wrap)
        .filter(|e| e.value().name() == "td")
        .collect();
    let [picture, _text] = cells.as_slice() else {
        return false;
    };
    picture.descendants().filter_map(ElementRef::wrap).any(|e| {
        e.value().name() == "img"
            && e.value()
                .attr("src")
                .is_some_and(|src| crate::signature_pictures::id_of(src).is_some())
    })
}

/// Whether the formatted text editor keeps every property of this (cleaned) inline style:
/// colours, font, size, alignment, lines through, and indents.
fn edited_style(style: &str) -> bool {
    style.split(';').all(|declaration| {
        let property = declaration.split(':').next().unwrap_or("").trim();
        property.is_empty() || edited_property(property)
    })
}

/// A style property the formatted text editor keeps (`edited_style`); a signature from it
/// is cleaned to these alone (`clean_simple`), so it opens in it again.
fn edited_property(property: &str) -> bool {
    let side = |p: &str| matches!(p, "" | "-top" | "-right" | "-bottom" | "-left");
    matches!(
        property,
        "color"
            | "background-color"
            | "font-family"
            | "font-size"
            | "font-weight"
            | "font-style"
            | "text-align"
            | "text-decoration"
    ) || property.strip_prefix("margin").is_some_and(side)
        || property.strip_prefix("padding").is_some_and(side)
}

/// The signature as plain text, for the text part of a message: one line per line, links
/// with their address when it is not already the text, images by their description.
pub fn to_text(html: &str) -> String {
    let html = clean(html);
    let fragment = Html::parse_fragment(&html);
    let mut text = Text::default();
    let mut steps = Vec::new();
    push_children(&mut steps, fragment.root_element(), 0);
    while let Some(step) = steps.pop() {
        match step {
            Step::Text(t) => text.push(t),
            Step::Leave(name, link) => {
                if let Some(link) = link {
                    text.push_raw(&format!(" <{link}>"));
                }
                if name == "pre" {
                    text.pre = text.pre.saturating_sub(1);
                }
                if is_block(name) {
                    text.block();
                }
            }
            Step::Element(element, _) => {
                let name = element.value().name();
                match name {
                    "br" => text.line(),
                    "hr" => {
                        text.block();
                        text.push_raw("---");
                        text.block();
                    }
                    "img" => {
                        let alt = element.value().attr("alt").unwrap_or("").trim();
                        if !alt.is_empty() {
                            text.push(alt);
                        }
                    }
                    _ => {
                        if is_block(name) {
                            text.block();
                        }
                        if name == "li" {
                            text.push_raw("- ");
                        }
                        if name == "pre" {
                            text.pre += 1;
                        }
                        steps.push(Step::Leave(name_static(name), link_after(element)));
                        push_children(&mut steps, element, 0);
                    }
                }
            }
        }
    }
    text.finish()
}

/// For a link: the address to write after its text, when the text does not already say it.
fn link_after(element: ElementRef<'_>) -> Option<String> {
    if element.value().name() != "a" {
        return None;
    }
    let href = element.value().attr("href")?;
    let shown = href
        .strip_prefix("mailto:")
        .map(|address| address.split('?').next().unwrap_or(address))
        .unwrap_or(href);
    let words: String = element.text().collect();
    let bare = |s: &str| {
        s.trim()
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_lowercase()
    };
    (!bare(&words).contains(&bare(shown))).then(|| shown.to_string())
}

/// A tag name as one of the static names it is compared with (only those matter).
fn name_static(name: &str) -> &'static str {
    BLOCKS
        .iter()
        .chain(["pre"].iter())
        .find(|b| **b == name)
        .copied()
        .unwrap_or("")
}

const BLOCKS: &[&str] = &[
    "p",
    "div",
    "ul",
    "ol",
    "li",
    "blockquote",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "pre",
    "center",
    "table",
    "thead",
    "tbody",
    "tfoot",
    "tr",
    "td",
    "th",
];

fn is_block(name: &str) -> bool {
    BLOCKS.contains(&name)
}

/// What is left to do, the next step last. A stack, not recursion: pasted HTML can nest
/// deeper than a thread's stack can follow.
enum Step<'a> {
    Text(&'a str),
    /// An element, and how deep it is.
    Element(ElementRef<'a>, usize),
    /// An element ends (for the text: its name, and a link's address to add).
    Leave(&'static str, Option<String>),
}

/// An element's children, as steps (the first last, to be taken first). Comments, doctypes
/// and processing instructions are left out.
fn push_children<'a>(steps: &mut Vec<Step<'a>>, element: ElementRef<'a>, depth: usize) {
    for child in element.children().rev() {
        match child.value() {
            Node::Text(text) => steps.push(Step::Text(text)),
            Node::Element(_) => {
                if let Some(element) = ElementRef::wrap(child) {
                    steps.push(Step::Element(element, depth));
                }
            }
            _ => {}
        }
    }
}

/// Plain text as it is built: spaces collapsed as a browser would, lines broken by blocks.
#[derive(Default)]
struct Text {
    out: String,
    /// A space is owed before the next word.
    space: bool,
    pre: u32,
}

impl Text {
    fn push(&mut self, text: &str) {
        if self.pre > 0 {
            self.push_raw(text);
            return;
        }
        for (i, word) in text.split(char::is_whitespace).enumerate() {
            if i > 0 {
                self.space = true;
            }
            if word.is_empty() {
                continue;
            }
            self.push_raw(word);
        }
        if text.ends_with(char::is_whitespace) {
            self.space = true;
        }
    }

    fn push_raw(&mut self, text: &str) {
        if self.space && !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push(' ');
        }
        self.space = false;
        self.out.push_str(text);
    }

    fn line(&mut self) {
        self.out.push('\n');
        self.space = false;
    }

    /// A block starts or ends: on a line of its own.
    fn block(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
        self.space = false;
    }

    fn finish(self) -> String {
        let mut lines: Vec<&str> = Vec::new();
        for line in self.out.lines().map(str::trim_end) {
            // At most one empty line in a row.
            if line.is_empty() && lines.last().is_some_and(|l| l.is_empty()) {
                continue;
            }
            lines.push(line);
        }
        lines.join("\n").trim().to_string()
    }
}

// ------------------------------------------------------------------ cleaning

fn sanitize(html: &str, profile: Profile) -> String {
    let (input_limit, limit, max_depth) = match profile {
        Profile::Message => (MESSAGE_INPUT_LIMIT, MESSAGE_LIMIT, MESSAGE_DEPTH),
        _ => (INPUT_LIMIT, HTML_LIMIT, MAX_DEPTH),
    };
    if html.len() > input_limit {
        return String::new();
    }
    let fragment = Html::parse_fragment(html);
    let mut out = String::new();
    let mut steps = Vec::new();
    push_children(&mut steps, fragment.root_element(), 0);
    // Room kept for the end tags still to be written once the limit is reached.
    let budget = limit - 1024;
    while let Some(step) = steps.pop() {
        match step {
            Step::Leave(name, _) => {
                out.push_str("</");
                out.push_str(name);
                out.push('>');
            }
            _ if out.len() >= budget => {}
            Step::Text(text) => {
                let text = escape_text(text);
                let room = budget - out.len();
                out.push_str(cut(&text, room));
            }
            Step::Element(element, depth) => {
                let name = element.value().name();
                if DROPPED.contains(&name) {
                    continue;
                }
                let allowed = match profile {
                    Profile::Simple => SIMPLE.contains(&name),
                    Profile::Message => KEPT.contains(&name) || MESSAGE_KEPT.contains(&name),
                    _ => KEPT.contains(&name),
                };
                let kept = (allowed && depth < max_depth)
                    .then(|| open_tag(name, element.value(), profile))
                    .flatten();
                let Some(tag) = kept else {
                    // Unwrapped: what is inside stays.
                    push_children(&mut steps, element, depth);
                    continue;
                };
                if out.len() + tag.len() > budget {
                    continue;
                }
                out.push_str(&tag);
                // Void elements have no end; an image shown as a placeholder is complete.
                if VOID.contains(&name) {
                    continue;
                }
                let Some(name) = KEPT
                    .iter()
                    .chain(MESSAGE_KEPT)
                    .find(|k| **k == name)
                    .copied()
                else {
                    continue;
                };
                steps.push(Step::Leave(name, None));
                push_children(&mut steps, element, depth + 1);
            }
        }
    }
    out
}

/// At most `room` bytes of escaped text, never in the middle of a character or an entity.
fn cut(text: &str, room: usize) -> &str {
    if text.len() <= room {
        return text;
    }
    let mut end = room;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    // An entity cut in two would show as text.
    if let Some(amp) = text[..end].rfind('&')
        && !text[amp..end].contains(';')
    {
        end = amp;
    }
    &text[..end]
}

/// The start tag as it is written out, or `None` when the element cannot be kept as it is
/// (a link to nowhere safe, an image without a safe source): it is then unwrapped, or, for
/// an image, dropped.
fn open_tag(name: &str, element: &scraper::node::Element, profile: Profile) -> Option<String> {
    if name == "img" {
        let src = element.attr("src").and_then(|s| {
            if profile == Profile::Message {
                safe_image_data(s).or_else(|| safe_url(s, false))
            } else if profile == Profile::Simple {
                // The text editor places, moves and sizes the signature's own pictures;
                // an image from the web is for the HTML editor.
                crate::signature_pictures::id_of(s).map(crate::signature_pictures::src)
            } else {
                // A picture of the signature's own, kept on this device.
                crate::signature_pictures::id_of(s)
                    .map(crate::signature_pictures::src)
                    .or_else(|| safe_url(s, false))
            }
        })?;
        let alt = element.attr("alt").unwrap_or("").trim();
        if profile == Profile::Display {
            // A placeholder that keeps the address and size, for `for_display_with` to
            // swap for the downloaded copy. Written by us only: class is never kept from
            // the signature itself, so a signature cannot forge one.
            let label = if alt.is_empty() { "Image" } else { alt };
            let mut tag = format!(
                "<span class=\"nimbra-image\" data-src=\"{}\"",
                escape_attr(&src)
            );
            for (attr, data) in [("width", "data-w"), ("height", "data-h")] {
                if let Some(value) = element.attr(attr).and_then(dimension) {
                    tag.push_str(&format!(" {data}=\"{value}\""));
                }
            }
            return Some(format!(
                "{tag}>{}</span>",
                escape_text(&label.chars().take(80).collect::<String>())
            ));
        }
        let mut tag = format!("<img src=\"{}\"", escape_attr(&src));
        if !alt.is_empty() {
            tag.push_str(&format!(
                " alt=\"{}\"",
                escape_attr(&alt.chars().take(200).collect::<String>())
            ));
        }
        for attr in ["width", "height", "border"] {
            if let Some(value) = element.attr(attr).and_then(dimension) {
                tag.push_str(&format!(" {attr}=\"{value}\""));
            }
        }
        if profile == Profile::Message {
            push_names(&mut tag, element);
        }
        if profile != Profile::Message && crate::signature_pictures::id_of(&src).is_some() {
            tag.push_str(&format!(" style=\"{PICTURE_STYLE}\""));
        } else {
            push_style(&mut tag, element, profile);
        }
        tag.push('>');
        return Some(tag);
    }
    let mut tag = format!("<{name}");
    if name == "a" {
        let href = element.attr("href").and_then(|h| safe_url(h, true))?;
        tag.push_str(&format!(" href=\"{}\"", escape_attr(&href)));
    }
    // The formatted text editor's toolbar sets fonts, sizes, colours and alignment: as
    // inline styles, or a `font` tag's own attributes.
    let simple = profile == Profile::Simple;
    for (attr, value) in element.attrs() {
        let value = value.trim();
        if simple
            && !matches!(
                attr,
                "color" | "size" | "face" | "border" | "cellpadding" | "cellspacing" | "valign"
            )
        {
            continue;
        }
        if matches!(attr, "width" | "height") {
            // Written as read (`dimension`), never as it came.
            if (matches!(name, "table" | "td" | "th" | "hr")
                || matches!(name, "col" | "colgroup") && profile == Profile::Message)
                && let Some(value) = dimension(value)
            {
                tag.push_str(&format!(" {attr}=\"{value}\""));
            }
            continue;
        }
        let ok = match attr {
            "dir" => matches!(value, "ltr" | "rtl" | "auto"),
            "align" => matches!(value, "left" | "right" | "center" | "justify"),
            "valign" => matches!(value, "top" | "middle" | "bottom" | "baseline"),
            "span" => matches!(name, "col" | "colgroup") && digits(value),
            "border" | "cellpadding" | "cellspacing" => name == "table" && digits(value),
            "colspan" | "rowspan" => matches!(name, "td" | "th") && digits(value),
            "bgcolor" => matches!(name, "table" | "tr" | "td" | "th") && color(value),
            "color" => name == "font" && color(value),
            "size" => {
                name == "font"
                    && value.len() <= 2
                    && value
                        .trim_start_matches(['+', '-'])
                        .chars()
                        .all(|c| c.is_ascii_digit())
            }
            "face" => name == "font" && font_names(value),
            "title" => value.chars().count() <= 200,
            _ => false,
        };
        if ok {
            tag.push_str(&format!(" {attr}=\"{}\"", escape_attr(value)));
        }
    }
    if profile == Profile::Message {
        push_names(&mut tag, element);
    }
    push_style(&mut tag, element, profile);
    tag.push('>');
    Some(tag)
}

fn push_style(tag: &mut String, element: &scraper::node::Element, profile: Profile) {
    if let Some(style) = element.attr("style").and_then(|s| clean_style(s, profile)) {
        tag.push_str(&format!(" style=\"{}\"", escape_attr(&style)));
    }
}

/// A forwarded message's classes and id, which its own style sheet uses: plain names only,
/// and never one of the app's (`gmail_`, `nimbra-`), which mark the quote block.
fn push_names(tag: &mut String, element: &scraper::node::Element) {
    let plain = |name: &&str| {
        !name.is_empty()
            && name.len() <= 64
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            && !name.to_ascii_lowercase().starts_with("gmail_")
            && !name.to_ascii_lowercase().starts_with("nimbra-")
    };
    let classes: Vec<&str> = element
        .attr("class")
        .unwrap_or("")
        .split_ascii_whitespace()
        .filter(plain)
        .take(16)
        .collect();
    if !classes.is_empty() {
        tag.push_str(&format!(" class=\"{}\"", classes.join(" ")));
    }
    if let Some(id) = element.attr("id").map(str::trim).filter(|id| plain(id)) {
        tag.push_str(&format!(" id=\"{id}\""));
    }
}

/// A forwarded message's style sheet, kept to its own rules: each rule's declarations
/// through `clean_style`, its selectors plain and scoped to the message
/// (`.nimbra-forwarded …`; `body` and `html` are the message itself), and `@media` with a
/// plain query. Every other at-rule (`@import`, `@font-face` and the like), escapes,
/// comments and anything that cannot be read as a rule go.
fn clean_css(css: &str) -> String {
    // Comments out first, so none can hide the end of a rule.
    let mut text = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        text.push_str(&rest[..start]);
        rest = match rest[start + 2..].find("*/") {
            Some(end) => &rest[start + 2 + end + 2..],
            None => "",
        };
    }
    text.push_str(rest);
    // `<!--` and `-->` around a sheet (Outlook's) mean nothing in CSS; any other `<` could
    // end the style element, so the sheet goes.
    let text = text.replace("<!--", "").replace("-->", "");
    if text.contains('\\') || text.contains('<') {
        return String::new();
    }
    clean_rules(&text, 0)
}

/// The rules in `css` (a sheet, or what an `@media` holds), cleaned.
fn clean_rules(css: &str, depth: usize) -> String {
    let mut out = String::new();
    let mut rest = css.trim_start();
    while !rest.is_empty() {
        let Some(open) = rest.find('{') else {
            break;
        };
        let prelude = rest[..open].trim();
        // Its block, to the brace that closes it.
        let mut level = 0;
        let mut close = None;
        for (i, c) in rest[open..].char_indices() {
            match c {
                '{' => level += 1,
                '}' => {
                    level -= 1;
                    if level == 0 {
                        close = Some(open + i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close) = close else {
            break;
        };
        let block = &rest[open + 1..close];
        rest = rest[close + 1..].trim_start();
        // A statement at-rule (`@import …;`) before this rule goes, and the rule with it.
        if prelude.contains(';') {
            let after = prelude.rsplit(';').next().unwrap_or("").trim();
            if after.is_empty() || after.starts_with('@') {
                continue;
            }
            let rule = clean_rule(after, block);
            out.push_str(&rule);
            continue;
        }
        if let Some(query) = prelude.strip_prefix('@') {
            let Some(query) = query
                .strip_prefix("media")
                .filter(|_| depth == 0)
                .map(str::trim)
            else {
                continue;
            };
            let plain = query.len() <= 200
                && query
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || " ():,.-".contains(c));
            let inner = clean_rules(block, depth + 1);
            if plain && !inner.is_empty() {
                out.push_str(&format!("@media {query}{{{inner}}}"));
            }
            continue;
        }
        out.push_str(&clean_rule(prelude, block));
    }
    out
}

/// One rule: its plain selectors, scoped to the message, and its declarations.
fn clean_rule(selectors: &str, declarations: &str) -> String {
    if declarations.contains('{') {
        return String::new();
    }
    let scoped: Vec<String> = selectors
        .split(',')
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 300
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || " .#-_>+~*:()[]=\"'".contains(c))
        })
        .map(|s| {
            let lower = s.to_ascii_lowercase();
            for root in ["html body", "body", "html", ":root"] {
                if lower == root {
                    return format!(".{FORWARDED}");
                }
                if lower.starts_with(&format!("{root} ")) {
                    return format!(".{FORWARDED} {}", s[root.len()..].trim_start());
                }
            }
            format!(".{FORWARDED} {s}")
        })
        .collect();
    let Some(style) = clean_style(declarations, Profile::Message) else {
        return String::new();
    };
    if scoped.is_empty() {
        return String::new();
    }
    format!("{}{{{style}}}", scoped.join(","))
}

/// A link (`http`, `https` or `mailto`) or an image source (`http` or `https`), written
/// out as the URL parser reads it, so what is checked is what a mail app would follow.
fn safe_url(value: &str, link: bool) -> Option<String> {
    let url = url::Url::parse(value.trim()).ok()?;
    let ok = match url.scheme() {
        "http" | "https" => url.host().is_some(),
        "mailto" => link,
        _ => false,
    };
    (ok && url.as_str().len() <= 2048).then(|| url.to_string())
}

/// A picture kept in the message itself: `data:image/png|jpeg|gif|webp;base64,` and
/// base64 only (never SVG, which can hold script).
fn safe_image_data(value: &str) -> Option<String> {
    let value = value.trim();
    let rest = value
        .get(..5)?
        .eq_ignore_ascii_case("data:")
        .then(|| &value[5..])?;
    let (kind, data) = rest.split_once(',')?;
    let kind = kind.to_ascii_lowercase();
    let ok = ["png", "jpeg", "jpg", "gif", "webp"]
        .iter()
        .any(|t| kind == format!("image/{t};base64"));
    let base64 = |c: char| c.is_ascii_alphanumeric() || "+/=".contains(c);
    (ok && !data.is_empty() && data.chars().all(base64)).then(|| format!("data:{kind},{data}"))
}

/// An inline style kept to plain properties whose values cannot load or run anything. In
/// a forwarded message a few more properties (`MESSAGE_STYLE_PROPERTIES`) and
/// `!important` are kept too.
fn clean_style(style: &str, profile: Profile) -> Option<String> {
    let message = profile == Profile::Message;
    if style.len() > if message { 8000 } else { 2000 } {
        return None;
    }
    let kept: Vec<String> = style
        .split(';')
        .filter_map(|declaration| {
            let (property, value) = declaration.split_once(':')?;
            let property = property.trim().to_ascii_lowercase();
            let value = value.trim();
            let (value, important) = match value.to_ascii_lowercase().strip_suffix("!important") {
                Some(_) if message => (value[..value.len() - 10].trim_end(), " !important"),
                _ => (value, ""),
            };
            let known = STYLE_PROPERTIES.contains(&property.as_str())
                && (profile != Profile::Simple || edited_property(&property))
                || message
                    && (MESSAGE_STYLE_PROPERTIES.contains(&property.as_str())
                        || property.starts_with("mso-")
                            && property.len() <= 40
                            && property.chars().all(|c| c.is_ascii_lowercase() || c == '-'));
            (known && style_value(value)).then(|| format!("{property}:{value}{important}"))
        })
        .collect();
    (!kept.is_empty()).then(|| kept.join(";"))
}

/// A value made of words, numbers, colours, quoted font names and colour functions only:
/// no `url(`, `expression(`, `var(`, escapes, comments or anything that could end the
/// declaration.
fn style_value(value: &str) -> bool {
    if value.is_empty() || value.len() > 200 {
        return false;
    }
    let allowed = |c: char| c.is_ascii_alphanumeric() || " #%.,-'\"()/".contains(c);
    if !value.chars().all(allowed) || value.contains("/*") {
        return false;
    }
    // Every bracket opens one of the colour functions.
    let lower = value.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(open) = rest.find('(') {
        let before = rest[..open]
            .rsplit(|c: char| !c.is_ascii_alphabetic())
            .next()
            .unwrap_or("");
        if !matches!(before, "rgb" | "rgba" | "hsl" | "hsla") {
            return false;
        }
        rest = &rest[open + 1..];
    }
    true
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.len() <= 4 && value.chars().all(|c| c.is_ascii_digit())
}

/// A width or height read the way browsers read one (HTML's rules for parsing dimension
/// values), as it is written out: leading spaces skipped, then digits, a "." and more
/// digits, then a "%". Anything after is ignored, so "120px" is "120", "102,5" is "102"
/// and "100%;" is "100%". `None` when it starts with no digit, or has more than 4 digits
/// before the point. At most 2 digits after the point are kept.
fn dimension(value: &str) -> Option<String> {
    let rest = value.trim_start_matches([' ', '\t', '\n', '\r', '\x0c']);
    let whole: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if whole.is_empty() || whole.len() > 4 {
        return None;
    }
    let mut rest = &rest[whole.len()..];
    let mut out = whole;
    if let Some(after) = rest.strip_prefix('.') {
        let fraction: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        rest = &after[fraction.len()..];
        let fraction = fraction[..fraction.len().min(2)].trim_end_matches('0');
        if !fraction.is_empty() {
            out.push('.');
            out.push_str(fraction);
        }
    }
    if rest.starts_with('%') {
        out.push('%');
    }
    Some(out)
}

/// "#a0a0ff", "#fff" or a colour's name.
fn color(value: &str) -> bool {
    match value.strip_prefix('#') {
        Some(hex) => {
            matches!(hex.len(), 3 | 4 | 6 | 8) && hex.chars().all(|c| c.is_ascii_hexdigit())
        }
        None => {
            !value.is_empty() && value.len() <= 20 && value.chars().all(|c| c.is_ascii_alphabetic())
        }
    }
}

fn font_names(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " ,-'".contains(c))
}

fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_attr(text: &str) -> String {
    escape_text(text).replace('"', "&quot;")
}

/// The signature's HTML laid out for editing as source: a line after each block, so it is
/// not all one line. Only line breaks are added, and only where there is none yet.
pub fn source_lines(html: &str) -> String {
    const ENDS: &[&str] = &[
        "<br>",
        "</div>",
        "</p>",
        "</li>",
        "</tr>",
        "</table>",
        "</tbody>",
        "</ul>",
        "</ol>",
        "</blockquote>",
        "</h1>",
        "</h2>",
        "</h3>",
        "</h4>",
        "</h5>",
        "</h6>",
        "</pre>",
        "<hr>",
    ];
    let mut out = String::with_capacity(html.len() + html.len() / 16);
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.find('>').map_or(rest.len(), |e| e + 1);
        let tag = &rest[..end];
        out.push_str(tag);
        rest = &rest[end..];
        if ENDS.iter().any(|e| tag.eq_ignore_ascii_case(e))
            && !rest.starts_with('\n')
            && !rest.is_empty()
        {
            out.push('\n');
        }
    }
    out.push_str(rest);
    out
}

/// A signature's name as it is kept: one line, at most `NAME_LIMIT` characters.
pub fn clean_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(NAME_LIMIT)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_no(html: &str, needles: &[&str]) {
        let lower = html.to_lowercase();
        for needle in needles {
            assert!(!lower.contains(needle), "{needle:?} is in {html:?}");
        }
    }

    #[test]
    fn a_forwarded_newsletter_keeps_its_template_styles_scoped_to_it() {
        let html = "<html><head><style>\
            @import url(https://evil.test/x.css);\
            @font-face{font-family:X;src:url(https://evil.test/f.woff)}\
            /* a comment } body{display:none} */\
            body{margin:0;background:#f4f4f4}\
            .btn{background:#e11d48 !important;color:#fff;padding:12px 24px;border-radius:6px}\
            .hero{background:url(https://track.test/p.gif);color:#111}\
            @media screen and (max-width:600px){.col{width:100% !important;float:none}}\
            @media (prefers-color-scheme: dark){body{background:#111}}\
            a:hover,#top > td{text-decoration:underline}\
            </style></head><body>\
            <table class=\"wrap gmail_quote nimbra-quote\" id=\"top\"><colgroup><col width=\"200\"><col span=\"2\"></colgroup>\
            <caption>Order</caption><tr><td class=\"col\" style=\"background:#fff;font:14px/20px Arial, sans-serif;color:#333 !important;mso-line-height-rule:exactly;position:fixed\">\
            <a class=\"btn\" href=\"https://shop.test\">Buy</a></td></tr></table></body></html>";
        let out = clean_message(html);
        let (style, body) = out.split_once("</style>").unwrap();
        assert_eq!(
            style,
            "<div class=\"nimbra-forwarded\"><style>\
             .nimbra-forwarded{margin:0;background:#f4f4f4}\
             .nimbra-forwarded .btn{background:#e11d48 !important;color:#fff;padding:12px 24px;border-radius:6px}\
             .nimbra-forwarded .hero{color:#111}\
             @media screen and (max-width:600px){.nimbra-forwarded .col{width:100% !important;float:none}}\
             @media (prefers-color-scheme: dark){.nimbra-forwarded{background:#111}}\
             .nimbra-forwarded a:hover,.nimbra-forwarded #top > td{text-decoration:underline}"
        );
        assert!(body.starts_with(
            "<table class=\"wrap\" id=\"top\"><colgroup><col width=\"200\"><col span=\"2\"></colgroup>\
             <caption>Order</caption><tbody><tr><td class=\"col\" style=\"background:#fff;\
             font:14px/20px Arial, sans-serif;color:#333 !important;mso-line-height-rule:exactly\">"
        ), "{body}");
        has_no(
            &out,
            &[
                "evil",
                "track.test",
                "url(",
                "display:none",
                "position",
                "@import",
                "@font-face",
                "gmail_quote",
                "nimbra-quote",
            ],
        );
        // Nothing in a sheet can end it early or escape.
        assert_eq!(clean_css("a{color:red}</style><script>x()</script>"), "");
        assert_eq!(clean_css("a{color:\\72 ed}"), "");
        // Outlook's sheet, in an HTML comment: kept, and its @page rule left out.
        assert_eq!(
            clean_css(
                "<!--\np.MsoNormal{margin:0cm;font-family:\"Calibri\",sans-serif}\n@page WordSection1{size:612pt}\n-->"
            ),
            ".nimbra-forwarded p.MsoNormal{margin:0cm;font-family:\"Calibri\",sans-serif}"
        );
        assert_eq!(clean_css("<!-- a{color:red} --><b>"), "");
        assert_eq!(
            clean_css("a{color:red;}}b{{color:blue}"),
            ".nimbra-forwarded a{color:red}"
        );
        // A signature keeps its strict rules.
        has_no(
            &clean("<p class=\"x\" style=\"background:#fff;color:red !important\">x</p>"),
            &["class", "background:", "important", "color"],
        );
    }

    #[test]
    fn a_forwarded_message_keeps_its_look_and_pictures_and_nothing_unsafe() {
        let html = "<html><head><title>T</title><style>p{color:red}</style>\
            <script>alert(1)</script></head><body>\
            <table width=\"600\" bgcolor=\"#ffffff\" style=\"border-collapse:collapse\"><tr>\
            <td style=\"color:#333;padding:8px;background:url(https://x.test/t.png)\">\
            <a href=\"https://shop.test/a\" onclick=\"x()\">Shop</a>\
            <img src=\"data:image/png;base64,iVBORw0KGgo=\" alt=\"Logo\" width=\"40\">\
            <img src=\"https://cdn.test/hero.jpg\">\
            <img src=\"data:image/svg+xml;base64,PHN2Zz4=\">\
            <img src=\"data:text/html;base64,PGI+\">\
            <img src=\"x\" onerror=\"alert(1)\">\
            <a href=\"javascript:alert(1)\">bad</a>\
            </td></tr></table><form><input value=\"secret\"></form></body></html>";
        let out = clean_message(html);
        assert!(
            out.starts_with(
                "<div class=\"nimbra-forwarded\"><style>.nimbra-forwarded p{color:red}</style>\
                 <table bgcolor=\"#ffffff\" width=\"600\""
            ),
            "{out}"
        );
        assert!(out.contains("style=\"border-collapse:collapse\""));
        assert!(out.contains("<td style=\"color:#333;padding:8px\">"));
        assert!(out.contains("<a href=\"https://shop.test/a\">Shop</a>"));
        assert!(out.contains(
            "<img src=\"data:image/png;base64,iVBORw0KGgo=\" alt=\"Logo\" width=\"40\">"
        ));
        assert!(out.contains("<img src=\"https://cdn.test/hero.jpg\">"));
        assert!(out.contains("bad"));
        has_no(
            &out,
            &[
                "<title",
                "script",
                "alert",
                "onclick",
                "svg",
                "text/html",
                "url(",
                "<form",
                "<input",
                "secret",
                "javascript",
            ],
        );
        // A signature still takes no data: pictures, and a message is not cut at 20 KB.
        assert!(!clean("<img src=\"data:image/png;base64,iVBORw0KGgo=\">").contains("img"));
        let long = "<p>words</p>".repeat(5_000);
        assert!(clean_message(&long).contains(&long));
    }

    #[test]
    fn simple_formatting_and_safe_links_are_kept() {
        let html = "<div><b>Luan</b> <i>Gjokaj</i></div><div><a href=\"https://nimbra.me\">nimbra.me</a> · <a href=\"mailto:luan@example.com\">mail</a></div>";
        assert_eq!(
            clean(html),
            "<div><b>Luan</b> <i>Gjokaj</i></div><div><a href=\"https://nimbra.me/\">nimbra.me</a> · <a href=\"mailto:luan@example.com\">mail</a></div>"
        );
    }

    #[test]
    fn scripts_styles_frames_and_forms_go_with_what_they_hold() {
        let html = "<div>Hi<script>alert(1)</script><style>*{color:red}</style>\
            <iframe src=\"https://x.co\">in</iframe><object data=x>o</object><embed src=x>\
            <form action=\"https://x.co\"><input value=pw><button>Go</button></form>\
            <svg onload=alert(1)><text>s</text></svg><math>m</math><noscript>n</noscript>\
            <template><b>t</b></template></div>";
        let out = clean(html);
        assert_eq!(out, "<div>Hi</div>");
    }

    #[test]
    fn handlers_classes_and_ids_are_dropped() {
        let out = clean(
            "<div onclick=\"x()\" class=\"c\" id=\"i\" onmouseover=y()><b ONLOAD=z>Bold</b></div>",
        );
        assert_eq!(out, "<div><b>Bold</b></div>");
    }

    #[test]
    fn hostile_images_and_links_are_disarmed() {
        let out = clean("<img src=x onerror=alert(1)><img src=\"javascript:alert(1)\">");
        assert_eq!(out, "");
        let out = clean("<img src=\"data:image/png;base64,AAAA\" alt=x>");
        assert_eq!(out, "");
        let out = clean(
            "<img src=\"https://cdn.example.com/logo.png\" alt=\"Logo\" width=\"120\" height=\"40px\" onerror=\"x\">",
        );
        assert_eq!(
            out,
            "<img src=\"https://cdn.example.com/logo.png\" alt=\"Logo\" width=\"120\" height=\"40\">"
        );
        // A link anywhere else keeps its text and stops being a link.
        for href in [
            "javascript:alert(1)",
            " JaVaScRiPt:alert(1)",
            "java&#x09;script:alert(1)",
            "&#106;avascript:alert(1)",
            "vbscript:x",
            "data:text/html,<script>alert(1)</script>",
            "file:///etc/passwd",
            "/relative",
            "//no-scheme.example.com",
        ] {
            let out = clean(&format!("<a href=\"{href}\">click</a>"));
            assert_eq!(out, "click", "{href}");
        }
    }

    #[test]
    fn broken_and_sneaky_markup_comes_out_well_formed() {
        let out = clean("<scr<script>ipt>alert(1)</script>");
        has_no(&out, &["<script", "<scr"]);
        let out = clean("<div><b>open <i>never closed");
        assert_eq!(out, "<div><b>open <i>never closed</i></b></div>");
        let out = clean("<div title=\"a\" title=\"b\">x</div></b></div></div>");
        assert_eq!(out, "<div title=\"a\">x</div>");
        let out = clean("<!-- <script>alert(1)</script> --><p>after</p><!doctype html>");
        assert_eq!(out, "<p>after</p>");
        let out = clean("<div title='\"><script>alert(1)</script>'>x</div>");
        assert_eq!(
            out,
            "<div title=\"&quot;&gt;&lt;script&gt;alert(1)&lt;/script&gt;\">x</div>"
        );
    }

    #[test]
    fn entities_stay_text() {
        let out = clean("<div>&lt;script&gt;alert(1)&lt;/script&gt; &amp; Tom &copy;</div>");
        assert_eq!(
            out,
            "<div>&lt;script&gt;alert(1)&lt;/script&gt; &amp; Tom ©</div>"
        );
        assert_eq!(clean("a < b > c"), "a &lt; b &gt; c");
    }

    #[test]
    fn styles_keep_plain_properties_only() {
        let out = clean(
            "<span style=\"color: #333; font-weight:bold; background:url(https://x.co/t.gif); \
             position:fixed; font-family: 'Geist', sans-serif\">x</span>",
        );
        assert_eq!(
            out,
            "<span style=\"color:#333;font-weight:bold;font-family:'Geist', sans-serif\">x</span>"
        );
        for bad in [
            "color: expression(alert(1))",
            "width: calc(1px)",
            "color: var(--x)",
            "background-color: url(x)",
            "color: red\\;",
            "color: re/**/d",
            "color: rgb(1,2,3) url(x)",
            "behavior: url(x.htc)",
            "-moz-binding: url(x)",
            "color: <script>",
        ] {
            let out = clean(&format!("<span style=\"{bad}\">x</span>"));
            assert_eq!(out, "<span>x</span>", "{bad}");
        }
        let out = clean("<span style=\"color: rgba(10, 20, 30, .5)\">x</span>");
        assert_eq!(out, "<span style=\"color:rgba(10, 20, 30, .5)\">x</span>");
    }

    #[test]
    fn tables_keep_their_layout_attributes() {
        let out = clean(
            "<table cellpadding=\"0\" cellspacing=0 border=0 onclick=x><tr><td width=\"80\" valign=\"top\" \
             bgcolor=\"#ffffff\" background=\"https://x.co/bg.png\">a</td><td colspan=2>b</td></tr></table>",
        );
        assert_eq!(
            out,
            "<table border=\"0\" cellpadding=\"0\" cellspacing=\"0\"><tbody><tr><td bgcolor=\"#ffffff\" valign=\"top\" width=\"80\">a</td><td colspan=\"2\">b</td></tr></tbody></table>"
        );
    }

    #[test]
    fn unknown_elements_are_unwrapped() {
        let out = clean("<section><custom-tag>Hi</custom-tag> <marquee>there</marquee></section>");
        assert_eq!(out, "Hi there");
    }

    #[test]
    fn size_and_depth_are_limited() {
        let long = format!("<div>{}</div>", "word ".repeat(10_000));
        let out = clean(&long);
        assert!(out.len() <= HTML_LIMIT);
        assert!(out.starts_with("<div>") && out.ends_with("</div>"));
        let deep = format!("{}deep{}", "<div>".repeat(5000), "</div>".repeat(5000));
        let out = clean(&deep);
        assert!(out.contains("deep") && out.len() <= HTML_LIMIT);
        assert_eq!(out.matches("<div>").count(), out.matches("</div>").count());
        let entities = format!("<b>{}</b>", "&amp;".repeat(10_000));
        let out = clean(&entities);
        assert!(out.ends_with("&amp;</b>"));
        assert_eq!(clean(&"x".repeat(INPUT_LIMIT + 1)), "");
    }

    #[test]
    fn cleaning_twice_changes_nothing() {
        let html = "<table><tr><td><img src=\"https://x.co/a.png\" alt=\"A\"></td><td style=\"color:#123\"><a href=\"https://x.co/\">x.co</a></td></tr></table>";
        let once = clean(html);
        assert_eq!(clean(&once), once);
    }

    #[test]
    fn kept_images_show_as_their_copy() {
        let html = "<div><img src=\"https://x.co/logo.png\" alt=\"Logo\" width=\"120\"> \
            <img src=\"https://x.co/other.png\"></div>";
        let shown = for_display_with(html, |src| {
            (src == "https://x.co/logo.png").then(|| "data:image/png;base64,AAAA".to_string())
        });
        assert!(shown.contains(
            "<img class=\"nimbra-picture\" src=\"data:image/png;base64,AAAA\" alt=\"Logo\" width=\"120\">"
        ));
        // The other is still a placeholder, and nothing remote is left to load.
        assert!(shown.contains(">Image</span>"));
        assert_eq!(shown.matches("<img").count(), 1);
        assert!(!shown.contains(" src=\"https"));
        // Only data: images are ever written.
        let bad = for_display_with(html, |_| Some("https://evil.example/x.png".to_string()));
        assert!(!bad.contains("<img"));
        assert_eq!(
            image_sources(html),
            vec!["https://x.co/logo.png", "https://x.co/other.png"]
        );
    }

    #[test]
    fn a_signature_cannot_forge_a_picture() {
        let html = "<span class=\"nimbra-image\" data-src=\"https://x.co/a.png\">x</span>";
        let shown = for_display_with(html, |_| Some("data:image/png;base64,AAAA".into()));
        assert!(!shown.contains("<img"));
    }

    #[test]
    fn images_are_placeholders_for_display() {
        let html = "<div><img src=\"https://x.co/logo.png\" alt=\"Nimbra logo\"> <img src=\"https://x.co/b.png\"> <img src=\"javascript:x\" alt=\"bad\"></div>";
        assert_eq!(
            for_display_with(html, |_| None),
            "<div><span class=\"nimbra-image\" data-src=\"https://x.co/logo.png\">Nimbra logo</span> <span class=\"nimbra-image\" data-src=\"https://x.co/b.png\">Image</span> </div>"
        );
        assert_eq!(
            for_display_with("<img src=\"https://x.co/a.png\" alt=\"<b>&\">", |_| None),
            "<span class=\"nimbra-image\" data-src=\"https://x.co/a.png\">&lt;b&gt;&amp;</span>"
        );
        // A class is only ever set by this: the signature's own are dropped.
        assert_eq!(
            for_display_with("<span class=\"nimbra-image\">x</span>", |_| None),
            "<span>x</span>"
        );
    }

    #[test]
    fn the_text_editor_takes_simple_signatures_only() {
        assert!(fits_text_editor(
            "<div><b>Luan</b></div><div><a href=\"https://x.co\">x</a></div><ul><li>a</li></ul>"
        ));
        assert!(fits_text_editor(""));
        assert!(!fits_text_editor(
            "<div><img src=\"https://x.co/a.png\"></div>"
        ));
        assert!(!fits_text_editor("<table><tr><td>a</td></tr></table>"));
        // What the toolbar sets: colours, fonts, sizes, alignment.
        assert!(fits_text_editor(
            "<div style=\"text-align:center\"><span style=\"color:red;font-size:large\">a</span><font face=\"Arial\" size=\"4\" color=\"#f00\">b</font><strike>c</strike></div>"
        ));
        assert!(!fits_text_editor("<div style=\"line-height:2\">a</div>"));
        // What it would drop anyway is not counted.
        assert!(fits_text_editor("<div onclick=x>a<script>b</script></div>"));
        assert_eq!(
            clean_simple(
                "<div style=\"color:red\"><span style=\"font-weight:bold\">a</span> <a href=\"https://x.co\" title=\"t\">b</a></div>"
            ),
            "<div style=\"color:red\"><span style=\"font-weight:bold\">a</span> <a href=\"https://x.co/\">b</a></div>"
        );
    }

    #[test]
    fn plain_text_has_lines_links_and_descriptions() {
        let html = "<div><b>Luan  Gjokaj</b></div><div>UX Engineer<br>Nimbra</div>\
            <div><a href=\"https://nimbra.me\">nimbra.me</a> · <a href=\"https://x.co/about\">About us</a></div>\
            <div><a href=\"mailto:luan@example.com?subject=hi\">Write to me</a></div>\
            <table><tr><td><img src=\"https://x.co/l.png\" alt=\"Logo\"></td><td>Cell</td></tr></table>\
            <ul><li>one</li><li>two</li></ul>";
        assert_eq!(
            to_text(html),
            "Luan Gjokaj\nUX Engineer\nNimbra\nnimbra.me · About us <https://x.co/about>\n\
             Write to me <luan@example.com>\nLogo\nCell\n- one\n- two"
        );
        assert_eq!(to_text("<script>x</script>"), "");
        assert_eq!(to_text("a &amp; b"), "a & b");
    }

    #[test]
    fn source_gets_a_line_per_block_once() {
        let html = "<div><b>Luan</b></div><div>UX<br>Nimbra</div><table><tbody><tr><td>a</td></tr></tbody></table>";
        let lines = source_lines(html);
        assert_eq!(
            lines,
            "<div><b>Luan</b></div>\n<div>UX<br>\nNimbra</div>\n<table><tbody><tr><td>a</td></tr>\n</tbody>\n</table>"
        );
        assert_eq!(source_lines(&lines), lines);
        // What it shows is what is kept.
        assert_eq!(to_text(&lines), to_text(html));
        assert_eq!(source_lines("a < b"), "a < b");
    }

    #[test]
    fn a_dimension_is_read_the_way_browsers_read_it() {
        let read = |v: &str| dimension(v);
        assert_eq!(read("120").as_deref(), Some("120"));
        assert_eq!(read("120px").as_deref(), Some("120"));
        assert_eq!(read("50%").as_deref(), Some("50%"));
        assert_eq!(read("102.5").as_deref(), Some("102.5"));
        assert_eq!(read("102,5").as_deref(), Some("102"));
        assert_eq!(read("100%;").as_deref(), Some("100%"));
        assert_eq!(read("560px").as_deref(), Some("560"));
        assert_eq!(read(" 12").as_deref(), Some("12"));
        assert_eq!(read("1e3").as_deref(), Some("1"));
        assert_eq!(read("33.333%").as_deref(), Some("33.33%"));
        assert_eq!(read("10.").as_deref(), Some("10"));
        assert_eq!(read("10.50").as_deref(), Some("10.5"));
        assert_eq!(read("0").as_deref(), Some("0"));
        for nothing in ["auto", "", "abc", "-5", ".5", "+5", "12345", "\"12", "%"] {
            assert_eq!(read(nothing), None, "{nothing:?}");
        }
    }

    #[test]
    fn a_forwarded_newsletter_keeps_decimal_and_sloppy_widths_so_it_stays_centred() {
        let tile = "<td width=\"102,5\"><img src=\"https://cdn.test/p.png\" width=\"102.5\" height=\"102.5\" alt=\"P\"></td>";
        let html = format!(
            "<html><body><table width=\"100%;\" align=\"center\"><tr><td align=\"center\">\
             <table width=\"560px\" align=\"center\"><tr>{tile}{tile}{tile}{tile}</tr></table>\
             </td></tr></table></body></html>"
        );
        let out = clean_message(&html);
        assert!(
            out.contains("<table align=\"center\" width=\"100%\">"),
            "{out}"
        );
        assert!(
            out.contains("<table align=\"center\" width=\"560\">"),
            "{out}"
        );
        assert_eq!(out.matches("<td width=\"102\">").count(), 4, "{out}");
        assert_eq!(
            out.matches(
                "<img src=\"https://cdn.test/p.png\" alt=\"P\" width=\"102.5\" height=\"102.5\">"
            )
            .count(),
            4,
            "{out}"
        );
        has_no(&out, &["102,5", "100%;", "560px"]);
    }

    #[test]
    fn a_picture_placeholder_keeps_its_size_as_read() {
        let shown =
            for_display("<img src=\"https://x.co/l.png\" width=\" 40.5px\" height=\"auto\">");
        assert!(shown.contains(" data-w=\"40.5\""), "{shown}");
        assert!(!shown.contains("data-h"), "{shown}");
    }

    #[test]
    fn a_forwarded_message_keeps_its_page_background_and_only_a_plain_colour() {
        let wrapper = |html: &str| {
            let out = clean_message(html);
            out[..out.find('>').unwrap() + 1].to_string()
        };
        assert_eq!(
            wrapper("<body bgcolor=\"#f4f4f4\"><p>x</p></body>"),
            "<div class=\"nimbra-forwarded\" style=\"background-color:#f4f4f4\">"
        );
        assert_eq!(
            wrapper(
                "<body bgcolor=\"#fff\" style=\"margin:0; Background-Color: white\"><p>x</p></body>"
            ),
            "<div class=\"nimbra-forwarded\" style=\"background-color:white\">"
        );
        assert_eq!(
            wrapper("<body style=\"background:#eeeeee\"><p>x</p></body>"),
            "<div class=\"nimbra-forwarded\" style=\"background-color:#eeeeee\">"
        );
        for body in [
            "<body style=\"background:url(https://track.test/p.gif)\">",
            "<body style=\"background:#fff url(https://track.test/p.gif)\">",
            "<body bgcolor=\"red;position:fixed\">",
            "<body bgcolor=\"#fff\\\" onload=\\\"x()\">",
            "<body style=\"background-color:expression(alert(1))\">",
            "<body bgcolor=\"rgb(1,2,3)\">",
            "<body background=\"https://x.test/bg.png\">",
            "<body>",
        ] {
            assert_eq!(
                wrapper(&format!("{body}<p>x</p></body>")),
                "<div class=\"nimbra-forwarded\">",
                "{body}"
            );
        }
    }

    #[test]
    fn names_are_one_short_line() {
        assert_eq!(clean_name("Work\nsig"), "Work sig");
        assert_eq!(clean_name(&"n".repeat(100)).chars().count(), NAME_LIMIT);
    }

    #[test]
    fn a_signature_from_the_text_editor_opens_in_it_again() {
        for html in [
            r#"<div><span style="line-height:1.5">a</span></div>"#,
            r#"<div><span style="white-space:pre">a</span></div>"#,
            r#"<div><span style="border:1px solid red;width:20px">a</span></div>"#,
            r#"<div><span style="color:red;line-height:2;font-size:14px">a</span></div>"#,
        ] {
            let cleaned = clean_simple(html);
            assert!(fits_text_editor(&cleaned), "{html} became {cleaned}");
        }
        // What the editor keeps stays.
        let kept = clean_simple(r#"<div><span style="color:red;font-size:14px">a</span></div>"#);
        assert!(
            kept.contains("color:red") && kept.contains("font-size:14px"),
            "{kept}"
        );
    }

    fn picture(placement: crate::settings::PicturePlacement) -> crate::settings::SignaturePicture {
        crate::settings::SignaturePicture {
            id: "a".repeat(64),
            width: 256,
            height: 128,
            alt: "Nimbra \"logo\"".into(),
            placement,
            size: crate::settings::PictureSize::Medium,
        }
    }

    #[test]
    fn a_picture_kept_the_old_way_goes_into_the_text_at_its_start() {
        use crate::settings::PicturePlacement;
        let text = "<div><b>Luan</b></div><div><a href=\"https://nimbra.me/\">nimbra.me</a></div>";
        for placement in [PicturePlacement::Beside, PicturePlacement::Above] {
            let html = inline_picture(text, &picture(placement));
            // Written as both cleans write it: the text editor keeps it as it is.
            assert_eq!(clean(&html), html, "{placement:?}");
            assert_eq!(clean_simple(&html), html, "{placement:?}");
            assert!(fits_text_editor(&html), "{placement:?}");
            let start = match placement {
                PicturePlacement::Beside => {
                    "<table border=\"0\" cellpadding=\"0\" cellspacing=\"0\"><tbody><tr><td valign=\"middle\" style=\"padding-right:16px\"><img"
                }
                PicturePlacement::Above => "<div><img",
            };
            assert!(html.starts_with(start), "{html}");
            assert!(html.contains("width=\"128\" height=\"64\""), "{html}");
            assert!(html.contains("alt=\"Nimbra &quot;logo&quot;\""), "{html}");
            assert!(html.contains(text), "{html}");
            assert_eq!(pictures(&html), vec!["a".repeat(64)]);
        }
        // No text: the picture alone.
        let alone = inline_picture("", &picture(PicturePlacement::Beside));
        assert!(
            alone.starts_with("<div><img") && alone.ends_with("</div>"),
            "{alone}"
        );
        // Not a kept picture's id: the text as it was.
        let mut odd = picture(PicturePlacement::Beside);
        odd.id = "../x".into();
        assert_eq!(inline_picture(text, &odd), text);
    }

    #[test]
    fn a_picture_is_never_shown_larger_than_itself_or_wider_than_300() {
        use crate::settings::PictureSize;
        let mut p = picture(crate::settings::PicturePlacement::Beside);
        p.size = PictureSize::Large;
        assert_eq!(picture_size(&p), (192, 96));
        p.height = 192;
        p.width = 192;
        assert_eq!(picture_size(&p), (96, 96));
        p.width = 600;
        p.height = 100;
        assert_eq!(picture_size(&p), (300, 50));
        // A small logo (#752: 200×53) at its own size, whichever size was asked.
        p.width = 200;
        p.height = 53;
        for size in [PictureSize::Medium, PictureSize::Large] {
            p.size = size;
            assert_eq!(picture_size(&p), (200, 53), "{size:?}");
        }
        p.size = PictureSize::Small;
        assert_eq!(picture_size(&p), (151, 40));
    }

    #[test]
    fn the_text_editor_takes_one_table_a_picture_beside_the_text() {
        let picture = format!(
            "<img src=\"nimbra-sig:{}\" style=\"vertical-align:middle\">",
            "f".repeat(64)
        );
        let laid_out = beside(&picture, "<div>Ana</div><div><b>Nimbra</b></div>");
        assert_eq!(clean(&laid_out), laid_out);
        assert_eq!(clean_simple(&laid_out), laid_out);
        assert!(fits_text_editor(&laid_out));
        assert!(fits_text_editor(&format!(
            "<div>Best,</div>{laid_out}<div>Street 1</div>"
        )));
        // Any other table is for the HTML view: no picture in its first cell, other cells, rows.
        for table in [
            beside("<b>x</b>", "Ana"),
            beside(
                &picture.replace("nimbra-sig:ffff", "https://e.com/ffff"),
                "Ana",
            ),
            "<table><tr><td>a</td></tr></table>".to_string(),
            format!("<table><tr><td>{picture}</td><td>a</td><td>b</td></tr></table>"),
            format!(
                "<table><tr><td>{picture}</td><td>a</td></tr><tr><td>b</td><td>c</td></tr></table>"
            ),
            format!("<table bgcolor=\"#ff0000\"><tr><td>{picture}</td><td>a</td></tr></table>"),
        ] {
            assert!(!fits_text_editor(&table), "{table}");
        }
    }

    #[test]
    fn the_text_editor_keeps_the_signatures_own_pictures_only() {
        let id = "d".repeat(64);
        let html = format!(
            "<div>Ana</div><div><img src=\"nimbra-sig:{id}\" alt=\"Logo\" width=\"200\" height=\"53\" style=\"vertical-align:middle\"></div><div>Street 1</div>"
        );
        assert_eq!(clean_simple(&html), html);
        assert_eq!(clean(&html), html);
        assert!(fits_text_editor(&html));
        // Centred on its line however it came, in every form: kept, shown and sent.
        for style in ["", " style=\"vertical-align:top;float:left\""] {
            let came = format!("<img src=\"nimbra-sig:{id}\"{style}>");
            for out in [clean(&came), clean_simple(&came)] {
                assert_eq!(
                    out,
                    format!("<img src=\"nimbra-sig:{id}\" style=\"vertical-align:middle\">")
                );
            }
        }
        let shown = for_display_with(&html, |_| Some("data:image/png;base64,AAAA".to_string()));
        assert!(shown.contains("style=\"vertical-align:middle\""), "{shown}");
        // Full width, as a share of the message.
        let full = format!(
            "<div><img src=\"nimbra-sig:{id}\" width=\"100%\" style=\"vertical-align:middle\"></div>"
        );
        assert_eq!(clean_simple(&full), full);
        assert!(fits_text_editor(&full));
        // A picture from the web is still for the HTML view.
        assert!(!fits_text_editor(
            "<div><img src=\"https://e.com/l.png\"></div>"
        ));
        // Linked, too.
        let linked = format!(
            "<div><a href=\"https://nimbra.me/\"><img src=\"nimbra-sig:{id}\" style=\"vertical-align:middle\"></a></div>"
        );
        assert_eq!(clean_simple(&linked), linked);
        // An image from the web, or any other address, is for the HTML editor.
        for src in [
            "https://e.com/l.png",
            "data:image/png;base64,iVBORw0KGgo=",
            "nimbra-sig:../a",
            "file:///etc/passwd",
        ] {
            let out = clean_simple(&format!("<div>a<img src=\"{src}\">b</div>"));
            assert_eq!(out, "<div>ab</div>", "{src}");
        }
        // Several pictures, anywhere, in order and once each.
        let other = "e".repeat(64);
        let two = format!(
            "<img src=\"nimbra-sig:{other}\"><div>x</div><img src=\"nimbra-sig:{id}\"><img src=\"nimbra-sig:{other}\"><img src=\"https://e.com/l.png\">"
        );
        assert_eq!(pictures(&two), vec![other.clone(), id.clone()]);
        assert_eq!(image_sources(&two), vec!["https://e.com/l.png".to_string()]);
    }

    #[test]
    fn kept_pictures_are_kept_and_never_downloaded() {
        let id = "b".repeat(64);
        let html = format!("<img src=\"nimbra-sig:{id}\"><img src=\"https://e.com/l.png\">");
        let cleaned = clean(&html);
        assert!(cleaned.contains(&format!("nimbra-sig:{id}")));
        assert_eq!(
            image_sources(&cleaned),
            vec!["https://e.com/l.png".to_string()]
        );
        // Only a well-formed one.
        for bad in ["nimbra-sig:../a", "nimbra-sig:XYZ", "nimbra-sig:"] {
            assert!(
                !clean(&format!("<img src=\"{bad}\">")).contains("img"),
                "{bad}"
            );
        }
        // Shown from what is kept.
        let shown = for_display_with(&cleaned, |src| {
            (src == format!("nimbra-sig:{id}")).then(|| "data:image/png;base64,AAAA".to_string())
        });
        assert!(
            shown.contains("src=\"data:image/png;base64,AAAA\""),
            "{shown}"
        );
    }

    #[test]
    fn a_drafts_picture_is_the_kept_one_again() {
        use base64::Engine as _;
        let id = "c".repeat(64);
        let saved = inline_picture("<div>Ana</div>", &{
            let mut p = picture(crate::settings::PicturePlacement::Beside);
            p.id = id.clone();
            p
        });
        let data = base64::engine::general_purpose::STANDARD.encode(b"picture");
        let from_server = saved.replace(
            &format!("nimbra-sig:{id}"),
            &format!("data:image/png;base64,{data}"),
        );
        let adopt = |bytes: &[u8]| (bytes == b"picture").then(|| id.clone());
        assert_eq!(from_message_with(&from_server, adopt), saved);
        // One that is not ours goes, as any `data:` image in a signature does.
        let other = from_server.replace(&data, "b3RoZXI=");
        assert!(!from_message_with(&other, adopt).contains("<img"));
    }
}
