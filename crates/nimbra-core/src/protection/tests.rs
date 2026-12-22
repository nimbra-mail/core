//! What both standards share: the router, the draft header, and stored shapes read both
//! ways (by this version and by one from before `scheme`).

use serde::Deserialize;

use super::*;

#[test]
fn content_types_go_to_their_standard_by_protocol() {
    let s = Some(Scheme::Smime);
    let p = Some(Scheme::OpenPgp);
    for (kind, protocol, scheme) in [
        ("application/pkcs7-mime", None, s),
        ("Application/X-PKCS7-MIME", None, s),
        ("multipart/signed", Some("application/pkcs7-signature"), s),
        (
            "multipart/signed",
            Some(" Application/X-PKCS7-Signature "),
            s,
        ),
        ("multipart/signed", Some("application/pgp-signature"), p),
        ("MULTIPART/ENCRYPTED", Some("application/PGP-encrypted"), p),
        ("multipart/signed", None, None),
        ("multipart/signed", Some("application/x-unknown"), None),
        ("multipart/encrypted", None, None),
        ("multipart/encrypted", Some("application/pkcs7-mime"), None),
        ("multipart/mixed", Some("application/pgp-signature"), None),
        ("text/plain", None, None),
    ] {
        assert_eq!(scheme_of(kind, protocol), scheme, "{kind} {protocol:?}");
    }
}

#[test]
fn the_draft_header_keeps_s_mime_as_it_was_and_marks_openpgp() {
    let smime = Protection {
        sign: true,
        encrypt: true,
        scheme: Scheme::Smime,
    };
    assert_eq!(smime.header_value(), "sign, encrypt");
    assert_eq!(protection_of("sign, encrypt"), smime);
    let openpgp = Protection {
        scheme: Scheme::OpenPgp,
        ..smime
    };
    assert_eq!(openpgp.header_value(), "openpgp, sign, encrypt");
    assert_eq!(protection_of("openpgp, sign, encrypt"), openpgp);
    assert_eq!(
        protection_of(" OpenPGP ,Encrypt"),
        Protection {
            encrypt: true,
            scheme: Scheme::OpenPgp,
            ..Protection::default()
        }
    );
    // Unknown words are nothing; `openpgp` alone asks for nothing.
    assert!(!protection_of("openpgp, compress").any());
    // An older version reads only the words it knows: an OpenPGP draft asks it for the
    // same, in S/MIME, which fails without a certificate rather than sending the draft.
    let older = |value: &str| {
        let asks = |name: &str| {
            value
                .split(',')
                .any(|w| w.trim().eq_ignore_ascii_case(name))
        };
        (asks("sign"), asks("encrypt"))
    };
    assert_eq!(older(&openpgp.header_value()), (true, true));
}

#[test]
fn nothing_asked_is_the_entity_byte_for_byte_in_either_standard() {
    let entity = b"Content-Type: text/plain\r\n\r\nHi\r\n".to_vec();
    for scheme in [Scheme::Smime, Scheme::OpenPgp] {
        let protection = Protection {
            scheme,
            ..Protection::default()
        };
        let sealed = seal(
            entity.clone(),
            protection,
            &Keys::none(),
            "a@x.test",
            &[],
            &[],
            false,
        );
        assert_eq!(sealed.unwrap(), entity);
        // A draft is never signed: one that asks only for that goes as it is.
        let sign = Protection {
            sign: true,
            scheme,
            ..Protection::default()
        };
        let draft = seal(
            entity.clone(),
            sign,
            &Keys::none(),
            "a@x.test",
            &[],
            &[],
            true,
        );
        assert_eq!(draft.unwrap(), entity);
    }
}

/// `Security` as an older version has it: no `scheme`.
#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct OlderSecurity {
    signature: Option<Signature>,
    encryption: Encryption,
}

/// `Protection` as an older version has it.
#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct OlderProtection {
    sign: bool,
    encrypt: bool,
}

#[test]
fn stored_shapes_read_the_same_both_ways() {
    // S/MIME writes exactly what it wrote before: no `scheme`.
    let smime = Security {
        signature: Some(Signature {
            verdict: Verdict::Trusted,
            signer: None,
        }),
        encryption: Encryption::Decrypted,
        scheme: Scheme::Smime,
    };
    let json = serde_json::to_string(&smime).unwrap();
    assert_eq!(
        json,
        r#"{"signature":{"verdict":"trusted"},"encryption":"decrypted"}"#
    );
    assert_eq!(serde_json::from_str::<Security>(&json).unwrap(), smime);
    // OpenPGP names itself; an older version reads it as S/MIME-shaped, the same verdict.
    let openpgp = Security {
        encryption: Encryption::Locked,
        scheme: Scheme::OpenPgp,
        ..Security::default()
    };
    let json = serde_json::to_string(&openpgp).unwrap();
    assert_eq!(json, r#"{"encryption":"locked","scheme":"openpgp"}"#);
    assert_eq!(serde_json::from_str::<Security>(&json).unwrap(), openpgp);
    assert_eq!(
        serde_json::from_str::<OlderSecurity>(&json).unwrap(),
        OlderSecurity {
            signature: None,
            encryption: Encryption::Locked,
        }
    );
    // A scheme from a newer version than this one: a row that does not read is lost, so
    // this documents what happens (`Header` falls back as a whole, below).
    assert!(serde_json::from_str::<Security>(r#"{"scheme":"later"}"#).is_err());

    // Protection: S/MIME's settings and queued mail as before.
    let asked = Protection {
        sign: true,
        ..Protection::default()
    };
    assert_eq!(
        serde_json::to_string(&asked).unwrap(),
        r#"{"sign":true,"encrypt":false}"#
    );
    assert_eq!(
        serde_json::from_str::<Protection>(r#"{"sign":true}"#).unwrap(),
        asked
    );
    let openpgp = Protection {
        scheme: Scheme::OpenPgp,
        ..asked
    };
    let json = serde_json::to_string(&openpgp).unwrap();
    assert_eq!(json, r#"{"sign":true,"encrypt":false,"scheme":"openpgp"}"#);
    assert_eq!(serde_json::from_str::<Protection>(&json).unwrap(), openpgp);
    assert_eq!(
        serde_json::from_str::<OlderProtection>(&json).unwrap(),
        OlderProtection {
            sign: true,
            encrypt: false
        }
    );
}

#[test]
fn a_listing_header_with_fields_it_does_not_know_still_reads() {
    let header = crate::listing::Header {
        security: Security {
            encryption: Encryption::Locked,
            scheme: Scheme::OpenPgp,
            ..Security::default()
        },
        ..Default::default()
    };
    let mut json: serde_json::Value = serde_json::to_value(&header).unwrap();
    assert_eq!(json["security"]["scheme"], "openpgp");
    // Fields from a later version, on the header and inside `security`.
    json["later"] = serde_json::json!(1);
    json["security"]["later"] = serde_json::json!({ "x": true });
    let back: crate::listing::Header = serde_json::from_value(json).unwrap();
    assert_eq!(back, header);
    // Mail without any security still writes none.
    let plain = serde_json::to_string(&crate::listing::Header::default()).unwrap();
    assert!(!plain.contains("security") && !plain.contains("scheme"));
}
