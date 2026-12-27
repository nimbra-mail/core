//! COMPRESS=DEFLATE (RFC 4978) on an IMAP connection: once the server says OK to
//! `COMPRESS DEFLATE`, both ways are raw DEFLATE. Mail is text that packs well (headers,
//! HTML, base64), so a sync moves a fraction of the bytes.
//!
//! The imap crate keeps its stream inside the session, out of reach, so the stream turns
//! compression on by itself, when told to listen: `signed_in` arms it (`Ask::arm`) right
//! before it sends `COMPRESS DEFLATE`, and the stream then hands out no more than one line
//! at a time until a tagged line comes. Commands go one at a time, so that line is the
//! command's answer. On an OK, what the server sends after it is compressed, and so never
//! reaches the library's buffer as if it were plain. Whatever the answer, the stream stops
//! listening; what is written (a draft's text, a sign-in) is never looked at.
//!
//! `NIMBRA_IMAP_COMPRESS=off` turns it off: `COMPRESS DEFLATE` is never sent (`wanted`).
//! A host whose answer to it failed (cut off, unreadable) is not asked again until the app
//! restarts (`failed`): its connections stay plain, so a broken server never stops sign-in.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

/// Bytes read from the server at a time, and the room made for compressed output.
const CHUNK: usize = 16 * 1024;
/// As much of a line coming in as is kept, while an answer may come: its tag and status.
const ANSWER_MAX: usize = 32;
/// The environment variable that turns compression off, set to `off`.
const SWITCH: &str = "NIMBRA_IMAP_COMPRESS";

/// The hosts whose answer to `COMPRESS DEFLATE` failed in this run (`failed`).
static FAILED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// Whether `COMPRESS DEFLATE` may be asked of `host`: unless `NIMBRA_IMAP_COMPRESS` is
/// `off`, or its answer failed before (`failed`).
pub(crate) fn wanted(host: &str) -> bool {
    let failed = FAILED.lock().unwrap().contains(&host.to_ascii_lowercase());
    wanted_by(std::env::var_os(SWITCH).as_deref(), failed)
}

/// `host`'s answer to `COMPRESS DEFLATE` failed: its next connections stay plain, until the
/// app restarts.
pub(crate) fn failed(host: &str) {
    FAILED.lock().unwrap().insert(host.to_ascii_lowercase());
}

/// `wanted`, for the variable's value (`None` when it is not set) and whether the host's
/// answer failed before.
fn wanted_by(setting: Option<&OsStr>, failed: bool) -> bool {
    !failed && setting.is_none_or(|setting| setting != "off")
}

/// Tells a `Wire` that `COMPRESS DEFLATE` goes out next, so it listens for the answer, and
/// is told by it how much has come.
#[derive(Clone, Default)]
pub(crate) struct Ask {
    armed: Arc<AtomicBool>,
    read: Arc<AtomicU64>,
}

impl Ask {
    /// Right before `COMPRESS DEFLATE` is sent.
    pub(crate) fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// The bytes the server's answers came to so far, as they are once inflated: those of an
    /// answer cut off as well.
    pub(crate) fn read(&self) -> u64 {
        self.read.load(Ordering::Relaxed)
    }

    /// Whether it was armed, disarming it.
    fn take(&self) -> bool {
        self.armed.swap(false, Ordering::SeqCst)
    }
}

/// A stream that compresses once the server agreed to `COMPRESS DEFLATE`.
pub(crate) struct Wire<S> {
    inner: S,
    /// Read from `inner` and not handed out yet (`held[taken..]`): compressed once `zlib`
    /// is on.
    held: Vec<u8>,
    taken: usize,
    /// Armed by `signed_in` before it asks.
    ask: Ask,
    /// Listening for the answer to `COMPRESS DEFLATE`: the start of the line coming in.
    listening: Option<Vec<u8>>,
    zlib: Option<Box<Zlib>>,
}

impl<S: Read + Write> Wire<S> {
    pub(crate) fn new(inner: S) -> Self {
        Self {
            inner,
            held: Vec::new(),
            taken: 0,
            ask: Ask::default(),
            listening: None,
            zlib: None,
        }
    }

    /// What arms this stream, kept by the connection for when it asks.
    pub(crate) fn ask(&self) -> Ask {
        self.ask.clone()
    }

