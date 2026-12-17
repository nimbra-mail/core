//!
//! https://tools.ietf.org/html/rfc2342
//!
//! IMAP4 Namespace
//!
//! (Nimbra: no imap-proto release reads a NAMESPACE response, and the `imap` crate takes a
//! line it cannot read for a BYE, which leaves the connection in the middle of the reply.)
//!

use std::borrow::Cow;

use nom::{
    branch::alt,
    bytes::complete::tag_no_case,
    character::complete::{char, space0, space1},
    combinator::{map, map_res},
    multi::{many0, many1},
    sequence::{delimited, preceded, tuple},
    IResult,
};

use crate::{
    parser::{
        core::{literal, nil, parenthesized_nonempty_list, quoted_utf8, string},
        rfc3501::unescaped,
    },
    types::*,
};

// A string as its text: a quoted one with its escapes undone, a literal as it is.
fn text(i: &[u8]) -> IResult<&[u8], Cow<'_, str>> {
    alt((
        map(quoted_utf8, unescaped),
        map(map_res(literal, std::str::from_utf8), Cow::Borrowed),
    ))(i)
}

// Namespace_Response_Extension = SP string SP "(" string *(SP string) ")"
fn namespace_response_extension(i: &[u8]) -> IResult<&[u8], ()> {
    map(
        tuple((space1, string, space1, parenthesized_nonempty_list(string))),
        |_| (),
    )(i)
}

// "(" string SP (<"> QUOTED_CHAR <"> / nil) *(Namespace_Response_Extension) ")"
fn namespace_description(i: &[u8]) -> IResult<&[u8], Namespace<'_>> {
    map(
        tuple((
            char('('),
            text,
            space1,
            alt((map(quoted_utf8, |d| Some(unescaped(d))), map(nil, |_| None))),
            many0(namespace_response_extension),
            space0,
            char(')'),
        )),
        |(_, prefix, _, delimiter, _, _, _)| Namespace { prefix, delimiter },
    )(i)
}

// Namespace = nil / "(" 1*( "(" string SP (<"> QUOTED_CHAR <"> / nil)
//     *(Namespace_Response_Extension) ")" ) ")"
// (A space between two is allowed: some servers write one.)
fn namespace(i: &[u8]) -> IResult<&[u8], Vec<Namespace<'_>>> {
    alt((
        map(nil, |_| Vec::new()),
        delimited(
            char('('),
            many1(preceded(space0, namespace_description)),
            preceded(space0, char(')')),
        ),
    ))(i)
}

// Namespace_Response = "*" SP "NAMESPACE" SP Namespace SP Namespace SP Namespace
// [RFC2342 - 6. Formal Syntax](https://tools.ietf.org/html/rfc2342#section-6)
pub(crate) fn resp_namespace(i: &[u8]) -> IResult<&[u8], Response<'_>> {
    map(
        tuple((
            tag_no_case("NAMESPACE"),
            space1,
            namespace,
            space1,
            namespace,
            space1,
            namespace,
        )),
        |(_, _, personal, _, other, _, shared)| Response::Namespace {
            personal,
            other,
            shared,
        },
    )(i)
}

#[cfg(test)]
mod tests {
    use crate::types::*;
    use std::borrow::Cow;

    fn ns<'a>(prefix: &'a str, delimiter: Option<&'a str>) -> Namespace<'a> {
        Namespace {
            prefix: Cow::Borrowed(prefix),
            delimiter: delimiter.map(Cow::Borrowed),
        }
    }

    #[test]
    fn namespaces_are_read() {
        let line = b"* NAMESPACE ((\"\" \"/\")) ((\"shared/\" \"/\")) ((\"Public/\" \"/\"))\r\n";
        assert_eq!(
            crate::parser::parse_response(line),
            Ok((
                &b""[..],
                Response::Namespace {
                    personal: vec![ns("", Some("/"))],
                    other: vec![ns("shared/", Some("/"))],
                    shared: vec![ns("Public/", Some("/"))],
                }
            ))
        );
        // NIL for none, several in one (with and without a space between), a flat one, an
        // extension, escapes, and a lower-case name.
        let line = b"* namespace ((\"INBOX.\" \".\")(\"#mh/\" NIL \"X-PARAM\" (\"A\" \"B\"))) NIL ((\"we\\\"ird.\" \".\") (\"#news.\" \".\"))\r\n";
        assert_eq!(
            crate::parser::parse_response(line),
            Ok((
                &b""[..],
                Response::Namespace {
                    personal: vec![ns("INBOX.", Some(".")), ns("#mh/", None)],
                    other: vec![],
                    shared: vec![ns("we\"ird.", Some(".")), ns("#news.", Some("."))],
                }
            ))
        );
    }

    #[test]
    fn a_namespace_response_missing_a_part_is_not_read() {
        assert!(crate::parser::parse_response(b"* NAMESPACE ((\"\" \"/\")) NIL\r\n").is_err());
        assert!(crate::parser::parse_response(b"* NAMESPACE () NIL NIL\r\n").is_err());
    }
}
