//! The missing attachment check: whether what was written speaks of a file that comes with
//! the message, for a question before it goes with none attached. Read here, on the device.

/// The words that say a file comes with a message, by language (as `Settings::language`
/// names them), comma separated. A word ending in "*" is a stem: it matches any word that
/// starts with it.
const WORDS: &[(&str, &str)] = &[
    (
        "cs",
        "v příloze, přiložen*, přikládám, příloha, přílohu, přílohy, attached, attachment",
    ),
    (
        "da",
        "vedhæftet, vedhæftede, vedhæfter, vedhæftning, vedhæftningen, se vedhæftede",
    ),
    (
        "de",
        "angehängt, anbei, Anhang, im Anhang, angehängte, hänge ich an",
    ),
    (
        "el",
        "συνημμένο, συνημμένα, επισυνάπτω, επισυνάπτεται, επισυνάπτονται",
    ),
    (
        "en-US",
        "attached, attachment, attachments, attach, see attached, I've attached, included the file",
    ),
    (
        "es",
        "adjunto, adjunta, adjuntos, adjuntas, archivo adjunto, te adjunto",
    ),
    ("fi", "liitteenä, liite, liitteet, liitteessä, liitin"),
    (
        "fr",
        "pièce jointe, pièces jointes, ci-joint, ci-jointe, en pièce jointe, je joins",
    ),
    (
        "hu",
        "csatolva, csatolom, csatolt, csatolmány, csatolmányban, mellékelem, mellékelve",
    ),
    (
        "it",
        "allegato, allegati, allegata, allego, in allegato, vedi allegato",
    ),
    ("ja", "添付, 添付ファイル, 添付しました, 添付します"),
    ("ko", "첨부, 첨부파일, 첨부 파일, 첨부합니다, 첨부했습니다"),
    ("nb", "vedlagt, vedlegg, vedlegget, legger ved, se vedlagt"),
    (
        "nl",
        "bijgevoegd, bijlage, bijlagen, in de bijlage, bijgaand, voeg ik bij",
    ),
    (
        "pl",
        "w załączniku, załącznik, załączniki, załączam, załączony, załączona",
    ),
    (
        "pt-BR",
        "anexo, anexos, anexado, anexada, em anexo, segue anexo",
    ),
    (
        "pt-PT",
        "anexo, anexos, anexado, anexada, em anexo, segue em anexo",
    ),
    (
        "ro",
        "atașat, atașată, atașez, atașament, atașamentul, în atașament",
    ),
    (
        "ru",
        "во вложении, вложение, вложения, прикрепил, прикрепила, прикрепляю, прилагаю",
    ),
    (
        "sq",
        "bashkëngjitur, bashkëngjitje, bashkëngjitjen, bashkëngjis",
    ),
    (
        "sv",
        "bifogad, bifogat, bifogade, bifogar, bilaga, bilagan, se bifogad",
    ),
    (
        "tr",
        "ekte, ek dosya, ekli, ekteki, ekledim, ekte bulabilirsiniz",
    ),
    (
        "uk",
        "у вкладенні, вкладення, прикріпив, прикріпила, прикріплюю, додаю файл",
    ),
    ("zh-Hans", "附件, 附上, 见附件, 已附上"),
    ("zh-Hant", "附件, 附上, 請見附件, 已附上"),
];

/// The words of `language`: a language tag as a system gives one ("de-AT", "zh-Hant-HK",
/// "nb_NO"), in any case. `None` for a language Nimbra does not speak.
fn words(language: &str) -> Option<&'static str> {
    let tag = language.trim().replace('_', "-").to_lowercase();
    let mut parts = tag.split('-');
    let primary = parts.next().unwrap_or_default();
    let has = |wanted: &[&str]| tag.split('-').skip(1).any(|part| wanted.contains(&part));
    let id = match primary {
        "en" => "en-US",
        "pt" if has(&["pt", "ao", "mz", "cv", "gw", "st", "tl"]) => "pt-PT",
        "pt" => "pt-BR",
        "zh" if has(&["hans"]) => "zh-Hans",
        "zh" if has(&["hant", "tw", "hk", "mo"]) => "zh-Hant",
        "zh" => "zh-Hans",
        "no" | "nn" => "nb",
        other => other,
    };
    WORDS
        .iter()
        .find(|(language, _)| *language == id)
        .map(|(_, words)| *words)
}

