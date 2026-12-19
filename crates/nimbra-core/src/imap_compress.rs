//! COMPRESS=DEFLATE (RFC 4978) on an IMAP connection: once the server says OK to
//! `COMPRESS DEFLATE`, both ways are raw DEFLATE. Mail is text that packs well (headers,
//! HTML, base64), so a sync moves a fraction of the bytes.
//!
//! The imap crate keeps its stream inside the session, out of reach, so the stream turns
//! compression on by itself: it sees the command go out, and while the answer may come it
//! hands out no more than one line at a time. What the server sends after the OK is
//! compressed, and so never reaches the library's buffer as if it were plain.

use std::io::{self, Read, Write};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

/// Bytes read from the server at a time, and the room made for compressed output.
const CHUNK: usize = 16 * 1024;
/// The command, after its tag.
const COMMAND: &[u8] = b" COMPRESS DEFLATE\r";
/// Longer tags are not the imap crate's (`a1`, `a2`...).
const TAG_MAX: usize = 16;
/// As much of a line coming in as is kept, while an answer may come: its tag and status.
const ANSWER_MAX: usize = 32;

/// A stream that compresses once the server agreed to `COMPRESS DEFLATE`.
pub(crate) struct Wire<S> {
    inner: S,
    /// Read from `inner` and not handed out yet (`held[taken..]`): compressed once `zlib`
    /// is on.
    held: Vec<u8>,
    taken: usize,
    outgoing: Outgoing,
    /// The tag of a `COMPRESS DEFLATE` sent and not answered yet, and the start of the line
    /// coming in meanwhile.
    asked: Option<(Vec<u8>, Vec<u8>)>,
    zlib: Option<Box<Zlib>>,
}