    /// Reads more from the server onto `held`; false at its end.
    fn fill(&mut self) -> io::Result<bool> {
        if self.taken == self.held.len() {
            self.held.clear();
            self.taken = 0;
        }
        let start = self.held.len();
        self.held.resize(start + CHUNK, 0);
        let read = self.inner.read(&mut self.held[start..]);
        self.held.truncate(start + *read.as_ref().unwrap_or(&0));
        Ok(read? > 0)
    }

    /// A piece of the answer handed out while listening (never past a line's end): the
    /// first tagged line is the answer, and ends the wait; an OK turns compression on for
    /// what follows.
    fn heard(&mut self, bytes: &[u8]) {
        let Some(line) = &mut self.listening else {
            return;
        };
        let ended = bytes.last() == Some(&b'\n');
        let text = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        let room = ANSWER_MAX.saturating_sub(line.len());
        line.extend_from_slice(&text[..text.len().min(room)]);
        if !ended {
            return;
        }
        // An untagged line (`* CAPABILITY`...) before the answer.
        if line.is_empty() || line.starts_with(b"*") || line.starts_with(b"+") {
            line.clear();
            return;
        }
        let status = line
            .iter()
            .position(|&b| b == b' ')
            .map_or(&b""[..], |at| &line[at + 1..]);
        let ok = status
            .get(..2)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"OK"))
            && matches!(status.get(2), None | Some(b' ' | b'\r'));
        self.listening = None;
        if ok {
            self.zlib = Some(Box::new(Zlib::new()));
        }
    }

    fn inflate(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            // Asked even with nothing held: what was taken in may still have more to give.
            let Some(zlib) = self.zlib.as_mut() else {
                return Ok(0);
            };
            let (was_in, was_out) = (zlib.inflate.total_in(), zlib.inflate.total_out());
            let status = zlib
                .inflate
                .decompress(&self.held[self.taken..], buf, FlushDecompress::None)
                .map_err(io::Error::other)?;
            self.taken += (zlib.inflate.total_in() - was_in) as usize;
            let made = (zlib.inflate.total_out() - was_out) as usize;
            if made > 0 || status == Status::StreamEnd {
                return Ok(made);
            }
            // All of it taken in and nothing out yet: the rest is on its way.
            if !self.fill()? {
                return Ok(0);
            }
        }
    }
}

impl<S: Read + Write> Read for Wire<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.give(buf)?;
        self.ask.read.fetch_add(read as u64, Ordering::Relaxed);
        Ok(read)
    }
}

impl<S: Read + Write> Wire<S> {
    fn give(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.zlib.is_some() {
            return self.inflate(buf);
        }
        if self.listening.is_none() && self.ask.take() {
            self.listening = Some(Vec::new());
        }
        if self.taken == self.held.len() {
            if self.listening.is_none() {
                return self.inner.read(buf);
            }
            if !self.fill()? {
                return Ok(0);
            }
        }
        let held = &self.held[self.taken..];
        // While the answer may come, no further than the end of a line: what follows an
        // OK stays here, to be inflated.
        let end = match self.listening {
            Some(_) => held
                .iter()
                .position(|&b| b == b'\n')
                .map_or(held.len(), |at| at + 1),
            None => held.len(),
        };
        let n = end.min(buf.len());
        buf[..n].copy_from_slice(&held[..n]);
        self.taken += n;
        self.heard(&buf[..n]);
        Ok(n)
    }
}

impl<S: Read + Write> Write for Wire<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(zlib) = &mut self.zlib {
            zlib.deflate(buf, FlushCompress::None)?;
            return Ok(buf.len());
        }
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(zlib) = &mut self.zlib {
            // A command goes out whole: the server inflates all of it now.
            zlib.deflate(&[], FlushCompress::Sync)?;
            self.inner.write_all(&zlib.output)?;
            zlib.output.clear();
        }
        self.inner.flush()
    }
}

/// Both ways' DEFLATE streams, raw (no zlib header), as RFC 4978 says.
struct Zlib {
    inflate: Decompress,
    deflate: Compress,
    /// Compressed and not sent yet.
    output: Vec<u8>,
}

impl Zlib {
    fn new() -> Self {
        Self {
            inflate: Decompress::new(false),
            deflate: Compress::new(Compression::default(), false),
            output: Vec::new(),
        }
    }

    fn deflate(&mut self, mut input: &[u8], flush: FlushCompress) -> io::Result<()> {
        loop {
            self.output.reserve(CHUNK);
            let was_in = self.deflate.total_in();
            self.deflate
                .compress_vec(input, &mut self.output, flush)
                .map_err(io::Error::other)?;
            input = &input[(self.deflate.total_in() - was_in) as usize..];
            // Room left over: all of it was taken, and flushed as asked.
            if input.is_empty() && self.output.len() < self.output.capacity() {
                return Ok(());
            }
        }
    }
}

