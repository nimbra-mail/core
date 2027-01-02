//! How a thread's messages are kept (`contents.data`): their JSON (`Content`), then the
//! latest one's HTML, compressed together. An email's HTML repeats itself so much that it
//! takes about a fifth of the room, which is as much less to encrypt and to write.
//!
//! Those kept through 0.1.149 are as they were: the JSON on its own, its HTML in the `html`
//! column beside it. Both are read here. Those versions take one kept this way for one that
//! no longer reads, and ask the server for it again.

use std::borrow::Cow;
use std::io::{Read, Write};

use anyhow::Result;
use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use serde::de::DeserializeOwned;

/// What a compressed one starts with, which no JSON does.
const MARK: u8 = 1;
/// Before what is compressed: the mark, and the length of the JSON and of the HTML (`u32`,
/// little-endian; `NO_HTML` without any).
const HEAD: usize = 9;
const NO_HTML: u32 = u32::MAX;
/// The most either part (the JSON or the HTML) may come to, once inflated: 256 MiB, matching
/// `imap_compress::ANSWER_MOST` and well below `NO_HTML`.
const MAX_PART: u32 = 256 << 20;

/// `json` and `html` as they are kept.
pub(super) fn pack(json: &[u8], html: Option<&str>) -> Result<Vec<u8>> {
    let length = |bytes: usize| -> Result<u32> {
        anyhow::ensure!(bytes <= MAX_PART as usize, "messages too long to keep");
        Ok(bytes as u32)
    };
    let json_len = length(json.len())?;
    let html_len = html.map_or(Ok(NO_HTML), |h| length(h.len()))?;
    let mut kept = Vec::with_capacity(HEAD + (json.len() + html.map_or(0, str::len)) / 4);
    kept.push(MARK);
    kept.extend(json_len.to_le_bytes());
    kept.extend(html_len.to_le_bytes());
    // The quickest: the slower ones gain a few hundredths for several times the work.
    let mut packer = DeflateEncoder::new(kept, Compression::fast());
    packer.write_all(json)?;
    packer.write_all(html.unwrap_or_default().as_bytes())?;
    Ok(packer.finish()?)
}

/// The messages in `kept`, without the latest one's HTML: what comes after them is not
/// even read.
pub(super) fn messages<T: DeserializeOwned>(kept: &[u8]) -> Result<T> {
    let json = match Packed::of(kept) {
        Some(mut packed) => Cow::Owned(packed.take(packed.json)?),
        None => Cow::Borrowed(kept),
    };
    Ok(serde_json::from_slice(&json)?)
}

/// The messages in `kept`, and the latest one's HTML: in it, or as it was kept beside it
/// (`html`).
pub(super) fn with_html<T: DeserializeOwned>(
    kept: &[u8],
    html: Option<String>,
) -> Result<(T, Option<String>)> {
    let (json, html) = unpack(kept, html)?;
    Ok((serde_json::from_slice(&json)?, html))
}

fn unpack(kept: &[u8], html: Option<String>) -> Result<(Cow<'_, [u8]>, Option<String>)> {
    let Some(mut packed) = Packed::of(kept) else {
        return Ok((Cow::Borrowed(kept), html));
    };
    let json = packed.take(packed.json)?;
    let html = match packed.html {
        NO_HTML => None,
        length => Some(String::from_utf8(packed.take(length)?)?),
    };
    anyhow::ensure!(
        packed.rest.read(&mut [0])? == 0,
        "kept messages had trailing data"
    );
    Ok((Cow::Owned(json), html))
}

/// A compressed one, being read.
struct Packed<'a> {
    json: u32,
    html: u32,
    rest: DeflateDecoder<&'a [u8]>,
}

impl<'a> Packed<'a> {
    /// None for one kept as JSON.
    fn of(kept: &'a [u8]) -> Option<Self> {
        let (head, rest) = kept.split_at_checked(HEAD)?;
        let length = |at: usize| Some(u32::from_le_bytes(head[at..at + 4].try_into().ok()?));
        (head[0] == MARK).then_some(Packed {
            json: length(1)?,
            html: length(5)?,
            rest: DeflateDecoder::new(rest),
        })
    }

