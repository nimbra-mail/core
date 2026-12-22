//! A message read: S/MIME layers taken off, outermost first, until what is left is the
//! message itself, which `mime` reads as it reads any. Each layer's verdict goes into the
//! message's `Security`.
//!
//! - `multipart/signed`: the first part is what was signed, byte for byte between the
//!   boundaries; the second its detached signature.
//! - `application/pkcs7-mime`: signed data holding what it signs, or enveloped data,
//!   decrypted with the account's key.
//!
//! What is left keeps the outer message's headers (From, Subject, Date) and takes the
//! inner entity's `Content-*` ones. Anything that cannot be opened is left as it is, so a
//! message is always shown.

use std::borrow::Cow;

use mail_parser::MessageParser;

use super::cms::{self, Kind};
use super::{Certificate, Encryption, Keys, Scheme, Security, Signature, Verdict};

/// The most layers taken off one message: signed and encrypted, and signed again inside.
const MAX_LAYERS: usize = 3;

/// A message with its S/MIME layers taken off.
pub(crate) struct Opened<'a> {
    /// The message to read: `raw` itself when it was not S/MIME.
    pub raw: Cow<'a, [u8]>,
    pub security: Security,
}

/// Takes `raw`'s S/MIME layers off. Ordinary mail is handed back as it is, after reading
/// its headers alone.
pub(crate) fn open<'a>(raw: &'a [u8], keys: &Keys) -> Opened<'a> {
    let mut opened = Opened {
        raw: Cow::Borrowed(raw),
        security: Security::default(),
    };
    for _ in 0..MAX_LAYERS {
        match peel(&opened.raw, keys) {
            Peeled::Plain => break,
            Peeled::Locked(scheme) => {
                opened.security.encryption = Encryption::Locked;
                opened.security.scheme = scheme;
                break;
            }
            Peeled::Unchecked(inner) => opened.raw = Cow::Owned(inner),
            Peeled::Unopened(signature) => {
                opened.security.signature = opened.security.signature.or(Some(signature));
                break;
            }
            Peeled::Layer { inner, signature } => {
                if signature.is_some() {
                    // The outermost signature speaks for the message; one inside it signs
                    // nothing more.
                    opened.security.signature = opened.security.signature.or(signature);
                } else {
                    opened.security.encryption = Encryption::Decrypted;
                }
                opened.raw = Cow::Owned(inner);
            }
        }
    }
    opened
}

enum Peeled {
    /// Not S/MIME (any more): nothing to take off.
    Plain,
    /// Encrypted to a key this device does not have (or, for OpenPGP, cannot read yet).
    Locked(Scheme),
    /// A PGP/MIME signature taken off unchecked: what it signs, with no verdict. OpenPGP
    /// is not read yet; its `signature.asc` is not a file the sender attached.
    Unchecked(Vec<u8>),
    /// Signed with what it signs inside the signature, which does not hold: what it says
    /// cannot be taken out, so the message stays as it came (its `smime.p7m` a file).
    Unopened(Signature),
    /// One layer taken off: the message inside, and the signature when it was signed.
    Layer {
        inner: Vec<u8>,
        signature: Option<Signature>,
    },
}