/// The first of the words that say a file comes with a message (`language`'s, a language
/// tag, then English) in what was written: whole words, any case, quoted lines ("> ") left
/// out. Give it only what was typed: a signature or a quoted message that speaks of
/// attachments (a disclaimer) must not ask on every send.
pub fn mentions_attachment(written: &str, language: &str) -> Option<String> {
    let text: String = written
        .lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .collect::<Vec<_>>()
        .join("\n")
        .replace('’', "'")
        .to_lowercase();
    let lists = [words(language), words("en")];
    lists
        .into_iter()
        .flatten()
        .flat_map(|list| list.split(','))
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .find(|word| {
            let lower = word.replace('’', "'").to_lowercase();
            let (stem, open) = match lower.strip_suffix('*') {
                Some(stem) => (stem.to_string(), true),
                None => (lower, false),
            };
            text.match_indices(&stem).any(|(at, _)| {
                let before = text[..at].chars().next_back();
                let after = text[at + stem.len()..].chars().next();
                let edge = |inner: Option<char>, outer: Option<char>| {
                    // Scripts written without spaces between words have no edges to keep to.
                    !inner.is_some_and(spaced) || !outer.is_some_and(char::is_alphanumeric)
                };
                edge(stem.chars().next(), before) && (open || edge(stem.chars().next_back(), after))
            })
        })
        .map(|word| word.trim_end_matches('*').to_string())
}

/// A letter of a script that puts spaces between words (not Chinese, Japanese or Korean).
fn spaced(c: char) -> bool {
    c.is_alphanumeric()
        && !matches!(c as u32, 0x3040..=0x30FF | 0x3400..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attachment_is_noticed_only_when_written_of() {
        let found = |text: &str| mentions_attachment(text, "en-US");
        assert_eq!(found("See attached for the plan."), Some("attached".into()));
        assert_eq!(found("I’ve ATTACHED the file"), Some("attached".into()));
        assert_eq!(
            found("The attachments are below"),
            Some("attachments".into())
        );
        // Whole words only, and never in the quoted message.
        assert_eq!(found("I'm attaching nothing, just detached."), None);
        assert_eq!(found("Thanks!\n> I attached the report"), None);
        assert_eq!(found("Lunch tomorrow?"), None);
    }

    #[test]
    fn it_is_noticed_in_the_language_written_and_in_english() {
        let german = |text: &str| mentions_attachment(text, "de-AT");
        assert_eq!(german("Anbei der Plan."), Some("anbei".into()));
        assert_eq!(german("The plan is attached."), Some("attached".into()));
        assert_eq!(mentions_attachment("Anbei der Plan.", "fr"), None);
        // A stem, and scripts written without spaces.
        assert_eq!(
            mentions_attachment("Soubor je přiloženÝ", "cs"),
            Some("přiložen".into())
        );
        assert_eq!(
            mentions_attachment("資料を添付しました。", "ja-JP"),
            Some("添付".into())
        );
        assert_eq!(
            mentions_attachment("請見附件。", "zh-TW"),
            Some("附件".into())
        );
    }

    #[test]
    fn a_systems_language_tags_name_nimbras_languages() {
        for (tag, id) in [
            ("en-GB", "en-US"),
            ("pt", "pt-BR"),
            ("pt-PT", "pt-PT"),
            ("nb_NO", "nb"),
            ("no", "nb"),
            ("zh-Hant-HK", "zh-Hant"),
            ("zh-CN", "zh-Hans"),
            ("sq", "sq"),
        ] {
            let of = |id: &str| WORDS.iter().find(|(l, _)| *l == id).map(|(_, w)| *w);
            assert_eq!(words(tag), of(id), "{tag}");
            assert!(of(id).is_some(), "{id}");
        }
        assert_eq!(words("xx"), None);
        assert_eq!(words(""), None);
        // A language without its own words still has the English ones.
        assert_eq!(
            mentions_attachment("Attached.", ""),
            Some("attached".into())
        );
    }
}