    /// The `length` bytes that come next.
    fn take(&mut self, length: u32) -> Result<Vec<u8>> {
        anyhow::ensure!(length <= MAX_PART, "kept messages too long");
        let mut bytes = Vec::new();
        (&mut self.rest)
            .take(length.into())
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() == length as usize, "kept messages cut short");
        Ok(bytes)
    }
}

/// Everything kept in `tx` as versions through 0.1.149 kept it.
#[cfg(test)]
pub(super) fn as_before(tx: &rusqlite::Transaction) -> Result<()> {
    let kept: Vec<(i64, Vec<u8>, Option<String>)> = tx
        .prepare("SELECT thread, data, html FROM contents")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (thread, data, html) in kept {
        let (json, html) = unpack(&data, html)?;
        let bytes = json.len() + html.as_ref().map_or(0, String::len);
        tx.execute(
            "UPDATE contents SET data = ?2, html = ?3, bytes = ?4 WHERE thread = ?1",
            rusqlite::params![thread, json, html, bytes as i64],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type Json = serde_json::Value;

    #[test]
    fn what_is_kept_is_read_back() {
        let json = br#"{"said":"d\u00e9j\u00e0 vu"}"#;
        let page = "<td style=\"color:red\">déjà vu</td>".repeat(200);
        for html in [None, Some(""), Some("<p>1</p>"), Some(page.as_str())] {
            let kept = pack(json, html).unwrap();
            let (said, read): (Json, _) = with_html(&kept, None).unwrap();
            assert_eq!(said["said"], "déjà vu");
            assert_eq!(read.as_deref(), html);
            assert_eq!(messages::<Json>(&kept).unwrap(), said);
        }
        assert!(pack(json, Some(&page)).unwrap().len() < page.len() / 20);
    }

    #[test]
    fn what_was_kept_before_is_read_as_it_is() {
        let json = br#"{"said":1}"#;
        let html = Some("<p>1</p>".to_string());
        let (said, read): (Json, _) = with_html(json, html.clone()).unwrap();
        assert_eq!((&said["said"], read), (&1.into(), html));
        assert_eq!(messages::<Json>(json).unwrap(), said);
    }

    #[test]
    fn one_cut_short_does_not_read() {
        let kept = pack(br#"{"said":1}"#, Some(&"<p>1</p>".repeat(50))).unwrap();
        for end in [0, 1, HEAD - 1, HEAD, kept.len() / 2, kept.len() - 1] {
            assert!(with_html::<Json>(&kept[..end], None).is_err(), "{end}");
        }
    }

    #[test]
    fn part_past_limit_does_not_read() {
        for bad in [MAX_PART + 1, u32::MAX - 1] {
            let mut kept = pack(br#"{"said":1}"#, None).unwrap();
            kept[1..5].copy_from_slice(&bad.to_le_bytes());
            let err = messages::<Json>(&kept).unwrap_err();
            assert!(err.to_string().contains("too long"), "{bad}: {err}");
            let err = with_html::<Json>(&kept, None).unwrap_err();
            assert!(err.to_string().contains("too long"), "{bad}: {err}");

            let mut kept = pack(br#"{"said":1}"#, Some("<p>1</p>")).unwrap();
            kept[5..9].copy_from_slice(&bad.to_le_bytes());
            let err = with_html::<Json>(&kept, None).unwrap_err();
            assert!(err.to_string().contains("too long"), "{bad}: {err}");
        }
    }

    #[test]
    fn trailing_data_does_not_read() {
        let json = br#"{"said":1}"#;
        for html in [None, Some("<p>1</p>")] {
            let mut kept = Vec::new();
            kept.push(MARK);
            kept.extend((json.len() as u32).to_le_bytes());
            kept.extend(html.map_or(NO_HTML, |h| h.len() as u32).to_le_bytes());
            let mut packer = DeflateEncoder::new(kept, Compression::fast());
            packer.write_all(json).unwrap();
            packer
                .write_all(html.unwrap_or_default().as_bytes())
                .unwrap();
            packer.write_all(b"extra").unwrap();
            let kept = packer.finish().unwrap();

            let err = with_html::<Json>(&kept, None).unwrap_err();
            assert!(err.to_string().contains("trailing data"), "{err}");
        }
    }
}