fn peel(raw: &[u8], keys: &Keys) -> Peeled {
    let Some(head) = MessageParser::default().parse_headers(raw) else {
        return Peeled::Plain;
    };
    let Some(kind) = head.content_type() else {
        return Peeled::Plain;
    };
    let subtype = kind.subtype().unwrap_or_default().to_ascii_lowercase();
    // `multipart/signed` and `multipart/encrypted` say what they are in their `protocol`
    // (RFC 1847): S/MIME's and OpenPGP's are told apart by it, and any other is left as
    // ordinary mail.
    let protocol = kind
        .attribute("protocol")
        .map(|protocol| protocol.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let boundary = kind.attribute("boundary");
    match (
        kind.ctype().to_ascii_lowercase().as_str(),
        subtype.as_str(),
        protocol.as_str(),
    ) {
        (
            "multipart",
            "signed",
            "application/pkcs7-signature" | "application/x-pkcs7-signature",
        ) => match boundary {
            Some(boundary) => detached(raw, boundary),
            None => Peeled::Plain,
        },
        ("multipart", "signed", "application/pgp-signature") => match boundary {
            Some(boundary) => unchecked(raw, boundary),
            None => Peeled::Plain,
        },
        ("multipart", "encrypted", "application/pgp-encrypted") => Peeled::Locked(Scheme::OpenPgp),
        ("application", "pkcs7-mime" | "x-pkcs7-mime", _) => opaque(raw, keys),
        _ => Peeled::Plain,
    }
}

/// `multipart/signed`: its first part checked against the signature in its second.
fn detached(raw: &[u8], boundary: &str) -> Peeled {
    let Some(body) = body_offset(raw) else {
        return Peeled::Plain;
    };
    let parts = parts(&raw[body..], boundary);
    let (Some(content), Some(signature)) = (parts.first(), parts.get(1)) else {
        return Peeled::Plain;
    };
    let Some(der) = MessageParser::default()
        .parse(*signature)
        .map(|part| part.root_part().decoded().into_owned())
    else {
        return Peeled::Plain;
    };
    let content = canonical(content);
    let checked = cms::verify(&der, Some(&content));
    Peeled::Layer {
        inner: spliced(raw, body, &content),
        signature: Some(signature_of(raw, checked.verdict, checked.signer)),
    }
}

/// PGP/MIME `multipart/signed`: its first part, as ordinary mail, until OpenPGP
/// signatures are checked.
fn unchecked(raw: &[u8], boundary: &str) -> Peeled {
    let Some(body) = body_offset(raw) else {
        return Peeled::Plain;
    };
    match parts(&raw[body..], boundary).first() {
        Some(content) => Peeled::Unchecked(spliced(raw, body, content)),
        None => Peeled::Plain,
    }
}

/// `application/pkcs7-mime`: signed data, or enveloped data for this account.
fn opaque(raw: &[u8], keys: &Keys) -> Peeled {
    let Some(parsed) = MessageParser::default().parse(raw) else {
        return Peeled::Plain;
    };
    let decoded = parsed.root_part().decoded();
    let der: &[u8] = &decoded;
    let body = parsed.root_part().offset_body() as usize;
    match cms::kind(der) {
        Kind::Signed => {
            let checked = cms::verify(der, None);
            if checked.verdict == Verdict::Invalid {
                return Peeled::Unopened(signature_of(raw, checked.verdict, checked.signer));
            }
            Peeled::Layer {
                inner: spliced(raw, body, &checked.content),
                signature: Some(signature_of(raw, checked.verdict, checked.signer)),
            }
        }
        Kind::Enveloped => {
            let decrypted = keys
                .identity()
                .ok()
                .flatten()
                .and_then(|identity| cms::decrypt(&identity, der).ok());
            match decrypted {
                Some(entity) => Peeled::Layer {
                    inner: spliced(raw, body, &entity),
                    signature: None,
                },
                None => Peeled::Locked(Scheme::Smime),
            }
        }
        Kind::Other => Peeled::Plain,
    }
}

/// The signature as the user is shown it: a `Mismatch` when its certificate is not for
/// the sender; a trusted one's certificate is kept to encrypt to them.
fn signature_of(raw: &[u8], verdict: Verdict, signer: Option<openssl::x509::X509>) -> Signature {
    let from = crate::mime::headers(raw)
        .map(|headers| headers.from.address)
        .unwrap_or_default();
    let certificate = signer.as_ref().map(|cert| Certificate::of(cert));
    let verdict = match (&certificate, verdict) {
        (_, Verdict::Invalid) => Verdict::Invalid,
        (Some(certificate), verdict) if certificate.is_for(&from) => verdict,
        _ => Verdict::Mismatch,
    };
    if verdict == Verdict::Trusted
        && let Some(cert) = &signer
    {
        super::book::learn(cert, &from);
    }
    Signature {
        verdict,
        signer: certificate,
    }
}

/// The message inside: the outer headers but its `Content-*` ones, then `entity`.
fn spliced(raw: &[u8], body: usize, entity: &[u8]) -> Vec<u8> {
    let mut inner = Vec::with_capacity(body + entity.len());
    for field in fields(&raw[..body.min(raw.len())]) {
        let name = field.split(|&b| b == b':').next().unwrap_or_default();
        if !name
            .trim_ascii()
            .to_ascii_lowercase()
            .starts_with(b"content-")
        {
            inner.extend_from_slice(field);
        }
    }
    inner.extend_from_slice(entity);
    inner
}

/// A header block's fields, each with its folded lines and line breaks.
fn fields(head: &[u8]) -> Vec<&[u8]> {
    let mut fields: Vec<&[u8]> = Vec::new();
    let mut start = 0;
    for (at, _) in head.iter().enumerate().filter(|(_, b)| **b == b'\n') {
        let next = at + 1;
        let folded = matches!(head.get(next), Some(b' ' | b'\t'));
        if !folded {
            let field = &head[start..next];
            if !field.trim_ascii().is_empty() {
                fields.push(field);
            }
            start = next;
        }
    }
    fields
}

/// Where the body starts: after the first empty line.
fn body_offset(raw: &[u8]) -> Option<usize> {
    let crlf = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| at + 4);
    let lf = raw.windows(2).position(|w| w == b"\n\n").map(|at| at + 2);
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// A multipart body's parts (RFC 2046), each without the line break before the next
/// boundary, which belongs to the boundary.
pub(super) fn parts<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let delimiter = format!("--{boundary}");
    let delimiter = delimiter.as_bytes();
    let mut parts = Vec::new();
    let mut open: Option<usize> = None;
    let line_starts = std::iter::once(0).chain(
        body.iter()
            .enumerate()
            .filter_map(|(at, b)| (*b == b'\n').then_some(at + 1)),
    );
    for at in line_starts {
        let Some(rest) = body[at..].strip_prefix(delimiter) else {
            continue;
        };
        // A longer boundary that starts with this one is not this one, nor one that goes on
        // after a single dash (a PEC envelope's `----=_Part_1-outer` inside the signature's
        // `----=_Part_1`): only the closing `--` or the end of the line may follow.
        let closing = rest.starts_with(b"--");
        if !closing && !matches!(rest.first(), None | Some(b'\r' | b'\n' | b' ' | b'\t')) {
            continue;
        }
        if let Some(start) = open {
            let mut end = at;
            if end > start && body[end - 1] == b'\n' {
                end -= 1;
                if end > start && body[end - 1] == b'\r' {
                    end -= 1;
                }
            }
            parts.push(&body[start..end]);
        }
        if closing {
            break;
        }
        let next_line = body[at..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(body.len(), |end| at + end + 1);
        open = Some(next_line);
    }
    parts
}

/// What was signed, with CRLF line breaks as it was signed: a server or a file that kept
/// bare LFs changed only that.
fn canonical(content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + content.len() / 32);
    let mut previous = 0u8;
    for &b in content {
        if b == b'\n' && previous != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        previous = b;
    }
    out
}
