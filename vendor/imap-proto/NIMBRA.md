# imap-proto 0.16.7, patched for Nimbra

The `imap` crate (3.0.0-alpha.15, the latest) depends on `imap-proto` 0.16, whose parser
rejects a `BODYSTRUCTURE` whose transfer encoding is `NIL`. iCloud sends exactly that for a
part with no `Content-Transfer-Encoding` header, so one such message failed a whole FETCH
(reported by `imap` as a BYE), and an iCloud account could not load its mail.

The one change, backported from imap-proto 0.17 (which accepts `NIL` as `7BIT`):
`body_encoding` in `src/parser/rfc3501/body_structure.rs`, with a test.

Used through `[patch.crates-io]` in this workspace and in the desktop app. Remove this
folder and both patches once `imap` depends on imap-proto 0.17 or later.

Upstream: https://github.com/djc/tokio-imap (MIT OR Apache-2.0, see the license files).