impl<S: Read + Write> Wire<S> {
    pub(crate) fn new(inner: S) -> Self {
        Self {
            inner,
            held: Vec::new(),
            taken: 0,
            outgoing: Outgoing::default(),
            asked: None,
            zlib: None,
        }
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

    /// A piece of the answer handed out while `COMPRESS DEFLATE` is asked (never past a
    /// line's end): its own tag's line ends the wait, and an OK turns compression on for
    /// what follows.
    fn heard(&mut self, bytes: &[u8]) {
        let Some((tag, line)) = &mut self.asked else {
            return;
        };
        let ended = bytes.last() == Some(&b'\n');
        let text = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        let room = ANSWER_MAX.saturating_sub(line.len());
        line.extend_from_slice(&text[..text.len().min(room)]);
        if !ended {
            return;
        }
        let answer = line
            .strip_prefix(tag.as_slice())
            .and_then(|rest| rest.strip_prefix(b" "));
        match answer {
            // An untagged line (`* CAPABILITY`...) before the answer.
            None => line.clear(),
            Some(status) => {
                let ok = status
                    .get(..2)
                    .is_some_and(|s| s.eq_ignore_ascii_case(b"OK"))
                    && matches!(status.get(2), None | Some(b' ' | b'\r'));
                self.asked = None;
                if ok {
                    self.zlib = Some(Box::new(Zlib::new()));
                }
            }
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
        if buf.is_empty() {
            return Ok(0);
        }
        if self.zlib.is_some() {
            return self.inflate(buf);
        }
        if self.taken == self.held.len() {
            if self.asked.is_none() {
                return self.inner.read(buf);
            }
            if !self.fill()? {
                return Ok(0);
            }
        }
        let held = &self.held[self.taken..];
        // While the answer may come, no further than the end of a line: what follows an
        // OK stays here, to be inflated.
        let end = match self.asked {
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
        let n = self.inner.write(buf)?;
        for &byte in &buf[..n] {
            if let Some(tag) = self.outgoing.next(byte) {
                self.asked = Some((tag, Vec::new()));
            }
        }
        Ok(n)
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

/// The line going out, as far as it may be `<tag> COMPRESS DEFLATE`: its tag and how much
/// of the command matched, and nothing more of it, so a sign-in's secret is never copied.
#[derive(Default)]
struct Outgoing {
    tag: Vec<u8>,
    matched: usize,
    other: bool,
}

impl Outgoing {
    /// Takes the next byte going out: the tag, when it ends a `COMPRESS DEFLATE`.
    fn next(&mut self, byte: u8) -> Option<Vec<u8>> {
        if byte == b'\n' {
            let done = std::mem::take(self);
            return (!done.other && !done.tag.is_empty() && done.matched == COMMAND.len())
                .then_some(done.tag);
        }
        if self.other {
            return None;
        }
        if self.matched == 0 && byte != b' ' {
            if self.tag.len() == TAG_MAX {
                self.other = true;
                self.tag.clear();
            } else {
                self.tag.push(byte);
            }
        } else if COMMAND
            .get(self.matched)
            .is_some_and(|c| c.eq_ignore_ascii_case(&byte))
        {
            self.matched += 1;
        } else {
            self.other = true;
            self.tag.clear();
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that answers `answers` and keeps what it is sent.
    struct Server {
        answers: io::Cursor<Vec<u8>>,
        sent: Vec<u8>,
    }

    impl Read for Server {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.answers.read(buf)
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
            sent: Vec::new(),
        })
    }

    fn inflated(bytes: &[u8]) -> Vec<u8> {
        let mut out = vec![0; 4096];
        let mut inflate = Decompress::new(false);
        inflate
            .decompress(bytes, &mut out, FlushDecompress::Sync)
            .unwrap();
        out.truncate(inflate.total_out() as usize);
        out
    }

    fn read(wire: &mut Wire<Server>) -> Vec<u8> {
        let mut buf = vec![0; 4096];
        let n = wire.read(&mut buf).unwrap();
        buf.truncate(n);
        buf
    }

    #[test]
    fn after_an_ok_both_ways_are_compressed() {
        let mut answers = b"* OK [CAPABILITY IMAP4rev1] hi\r\na7 OK DEFLATE active\r\n".to_vec();
        answers.extend(deflated(b"* 3 EXISTS\r\na8 OK done\r\n"));
        let mut wire = wire(answers);
        wire.write_all(b"a7 COMPRESS DEFLATE\r\n").unwrap();
        wire.flush().unwrap();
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
        let mut wire = wire(b"a7 NO not now\r\n* 1 EXISTS\r\n".to_vec());
        wire.write_all(b"a7 COMPRESS DEFLATE\r\n").unwrap();
        wire.flush().unwrap();
        assert_eq!(read(&mut wire), b"a7 NO not now\r\n");
        assert_eq!(read(&mut wire), b"* 1 EXISTS\r\n");
        wire.write_all(b"a8 NOOP\r\n").unwrap();
        wire.flush().unwrap();
        assert!(wire.inner.sent.ends_with(b"a8 NOOP\r\n"));
    }

    #[test]
    fn an_answer_read_in_small_pieces_still_turns_it_on() {
        let mut answers = b"a7 OK DEFLATE active\r\n".to_vec();
        answers.extend(deflated(b"* 2 EXISTS\r\n"));
        let mut wire = wire(answers);
        wire.write_all(b"a7 COMPRESS DEFLATE\r\n").unwrap();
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
    fn only_the_compress_command_is_watched_for() {
        let mut outgoing = Outgoing::default();
        let mut tags = Vec::new();
        for line in [
            &b"a1 LOGIN ana secret-password\r\n"[..],
            b"a2 COMPRESS DEFLATE\r\n",
            b"a3 compress deflate\r\n",
            b"a4 COMPRESS DEFLATED\r\n",
            b" COMPRESS DEFLATE\r\n",
        ] {
            for &byte in line {
                if let Some(tag) = outgoing.next(byte) {
                    tags.push(tag);
                }
                // Never more of a line than its tag.
                assert!(outgoing.tag.len() <= 2);
            }
        }
        assert_eq!(tags, [b"a2".to_vec(), b"a3".to_vec()]);
    }
}