/// `text` as a server sends it after its OK: raw DEFLATE, flushed to a byte boundary.
#[cfg(test)]
pub(crate) fn deflated(text: &[u8]) -> Vec<u8> {
    let mut zlib = Zlib::new();
    zlib.deflate(text, FlushCompress::Sync).unwrap();
    zlib.output
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that answers `answers`, at most `piece` bytes a read, and keeps what it is
    /// sent.
    struct Server {
        answers: io::Cursor<Vec<u8>>,
        piece: usize,
        sent: Vec<u8>,
    }

    impl Read for Server {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.piece);
            self.answers.read(&mut buf[..n])
        }
    }

    impl Write for Server {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.sent.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn wire(answers: Vec<u8>) -> Wire<Server> {
        Wire::new(Server {
            answers: io::Cursor::new(answers),
            piece: usize::MAX,
            sent: Vec::new(),
        })
    }

    /// `COMPRESS DEFLATE` sent on `wire`, armed first as `signed_in` does.
    fn ask(wire: &mut Wire<Server>) {
        wire.ask().arm();
        wire.write_all(b"a7 COMPRESS DEFLATE\r\n").unwrap();
        wire.flush().unwrap();
    }

    fn inflated(bytes: &[u8]) -> Vec<u8> {
        let mut inflate = Decompress::new(false);
        let mut out = Vec::new();
        loop {
            out.reserve(64 * 1024);
            let taken = inflate.total_in() as usize;
            inflate
                .decompress_vec(&bytes[taken..], &mut out, FlushDecompress::Sync)
                .unwrap();
            if inflate.total_in() as usize == bytes.len() && out.len() < out.capacity() {
                return out;
            }
        }
    }

    fn read(wire: &mut Wire<Server>) -> Vec<u8> {
        let mut buf = vec![0; 4096];
        let n = wire.read(&mut buf).unwrap();
        buf.truncate(n);
        buf
    }

    /// Everything `wire` hands out until the server's end, `piece` bytes at a time at most.
    fn read_all(wire: &mut Wire<Server>, piece: usize) -> Vec<u8> {
        let mut got = Vec::new();
        let mut buf = vec![0; piece];
        loop {
            let n = wire.read(&mut buf).unwrap();
            if n == 0 {
                return got;
            }
            got.extend_from_slice(&buf[..n]);
        }
    }

    /// About 100 KiB of mail-like lines, each a little different.
    fn large() -> Vec<u8> {
        let mut text = Vec::new();
        let mut uid = 0;
        while text.len() < 100 * 1024 {
            uid += 1;
            let size = uid * 7;
            let line = format!("* {uid} FETCH (UID {uid} FLAGS (\\Seen) RFC822.SIZE {size})\r\n");
            text.extend_from_slice(line.as_bytes());
        }
        text
    }

    #[test]
    fn after_an_ok_both_ways_are_compressed() {
        let mut answers = b"* OK [CAPABILITY IMAP4rev1] hi\r\na7 OK DEFLATE active\r\n".to_vec();
        answers.extend(deflated(b"* 3 EXISTS\r\na8 OK done\r\n"));
        let mut wire = wire(answers);
        ask(&mut wire);
        // One line at a time while the answer may come: the compressed bytes stay behind.
        assert_eq!(read(&mut wire), b"* OK [CAPABILITY IMAP4rev1] hi\r\n");
        assert_eq!(read(&mut wire), b"a7 OK DEFLATE active\r\n");
        assert_eq!(read(&mut wire), b"* 3 EXISTS\r\na8 OK done\r\n");

        wire.write_all(b"a8 NOOP\r\n").unwrap();
        wire.flush().unwrap();
        let sent = &wire.inner.sent;
        let (plain, compressed) = sent.split_at(b"a7 COMPRESS DEFLATE\r\n".len());
        assert_eq!(plain, b"a7 COMPRESS DEFLATE\r\n");
        assert_eq!(inflated(compressed), b"a8 NOOP\r\n");
    }

    #[test]
    fn a_refusal_keeps_the_connection_plain() {
        // A later OK is another command's: the stream stopped listening at the NO.
        let mut wire = wire(b"a7 NO not now\r\n* 1 EXISTS\r\na8 OK done\r\n".to_vec());
        ask(&mut wire);
        assert_eq!(read(&mut wire), b"a7 NO not now\r\n");
        assert!(wire.listening.is_none());
        assert_eq!(read_all(&mut wire, 4096), b"* 1 EXISTS\r\na8 OK done\r\n");
        assert!(wire.zlib.is_none());
        wire.write_all(b"a8 NOOP\r\n").unwrap();
        wire.flush().unwrap();
        assert!(wire.inner.sent.ends_with(b"a8 NOOP\r\n"));
    }

    #[test]
    fn a_message_saying_compress_does_not_turn_it_on() {
        // A draft or a Sent copy with such a line goes out as an APPEND literal, and an OK
        // with that tag comes after (here inside a FETCH literal): the stream was never
        // armed, so both stay plain.
        let answers = b"+ go ahead\r\na4 OK APPEND done\r\n\
            * 1 FETCH (BODY[] {10}\r\na5 OK hi\r\n)\r\na5 OK done\r\n* 2 EXISTS\r\n";
        let mut wire = wire(answers.to_vec());
        wire.write_all(b"a4 APPEND Drafts {25}\r\n").unwrap();
        wire.write_all(b"Hi\r\na5 COMPRESS DEFLATE\r\n").unwrap();
        wire.flush().unwrap();
        assert_eq!(read_all(&mut wire, 4096), answers);
        assert!(wire.listening.is_none());
        assert!(wire.zlib.is_none());
        wire.write_all(b"a6 NOOP\r\n").unwrap();
        wire.flush().unwrap();
        assert!(
            wire.inner
                .sent
                .ends_with(b"a5 COMPRESS DEFLATE\r\na6 NOOP\r\n")
        );
    }

    #[test]
    fn an_answer_read_in_small_pieces_still_turns_it_on() {
        let mut answers = b"a7 OK DEFLATE active\r\n".to_vec();
        answers.extend(deflated(b"* 2 EXISTS\r\n"));
        let mut wire = wire(answers);
        ask(&mut wire);
        let mut got = Vec::new();
        let mut piece = [0; 3];
        while got.len() < b"a7 OK DEFLATE active\r\n* 2 EXISTS\r\n".len() {
            let n = wire.read(&mut piece).unwrap();
            assert!(n > 0);
            got.extend_from_slice(&piece[..n]);
        }
        assert_eq!(got, b"a7 OK DEFLATE active\r\n* 2 EXISTS\r\n");
    }

    #[test]
    fn a_large_answer_inflates_in_small_pieces() {
        let text = large();
        let mut answers = b"a7 OK DEFLATE active\r\n".to_vec();
        answers.extend(deflated(&text));
        let mut wire = wire(answers);
        // 1 KiB at a time from the server, 100 bytes at a time to the library.
        wire.inner.piece = 1024;
        ask(&mut wire);
        assert_eq!(read(&mut wire), b"a7 OK DEFLATE active\r\n");
        assert_eq!(read_all(&mut wire, 100), text);
    }

    #[test]
    fn a_large_command_goes_out_compressed() {
        let text = large();
        let mut wire = wire(b"a7 OK DEFLATE active\r\n".to_vec());
        ask(&mut wire);
        assert_eq!(read(&mut wire), b"a7 OK DEFLATE active\r\n");
        wire.write_all(&text).unwrap();
        wire.flush().unwrap();
        let sent = &wire.inner.sent;
        let (plain, compressed) = sent.split_at(b"a7 COMPRESS DEFLATE\r\n".len());
        assert_eq!(plain, b"a7 COMPRESS DEFLATE\r\n");
        assert!(compressed.len() < text.len());
        assert_eq!(inflated(compressed), text);
    }

    #[test]
    fn off_in_the_environment_turns_it_off() {
        assert!(wanted_by(None, false));
        assert!(wanted_by(Some(OsStr::new("on")), false));
        assert!(wanted_by(Some(OsStr::new("")), false));
        assert!(!wanted_by(Some(OsStr::new("off")), false));
    }

    #[test]
    fn a_host_that_failed_is_not_asked_again() {
        assert!(!wanted_by(None, true));
        assert!(!wanted_by(Some(OsStr::new("on")), true));
        assert!(!wanted_by(Some(OsStr::new("off")), true));
        // Its own name only, in any case.
        failed("Compress-Failed.example.com");
        assert!(!wanted("compress-failed.example.com"));
        let unset = wanted_by(std::env::var_os(SWITCH).as_deref(), false);
        assert_eq!(wanted("compress-fine.example.com"), unset);
    }
}
