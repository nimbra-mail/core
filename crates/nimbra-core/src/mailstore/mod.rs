//! The local mail store: every thread Nimbra has listed or opened, kept on the device in an
//! encrypted database, so lists scroll from the disk and work offline, and the server is
//! asked only for what is new or not kept yet. See `docs/local-store.md`.
//!
//! - One SQLite database per account (SQLCipher: AES-256, CommonCrypto on Apple), in a
//!   folder inside the account's record store (`store.rs`), keyed from that store's key:
//!   signing out (`store::wipe`) removes both.
//! - One writer thread per database runs every write, in one transaction each (label
//!   changes waiting one behind the other share one), in the order handed over; reads use
//!   a few connections of their own (WAL) and wait for the writes handed over before them.
//!   The background fill's own writes go in a lane behind all others (`lanes`), which
//!   neither reads nor other writes wait for, and the file is made smaller after both.
//!   Everything here blocks: never on the main thread, except `write_soon`, `clear_soon`
//!   and the others in `_soon`, which return at once.
//! - `page` lists a mailbox from the store first and from the server only past what the
//!   store has of it; `sync` applies the change feed to every mailbox kept; `Backfill`
//!   fills older mail in the background.
//!
//! Security: everything (rows, bodies, HTML, the search index, page tokens) is inside the
//! encrypted file. Queries are parameterized. Nothing here logs mail content, addresses,
//! ids or keys.

mod answers;
mod backfill;
mod files;
mod filling;
mod import;
mod lanes;
mod lists;
mod near;
mod network;
mod overlap;
mod packed;

use std::cell::Cell;
use std::collections::HashMap;
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::listing::{self, Earlier, Header, Row};
use crate::mail::{self, Summary, View};
use crate::query::{Query, Term, What};
use crate::rich::Block;
use crate::store::{DbKey, Store};

use filling::Read;
use lanes::{Lane, Lanes, Next};

pub use backfill::{
    Backfill, Pace, Progress, Stalled, Step, Window, backfill_step, progress as backfill_progress,
};
pub use files::{FileFilter, FileFrom, FileSender, KeptFile};
pub use lists::Subscription;
pub use network::{
    Page, Synced, attachment_flags, initial_page, messages_page, page, recheck, relist_kept, sync,
};

/// The schema's version, in `PRAGMA user_version`: 2 added `threads.authenticity`
/// (`migrate`).
const SCHEMA: i32 = 2;
/// Read connections kept open.
const READERS: usize = 4;
/// How long the database goes unused before its connections let go of the pages they keep
/// in memory (read again from the file when next needed).
const QUIET: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// How long a read waits for the writes handed over before it.
const READ_WAIT: Duration = Duration::from_secs(10);
/// And a search, asked at each key while mail is being kept: it finds what is there.
const SEARCH_WAIT: Duration = Duration::from_millis(150);

/// How often a write waiting its turn looks whether its caller was given up on (`write`).
const GIVE_UP_EVERY: Duration = Duration::from_millis(250);
/// A write's turn (`write`): waiting, begun on the writer, or taken back by its caller.
const WAITING: u8 = 0;
const BEGUN: u8 = 1;
const TAKEN_BACK: u8 = 2;
/// The prepared statements the writer keeps: listing and keeping threads run about 30
/// between them, and rusqlite's own 16 had each push out the next.
const WRITER_STATEMENTS: usize = 48;
/// The writer's page cache, as `PRAGMA cache_size` has it: SQLite's own, 2,000 KB.
const WRITER_CACHE: i64 = -2_000;
/// How many pages of write-ahead log are folded into the file at once
/// (`PRAGMA wal_autocheckpoint`): SQLite's own.
const CHECKPOINT_PAGES: i64 = 1_000;
/// How many pieces of the search index are merged at a time (FTS5's `automerge`): its own.
/// Kept in the file, so one made with another is set to this when opened.
const SEARCH_AUTOMERGE: i64 = 4;
/// How many bytes of new words the search index gathers in memory before it writes them as
/// one piece (FTS5's `hashsize`, 1 MB of its own): with fewer pieces there is less to merge,
/// and a search has fewer to look in. Kept in the file, as `SEARCH_AUTOMERGE` is.
const SEARCH_HASH: i64 = 4 << 20;
/// How many of a hundred entries of a piece of the search index are replaced or gone before
/// it is written again without them (FTS5's `deletemerge`, 10 of its own). A first fill
/// replaces every entry listing made, so a large mailbox's were written again at each tenth.
/// Kept in the file, as `SEARCH_AUTOMERGE` is.
const SEARCH_DELETE_MERGE: i64 = 50;
/// The folder inside the record store, and the database in it.
const FOLDER: &str = "mail";
const FILE: &str = "mail.db";
/// The most words of a search.
const SEARCH_WORDS: usize = 16;

/// Each database open in this process, by path: an account opened twice shares one.
/// (Entries of databases gone are dropped when another is opened.)
static OPEN: LazyLock<Mutex<HashMap<PathBuf, Weak<MailStore>>>> = LazyLock::new(Default::default);

thread_local! {
    static ON_WRITER: Cell<bool> = const { Cell::new(false) };
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type Work = Box<dyn FnOnce(&mut Connection) + Send>;

/// A write in the queue.
enum Job {
    /// One that runs alone, in a transaction of its own (`in_transaction`).
    Alone(Work),
    /// A change to a thread's labels, which shares its transaction with those right behind
    /// it (`relabel_together`).
    Relabel(Relabel),
}

/// A write in the queue, with where in the code it was handed over.
type Queued = (Job, &'static Location<'static>);

/// What `MailStore::relabel_soon` was asked.
struct Relabel {
    id: String,
    add: Vec<String>,
    remove: Vec<String>,
}

/// The most label changes one transaction takes (`waiting_with`): most of what sharing one
/// saves, and still a short wait for the reads and writes behind it.
const RELABELS_TOGETHER: usize = 50;

/// A write that takes this long is said in the log, with where it was handed over.
const SLOW_WRITE: Duration = Duration::from_secs(3);

/// Where in this crate's code a write was handed over, for the log: the file and line,
/// never anything of the mail.
fn handed_from(from: &Location) -> String {
    let file = from
        .file()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(from.file());
    format!("{file}:{}", from.line())
}

/// The write running now: where in the code it was handed over, and since when.
type Running = Mutex<Option<(&'static Location<'static>, Instant)>>;

/// What an account's mail database keeps (`MailStore::kept`): for Settings to show beside
/// its size on disk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeptMail {
    /// Conversations kept.
    pub threads: u64,
    /// The messages in them, as the server counts them.
    pub messages: u64,
    /// The oldest kept conversation's time, in milliseconds since the epoch; `None` when
    /// nothing is kept.
    pub oldest_ms: Option<i64>,
}

/// A write handed over whose answer is waited for (`MailStore::ask`). Dropped, the write is
/// still made.
struct Asked<R> {
    answered: mpsc::Receiver<Result<R>>,
    /// `WAITING`, `BEGUN` or `TAKEN_BACK`. Taken back while it waits its turn once the
    /// caller is given up on for good (`quota::unless`: a check nobody waits for any more),
    /// so a jammed writer is not also kept busy with work nobody wants. Once begun it is
    /// waited for: nothing is half done, and nothing written after the caller was told it
    /// was not.
    turn: Arc<AtomicU8>,
}

impl<R> Asked<R> {
    /// The write's answer, once it is made. Blocking.
    fn wait(self) -> Result<R> {
        loop {
            match self.answered.recv_timeout(GIVE_UP_EVERY) {
                Ok(answer) => return answer,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(anyhow!("the mail database is closed"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if crate::quota::stopped()
                        && self
                            .turn
                            .compare_exchange(
                                WAITING,
                                TAKEN_BACK,
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            )
                            .is_ok()
                    {
                        return Err(crate::quota::Held.into());
                    }
                }
            }
        }
    }
}

/// One account's mail database.
pub struct MailStore {
    path: PathBuf,
    key: DbKey,
    lanes: Arc<Lanes<Queued>>,
    running: Arc<Running>,
    /// The writer thread, joined on `close` and on drop: its connection closes before
    /// they return, never while the process exits (SQLCipher frees its memory at exit).
    writer: Mutex<Option<std::thread::JoinHandle<()>>>,
    readers: Arc<Mutex<Vec<Connection>>>,
    /// Read or written since the connections last let go of their pages (`QUIET`).
    used: Arc<AtomicBool>,
    /// The search index's words, once a search looked among them (`near`).
    words: Arc<near::KeptWords>,
    closed: AtomicBool,
    /// The account's record store, where the apps keep its labels (`listing::META`):
    /// whether a label is a shared mailbox's folder. `None` for a database of its own.
    records: Option<Store>,
}

impl Drop for MailStore {
    fn drop(&mut self) {
        self.stop_writer();
    }
}

impl std::fmt::Debug for MailStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MailStore")
    }
}

impl MailStore {
    /// The mail database of the account whose record store this is, opened (and made, and
    /// filled from the old mailbox records, on first use) or the one already open.
    /// Blocking (disk).
    pub fn for_store(store: &Store) -> Result<Arc<Self>> {
        let path = store.dir().join(FOLDER).join(FILE);
        let mut open = locked(&OPEN);
        if let Some(db) = open.get(&path).and_then(Weak::upgrade)
            && !db.closed.load(Ordering::SeqCst)
        {
            return Ok(db);
        }
        let mut db = Self::open_at(&path, store.db_key().clone())?;
        db.records = Some(store.reader());
        let db = Arc::new(db);
        open.retain(|_, db| db.strong_count() > 0);
        open.insert(path.clone(), Arc::downgrade(&db));
        // Under the lock, so that a second open of the account waits for it.
        let imported = import::once(store, &db);
        if imported.is_err() {
            open.remove(&path);
        }
        drop(open);
        imported?;
        Ok(db)
    }

    /// Opens (or makes) the database at `path`. One that is not this key's, or is damaged
    /// (`unreadable`), is removed and made afresh: it only ever holds what the server has.
    /// Any other error (busy, locked, out of space, no access) may pass, so the files stay
    /// for the next try and the error goes to the caller.
    fn open_at(path: &Path, key: DbKey) -> Result<Self> {
        let folder = path.parent().context("the mail database has no folder")?;
        std::fs::create_dir_all(folder).context("creating the mail database folder")?;
        restrict(folder, 0o700);
        let mut connection = match connect(path, &key, true) {
            Ok(connection) => connection,
            Err(error) if unreadable(&error) => {
                remove_files(path);
                connect(path, &key, true)?
            }
            Err(error) => return Err(error),
        };
        migrate(&mut connection)?;
        index_quotes(&mut connection)?;
        refetch_html_cut_by_old_limits(&mut connection)?;
        refetch_smime(&mut connection)?;
        refetch_openpgp_misread(&mut connection)?;
        refetch_signed_sender(&mut connection)?;
        refetch_mislabelled_pictures(&mut connection)?;
        tidy(&mut connection)?;
        set_search(&connection, "automerge", 4, SEARCH_AUTOMERGE)?;
        set_search(&connection, "hashsize", 1 << 20, SEARCH_HASH)?;
        set_search(&connection, "deletemerge", 10, SEARCH_DELETE_MERGE)?;
        for file in files_of(path) {
            restrict(&file, 0o600);
        }
        let lanes = Arc::new(Lanes::new());
        let running: Arc<Running> = Arc::default();
        let (jobs, now) = (lanes.clone(), running.clone());
        let readers: Arc<Mutex<Vec<Connection>>> = Arc::default();
        let used = Arc::new(AtomicBool::new(false));
        let (idle_readers, idle) = (readers.clone(), used.clone());
        let words: Arc<near::KeptWords> = Arc::default();
        let idle_words = words.clone();
        let writer = std::thread::Builder::new()
            .name("nimbra-mail-db".into())
            .spawn(move || {
                ON_WRITER.set(true);
                let mut connection = connection;
                loop {
                    match jobs.next(QUIET) {
                        Next::Job(lane, (job, from)) => {
                            idle.store(true, Ordering::SeqCst);
                            let started = Instant::now();
                            *locked(&now) = Some((from, started));
                            let writes = match job {
                                Job::Alone(work) => {
                                    // A write that panics must not take the ones after it
                                    // down too.
                                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                        || work(&mut connection),
                                    ));
                                    1
                                }
                                Job::Relabel(first) => {
                                    let relabels = waiting_with(first, &jobs);
                                    relabel_together(&mut connection, &relabels);
                                    relabels.len()
                                }
                            };
                            *locked(&now) = None;
                            let took = started.elapsed();
                            if took >= SLOW_WRITE {
                                eprintln!(
                                    "nimbra: a mail database write took {:.1} s ({})",
                                    took.as_secs_f32(),
                                    handed_from(from)
                                );
                            }
                            jobs.finish(lane, writes);
                        }
                        Next::Quiet => {
                            if idle.swap(false, Ordering::SeqCst) {
                                release_memory(&connection, &idle_readers);
                                *locked(&idle_words) = None;
                            }
                        }
                        Next::Closed => break,
                    }
                }
            })
            .context("starting the mail database's writer")?;
        Ok(MailStore {
            path: path.to_path_buf(),
            key,
            lanes,
            running,
            writer: Mutex::new(Some(writer)),
            readers,
            used,
            words,
            closed: AtomicBool::new(false),
            records: None,
        })
    }

    /// A database in a fresh temporary folder, with a key of its own, for tests here and
    /// in the apps.
    #[cfg(any(test, feature = "test-support"))]
    pub fn temp() -> Arc<Self> {
        let dir =
            std::env::temp_dir().join(format!("nimbra-db-test-{}", mail::random_hex(8).unwrap()));
        // One at a time, as `for_store` opens them: SQLite takes itself for ready a moment
        // before SQLCipher is, and of two first opens at once one cannot set its key.
        let _open = locked(&OPEN);
        Arc::new(Self::open_at(&dir.join(FILE), DbKey::from_bytes([3; 32])).unwrap())
    }

    /// Where the database is (tests).
    #[cfg(any(test, feature = "test-support"))]
    pub fn path(&self) -> &Path {
        &self.path
    }

    // ------------------------------------------------------------ the writer and readers

    #[track_caller]
    fn hand_over(&self, work: Work) {
        self.queue(Lane::Main, Job::Alone(work));
    }

    /// Puts a write in the queue. Closed, it is dropped, and nothing waits for it.
    #[track_caller]
    fn queue(&self, lane: Lane, job: Job) {
        let from = Location::caller();
        if !self.closed.load(Ordering::SeqCst) {
            self.lanes.hand_over(lane, (job, from));
        }
    }

    /// Runs `work` in one transaction on the writer, after everything handed over before,
    /// and waits for its answer. Blocking. Not from inside another write.
    #[track_caller]
    pub fn write<R: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction) -> Result<R> + Send + 'static,
    ) -> Result<R> {
        self.ask(Lane::Main, |connection| in_transaction(connection, work))?
            .wait()
    }

    /// Hands `work` to the writer, in `lane`, and returns at once with where its answer
    /// comes. Not from inside another write.
    #[track_caller]
    fn ask<R: Send + 'static>(
        &self,
        lane: Lane,
        work: impl FnOnce(&mut Connection) -> Result<R> + Send + 'static,
    ) -> Result<Asked<R>> {
        if ON_WRITER.get() {
            bail!("a mail database write inside another");
        }
        let (answer, answered) = mpsc::channel();
        let turn = Arc::new(AtomicU8::new(WAITING));
        let taken = turn.clone();
        let work: Work = Box::new(move |connection| {
            if taken
                .compare_exchange(WAITING, BEGUN, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                answer.send(work(connection)).ok();
            }
        });
        self.queue(lane, Job::Alone(work));
        Ok(Asked { answered, turn })
    }

    /// Hands `work` to the writer and returns at once. A failure is reported (without its
    /// data) and rolled back.
    #[track_caller]
    pub fn write_soon(&self, work: impl FnOnce(&Transaction) -> Result<()> + Send + 'static) {
        self.hand_over(Box::new(move |connection| {
            if let Err(error) = in_transaction(connection, work) {
                say_failed(&error);
            }
        }));
    }

    /// Runs `look` on a read connection, after the writes handed over before, but the
    /// fill's (`keep_read`). Blocking.
    pub fn read<R>(&self, look: impl FnOnce(&Connection) -> Result<R>) -> Result<R> {
        self.read_after_writes(true, look)
    }

    /// `read` for a search, which hardly waits for the writes (`SEARCH_WAIT`): an account
    /// whose older mail comes in has some going on all along, a few seconds each. Blocking.
    fn read_to_search<R>(&self, look: impl FnOnce(&Connection) -> Result<R>) -> Result<R> {
        if !ON_WRITER.get() {
            let asked = self.lanes.handed(Lane::Main);
            self.lanes.wait_for(Lane::Main, asked, SEARCH_WAIT);
        }
        self.read_after_writes(false, look)
    }

    /// `read`, but `after_writes` false reads what the database has now, without waiting
    /// for the writes handed over before: for a shortcut, which must never wait behind the
    /// fill's writes. Blocking.
    fn read_after_writes<R>(
        &self,
        after_writes: bool,
        look: impl FnOnce(&Connection) -> Result<R>,
    ) -> Result<R> {
        if self.closed.load(Ordering::SeqCst) {
            bail!("the mail database is closed");
        }
        if after_writes && !ON_WRITER.get() {
            let asked = self.lanes.handed(Lane::Main);
            if !self.lanes.wait_for(Lane::Main, asked, READ_WAIT) {
                let waiting = self.lanes.left(Lane::Main);
                let running = match *locked(&self.running) {
                    Some((from, since)) => format!(
                        "a write from {} running for {} s",
                        handed_from(from),
                        since.elapsed().as_secs()
                    ),
                    None => "no write running".into(),
                };
                eprintln!(
                    "nimbra: read the mail database before the writer got to it ({running}, {waiting} writes waiting)"
                );
            }
        }
        let connection = locked(&self.readers).pop();
        let connection = match connection {
            Some(connection) => connection,
            None => connect(&self.path, &self.key, false)?,
        };
        let answer = look(&connection);
        self.used.store(true, Ordering::SeqCst);
        let mut readers = locked(&self.readers);
        if readers.len() < READERS {
            readers.push(connection);
        }
        answer
    }

    /// Waits until every write handed over so far is done, of every lane, or `deadline`
    /// (quitting).
    pub fn flush(&self, deadline: Instant) -> bool {
        // All counted first: what comes while it waits is not waited for.
        let asked = Lane::ALL.map(|lane| (lane, self.lanes.handed(lane)));
        asked.into_iter().all(|(lane, writes)| {
            let patience = deadline.saturating_duration_since(Instant::now());
            self.lanes.wait_for(lane, writes, patience)
        })
    }

    /// Closes it: nothing more is written or read, and it returns once the writes handed
    /// over are done and the connections are closed. Signing out closes it before the
    /// files are removed. Blocking (disk).
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        locked(&self.readers).clear();
        locked(&OPEN).remove(&self.path);
        self.stop_writer();
    }

    /// Ends the writer's queue and waits for the writer to finish it and close its
    /// connection (not from the writer itself, which cannot wait for itself).
    fn stop_writer(&self) {
        self.lanes.close();
        let writer = locked(&self.writer).take();
        if let Some(writer) = writer
            && writer.thread().id() != std::thread::current().id()
        {
            // A write that panicked was caught on the writer, so this only fails if the
            // connection's close did; there is nothing left to do about it here.
            let _ = writer.join();
        }
    }

    /// Forgets every thread kept (Settings › clear kept mail), after the writes handed over
    /// before, and gives the space back: the file is rebuilt at its new size and the
    /// write-ahead log emptied, so a clear frees what it says. The database, its key and its
    /// window stay, and what was put right once stays so (`ONCE`): without its marks, the
    /// next opening would let mail kept since go, to be downloaded again.
    pub fn clear_soon(&self) {
        self.hand_over(Box::new(|connection| {
            let cleared = in_transaction(connection, |tx| {
                let marks: Vec<String> = ONCE.iter().map(|mark| format!("'{mark}'")).collect();
                tx.execute_batch(&format!(
                    "DELETE FROM search; DELETE FROM members; DELETE FROM met; DELETE FROM near_words;
                     DELETE FROM contents;
                     DELETE FROM threads; DELETE FROM mailboxes; DELETE FROM listed;
                     DELETE FROM state
                       WHERE key NOT IN ('imported', 'window', 'fill_bytes', {});",
                    marks.join(", ")
                ))?;
                // Nothing is kept from before the indexes of files and lists.
                files::mark_settled(tx)?;
                lists::mark_settled(tx)?;
                set_value(tx, INBOX_PROOF_READ, &1)?;
                lists::forget_opens(tx)
            });
            if let Err(error) = cleared {
                eprintln!(
                    "nimbra: clearing the mail database failed: {}",
                    error.root_cause()
                );
            }
        }));
        self.compact_soon();
    }

    /// Gives the space of what went back (`compact`), once no other write waits. Reads never
    /// wait for it: only a write handed over while it runs does. Returns at once.
    #[track_caller]
    fn compact_soon(&self) {
        // Outside a transaction, which VACUUM cannot run in. A reader still holding the
        // log only keeps the checkpoint from emptying it this time.
        let work: Work = Box::new(|connection| {
            if let Err(error) = compact(connection) {
                eprintln!("nimbra: compacting the mail database failed: {error}");
            }
        });
        self.queue(Lane::Space, Job::Alone(work));
    }

    /// What the database keeps: its threads, their messages, and the oldest thread's
    /// time. Blocking (disk).
    pub fn kept(&self) -> Result<KeptMail> {
        self.read(|db| {
            let (threads, messages, oldest_ms) = db.query_row(&kept_sql(), [], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            })?;
            Ok(KeptMail {
                threads: threads.max(0) as u64,
                messages: messages.max(0) as u64,
                oldest_ms,
            })
        })
    }

    // ------------------------------------------------------------ state

    /// An account-wide value kept as JSON. Blocking (disk).
    pub fn value<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let key = key.to_string();
        self.read(move |db| get_value(db, &key))
    }

    /// Where the change feed was last read. Blocking (disk).
    pub fn history(&self) -> Result<Option<String>> {
        self.value(HISTORY)
    }

    /// Keeps whether threads have files attached and invitations (`Summary::has_attachments`,
    /// `Summary::has_invite`), as `attachment_flags` found, for those the store keeps; the
    /// others, what was not found, and those kept with their messages (which settle it:
    /// `Content::attached`) are left alone. Blocking (disk).
    pub fn keep_attachment_flags(&self, flags: Vec<(String, mail::Attached)>) -> Result<()> {
        if flags.is_empty() {
            return Ok(());
        }
        self.write(move |tx| {
            let mut statement = tx.prepare_cached(
                "UPDATE threads SET attachments = coalesce(?2, attachments),
                   invite = coalesce(?3, invite)
                 WHERE id = ?1 AND rowid NOT IN (SELECT thread FROM contents)",
            )?;
            for (id, found) in &flags {
                statement.execute(params![id, found.files, found.invite])?;
            }
            Ok(())
        })
    }

    /// Settles whether threads kept with their messages have files attached and an
    /// invitation (`Content::attached`) where the row does not say: those kept before
    /// `put_content` settled it, most on Gmail, whose rows only know it once shown. Up to
    /// `most` a call; how many it settled. Blocking (disk).
    pub(crate) fn settle_attachments(&self, most: usize) -> Result<usize> {
        self.write(move |tx| {
            let unsettled: Vec<(i64, Vec<u8>)> = tx
                .prepare_cached(
                    "SELECT c.thread, c.data FROM contents c JOIN threads t ON t.rowid = c.thread
                     WHERE t.attachments IS NULL OR t.invite IS NULL LIMIT ?1",
                )?
                .query_map([most as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let mut put = tx.prepare_cached(
                "UPDATE threads SET attachments = ?2, invite = ?3 WHERE rowid = ?1",
            )?;
            for (rowid, data) in &unsettled {
                // One that no longer reads shows none, rather than being read again each time.
                let (files, invite) = packed::messages::<Content>(data)
                    .map_or((false, false), |content| content.attached());
                put.execute(params![rowid, files, invite])?;
            }
            Ok(unsettled.len())
        })
    }

    // ------------------------------------------------------------ reading

    /// A page of a kept mailbox from the store alone (never the network): up to `count`
    /// rows older than `cursor` (from the newest without one), and not past what the store
    /// is known to have all of. Empty for a mailbox that is not kept. The rows come without
    /// their messages (`Row::loaded` is false), kept or not: reading those takes far longer
    /// than reading the rows, and `thread_listed` has them once a row is opened. Blocking
    /// (disk).
    pub fn page(
        &self,
        view: View,
        label_id: Option<&str>,
        cursor: Option<&str>,
        count: usize,
    ) -> Result<StoredPage> {
        self.page_of(view, label_id, cursor, count, false)
    }

    /// `page`, of the mailbox's messages listed one by one (`stored_messages_name`) with
    /// `messages`, else of its conversations. Blocking (disk).
    pub fn page_of(
        &self,
        view: View,
        label_id: Option<&str>,
        cursor: Option<&str>,
        count: usize,
        messages: bool,
    ) -> Result<StoredPage> {
        let Some(name) = stored_name_of(view, label_id, messages) else {
            return Ok(StoredPage::default());
        };
        let after = match cursor {
            // Past the window: the server's alone (`page`).
            Some(cursor) if cursor.starts_with(PAST_WINDOW) => {
                return Ok(StoredPage {
                    at_edge: true,
                    ..Default::default()
                });
            }
            Some(cursor) => Some(Cursor::parse(cursor)?),
            None => None,
        };
        let shared = self.shared_label(view, label_id);
        let read =
            |name: String| self.read(move |db| stored_page(db, &name, view, after, count, shared));
        let stored = read(name.clone())?;
        // Only a mailbox that can be adopted takes a write (Trash, Spam, Sent and Drafts
        // are opened often and never are). Its threads are picked on a reader first, so
        // the write holds the writer only to add them: on a busy computer a long write
        // keeps every other one waiting, and the lists with them.
        if after.is_none()
            && stored.rows.is_empty()
            && stored.at_edge
            && in_all_mail(view)
            && !names_recipient(view)
        {
            let picked = self.read(|db| adoption(db, &name, view, label_id, shared))?;
            if let Some(picked) = picked {
                let label = label_id.map(String::from);
                let named = name.clone();
                if self
                    .write(move |tx| adopt(tx, &named, view, label.as_deref(), shared, picked))?
                {
                    return read(name);
                }
            }
        }
        Ok(stored)
    }

    /// Whether a label is a shared mailbox's folder (`mail::Label::shared`), as the
    /// account's labels kept beside the database say; `None` when they do not know it, and
    /// for any other mailbox. Blocking (disk).
    fn shared_label(&self, view: View, label_id: Option<&str>) -> Option<bool> {
        if !matches!(view, View::Label(_)) {
            return None;
        }
        let meta: listing::Meta = self.records.as_ref()?.load(listing::META)?;
        let label = meta
            .labels
            .iter()
            .find(|l| Some(l.id.as_str()) == label_id)?;
        Some(label.shared.is_some())
    }

    /// The kept thread that holds the email with this Message-ID (`links`): its id, a
    /// thread's even when the email was kept as a row of its own (`mail::thread_of_row`),
    /// the newest when several have it. `None` when no kept row or contents name it, or it
    /// is not a Message-ID. Blocking (disk), never the network.
    pub fn find_message(&self, message_id: &str) -> Result<Option<String>> {
        let Some(id) = mail::normal_message_id(message_id) else {
            return Ok(None);
        };
        let found: Option<String> = self.read(move |db| {
            Ok(db
                .prepare_cached(
                    "SELECT t.id FROM message_ids m JOIN threads t ON t.rowid = m.thread
                     WHERE m.message_id = ?1 ORDER BY t.timestamp_ms DESC LIMIT 1",
                )?
                .query_row(params![id], |row| row.get(0))
                .optional()?)
        })?;
        Ok(found.map(|row| mail::thread_of_row(&row).to_string()))
    }

    /// A thread as kept: its row, with its messages when they are kept and still current.
    /// Blocking (disk).
    pub fn thread(&self, thread_id: &str) -> Result<Option<Row>> {
        self.thread_in(thread_id, None)
    }

    /// `thread` of a listed row, showing what that row shows of it: in Trash or Spam only its
    /// messages there (`Row::place`). `None` for a row with no thread. Blocking (disk).
    pub fn thread_listed(&self, row: &Row) -> Result<Option<Row>> {
        let Some(id) = row.id.as_deref() else {
            return Ok(None);
        };
        let view = match row.listed_in {
            Some(mail::Bin::Trash) => View::Trash,
            Some(mail::Bin::Spam) => View::Spam,
            None => View::Inbox,
        };
        self.thread_in(id, Some(view))
    }

    fn thread_in(&self, thread_id: &str, view: Option<View>) -> Result<Option<Row>> {
        let id = thread_id.to_string();
        self.read(move |db| kept_row(db, &id, view))
    }

    /// The kept threads a search surely finds (`Query::matches`), newest first: its words
    /// from the index (in the subject, the people or the text, any case and accents, words
    /// starting so), the rest from each row. `label` is the id of a label (`in:`) by its
    /// name. Nothing when the kept mail cannot answer it (`can_search`), and never a shared
    /// mailbox's (`mail::SHARED`), as no search on the server finds it. Blocking (disk).
    pub fn search(
        &self,
        query: &Query,
        count: usize,
        label: impl Fn(&str) -> Option<String>,
    ) -> Result<Vec<Row>> {
        self.search_rows(query, count, label, false, None)
    }

    /// `search`'s next page: the threads it finds listed after the kept thread `after`
    /// (the last row of the page before), so a long answer is paged from the kept mail too.
    /// Nothing when that thread is no longer kept. Blocking (disk).
    pub fn search_after(
        &self,
        query: &Query,
        count: usize,
        label: impl Fn(&str) -> Option<String>,
        after: &str,
    ) -> Result<Vec<Row>> {
        self.search_rows(query, count, label, false, Some(after))
    }

    /// How many kept threads `search` finds in all. Blocking (disk).
    pub fn search_count(
        &self,
        query: &Query,
        label: impl Fn(&str) -> Option<String>,
    ) -> Result<usize> {
        let Some((matching, rest)) = kept_query(query) else {
            return Ok(0);
        };
        let first = (i64::MAX, i64::MAX);
        let asked = answers::Asked::new(&rest, label);
        let looked = self.read_to_search(|db| {
            let db = db.unchecked_transaction()?;
            let matching = near::widened(&db, &self.words, query, matching)?;
            let found = newest_found(&db, &matching, false, usize::MAX, first)?;
            if rest.is_empty() {
                return Ok(found.len());
            }
            let mut count = 0;
            for rowid in found {
                crate::quota::go_on()?;
                count += usize::from(asked.matches(&db, rowid)?);
            }
            Ok(count)
        });
        self.keep_learned(asked.learned());
        looked
    }

    /// Keeps what a search read of messages, given up on or not, and of the index's words,
    /// for the next one.
    fn keep_learned(&self, learned: answers::Learned) {
        let words = locked(&self.words).clone();
        if let Some(words) = words.filter(|words| words.unkept()) {
            self.write_soon(move |tx| words.keep(tx));
        }
        if !learned.is_empty() {
            self.write_soon(move |tx| learned.keep(tx));
        }
    }

    /// `search` of the messages kept one by one (`mail::message_row_id`), for a list of
    /// messages (conversations off): each message the search surely finds, newest first,
    /// never a conversation. Only messages listed before are kept so. Blocking (disk).
    pub fn search_messages(
        &self,
        query: &Query,
        count: usize,
        label: impl Fn(&str) -> Option<String>,
    ) -> Result<Vec<Row>> {
        self.search_rows(query, count, label, true, None)
    }

    /// `search` of the conversations, or of the `messages` kept one by one.
    fn search_rows(
        &self,
        query: &Query,
        count: usize,
        label: impl Fn(&str) -> Option<String>,
        messages: bool,
        after: Option<&str>,
    ) -> Result<Vec<Row>> {
        let mut found = Vec::new();
        self.search_each(query, count, label, messages, after, |row| found.push(row))?;
        Ok(found)
    }

    /// Hands `each` the rows a search finds (`search_rows`), one after the other, `count` at
    /// most.
    fn search_each(
        &self,
        query: &Query,
        count: usize,
        label: impl Fn(&str) -> Option<String>,
        messages: bool,
        after: Option<&str>,
        mut each: impl FnMut(Row),
    ) -> Result<()> {
        let Some((matching, rest)) = kept_query(query) else {
            return Ok(());
        };
        // A row still to be settled may not be found in the end: they are read one after the
        // other, newest first, until enough are found or the index has no more.
        let most = if rest.is_empty() { count } else { usize::MAX };
        let asked = answers::Asked::new(&rest, label);
        let looked = self.read_to_search(|db| {
            // One look at the database, so the rows are the ones the index found.
            let db = db.unchecked_transaction()?;
            let mut read = db.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM threads t LEFT JOIN contents c ON c.thread = t.rowid
                 WHERE t.rowid = ?1"
            ))?;
            // Where the page before ended, in the order rows are listed.
            let past = match after {
                Some(id) => {
                    let place = db
                        .prepare_cached("SELECT timestamp_ms, rowid FROM threads WHERE id = ?1")?
                        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
                        .optional()?;
                    match place {
                        Some(place) => place,
                        None => return Ok(()),
                    }
                }
                None => (i64::MAX, i64::MAX),
            };
            let matching = near::widened(&db, &self.words, query, matching)?;
            let mut found = 0;
            for rowid in newest_found(&db, &matching, messages, most, past)? {
                if found == count {
                    break;
                }
                // Given up on: something else is typed by now (`quota::unless`).
                crate::quota::go_on()?;
                if rest.is_empty() || asked.matches(&db, rowid)? {
                    let (_, row) = read.query_row([rowid], |row| read_row(row, false, None))?;
                    found += 1;
                    each(row);
                }
            }
            Ok(())
        });
        self.keep_learned(asked.learned());
        looked
    }

    /// How many threads are kept, and how many with their messages. Blocking (disk).
    pub fn counts(&self) -> Result<(u64, u64)> {
        self.read(|db| {
            let (threads, contents): (i64, i64) =
                db.query_row(&counts_sql(), [], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok((threads as u64, contents as u64))
        })
    }

    // ------------------------------------------------------------ writing

    /// Keeps a thread's messages (oldest first, as `Provider::thread` gives them) with its
    /// row, so it opens at once, also offline. False when the store has no row for it.
    /// Blocking (disk).
    pub fn keep_thread(&self, thread_id: &str, messages: Vec<mail::Message>) -> Result<bool> {
        let Some(mut row) = self.thread(thread_id)? else {
            return Ok(false);
        };
        row.fill(messages);
        self.keep_content(&row)
    }

    /// Keeps the messages of a row that has them (`Row::loaded`), as an app holds it.
    /// False when it has none or the store has no row for it. Blocking (disk).
    pub fn keep_content(&self, row: &Row) -> Result<bool> {
        let (Some(id), true) = (row.id.clone(), row.loaded) else {
            return Ok(false);
        };
        let content = Content::of(row);
        let html = row.html.clone();
        self.write(move |tx| put_content(tx, &id, &content, html.as_deref()))
    }

    /// `keep_content` without waiting, after what was handed to the writer before. For the
    /// main thread.
    pub fn keep_content_soon(&self, row: Row) {
        let (Some(id), true) = (row.id.clone(), row.loaded) else {
            return;
        };
        let content = Content::of(&row);
        self.write_soon(move |tx| {
            put_content(tx, &id, &content, row.html.as_deref())?;
            Ok(())
        });
    }

    /// `relabel` without waiting: changes land in the order they were handed over (star
    /// then unstar, archive then undo). Those of a selection, handed over one after the
    /// other, are written together. A failure is reported as `write_soon`'s is, and undoes
    /// that change alone. For the main thread.
    pub fn relabel_soon(&self, thread_id: &str, add: Vec<String>, remove: Vec<String>) {
        let id = thread_id.to_string();
        self.queue(Lane::Main, Job::Relabel(Relabel { id, add, remove }));
    }

    /// Adds and takes off labels of a kept thread, as a change the app just asked the
    /// server for, so every kept mailbox shows it at once (the change feed confirms it
    /// later). Unknown threads are left alone. Blocking (disk).
    pub fn relabel(&self, thread_id: &str, add: &[&str], remove: &[&str]) -> Result<()> {
        let id = thread_id.to_string();
        let add: Vec<String> = add.iter().map(|l| l.to_string()).collect();
        let remove: Vec<String> = remove.iter().map(|l| l.to_string()).collect();
        self.write(move |tx| relabel_in(tx, &id, &add, &remove))
    }

    /// Takes every list of messages one by one (`stored_messages_name`) and every message
    /// row out of the store, for when the user goes back to conversations: syncs no longer
    /// read messages for them. Listing messages again starts them afresh. Blocking (disk).
    pub fn forget_messages(&self) -> Result<()> {
        self.write(forget_messages_in)
    }

    /// Takes a thread out of the store (deleted for good). Blocking (disk).
    pub fn forget_thread(&self, thread_id: &str) -> Result<()> {
        let id = thread_id.to_string();
        self.write(move |tx| delete_thread(tx, &id))
    }

    /// Takes what was just deleted for good out of the store: a message row, or a thread with
    /// all its messages in Trash or Spam. One that also has messages elsewhere (deleting
    /// leaves those, `Provider::delete_thread`) is left as it is: `false`, to be checked
    /// again (`recheck`). Blocking (disk).
    pub fn forget_deleted(&self, id: &str) -> Result<bool> {
        let labels: Option<String> = self.read(|db| {
            let asked = "SELECT message_labels FROM threads WHERE id = ?1";
            Ok(db.query_row(asked, params![id], |r| r.get(0)).optional()?)
        })?;
        let messages: Vec<Vec<String>> = json(labels);
        let binned = |labels: &Vec<String>| labels.iter().any(|l| l == "TRASH" || l == "SPAM");
        let whole = mail::is_message_row(id) || messages.iter().all(binned);
        if whole {
            self.forget_thread(id)?;
        }
        Ok(whole)
    }

    /// What the background fill downloaded (`Provider::downloaded`), in bytes by hour
    /// (hours since 1970), for its daily budget (`Pace::daily_bytes`). Kept through a clear,
    /// so mail downloaded again counts too. Blocking (disk).
    pub(crate) fn fill_bytes(&self) -> Result<Vec<(u64, u64)>> {
        self.read(|db| Ok(get_value(db, FILL_BYTES)?.unwrap_or_default()))
    }

    /// Keeps what the background fill downloaded (`fill_bytes`). Blocking (disk).
    pub(crate) fn set_fill_bytes(&self, by_hour: Vec<(u64, u64)>) -> Result<()> {
        self.write(move |tx| set_value(tx, FILL_BYTES, &by_hour))
    }

    /// How long mail is kept on the device (the setting "Keep mail on this Mac for").
    /// Blocking (disk).
    pub fn window(&self) -> Result<Window> {
        self.read(window_of)
    }

    /// Changes how long mail is kept. Shorter: what is older goes at once (`prune`).
    /// Longer: the background fill goes further back. Blocking (disk).
    pub fn set_window(&self, window: Window) -> Result<()> {
        let now = now_ms();
        let before = self.read(|db| Ok(window_of(db)?.cutoff_ms(now)))?;
        self.write(move |tx| set_value(tx, WINDOW, &window))?;
        self.prune()?;
        // Shorter: the space of what went is given back, as a clear gives it.
        if window
            .cutoff_ms(now)
            .is_some_and(|cutoff| before.is_none_or(|before| cutoff > before))
        {
            self.compact_soon();
        }
        Ok(())
    }

    /// Keeps the store within its window: threads whose latest message is older go
    /// (their rows, messages and search entries; drafts stay). Inside it, everything is
    /// kept, however much: the window is how much room the mail takes. Blocking (disk).
    pub fn prune(&self) -> Result<()> {
        self.write(move |tx| {
            if let Some(cutoff) = window_of(tx)?.cutoff_ms(now_ms()) {
                prune_window(tx, cutoff)?;
            }
            prune_listed(tx)
        })
    }
}

/// The state keys set once what an earlier version kept is put right (`tidy`, `once`): true
/// of an empty store too.
const ONCE: [&str; 11] = [
    LEFT_SPAM_AND_TRASH,
    MESSAGE_IDS_FILLED,
    HTML_LIMITS_RAISED,
    SMIME_READ,
    OPENPGP_MISREAD,
    SIGNED_SENDER,
    PICTURES_BY_BYTES,
    INBOX_PROOF_READ,
    DECRYPTED_KEPT,
    QUOTES_INDEXED,
    ROWS_FORMAT,
];
/// The state key of the window.
const WINDOW: &str = "window";
/// The state key of what the fill downloaded (`MailStore::fill_bytes`).
const FILL_BYTES: &str = "fill_bytes";
/// A cursor past the window: the server's page token after it (`page`).
pub(crate) const PAST_WINDOW: &str = "past:";
/// Drafts are kept whatever their age.
const NOT_A_DRAFT: &str = "labels NOT LIKE '%\"DRAFT\"%'";
/// `NOT_A_DRAFT` for a listed row, whose labels are inside its JSON.
const NOT_A_DRAFT_ROW: &str = "row NOT LIKE '%\"DRAFT\"%'";

fn window_of(db: &Connection) -> Result<Window> {
    Ok(get_value(db, WINDOW)?.unwrap_or_default())
}

/// The oldest a thread kept may be (its latest message), `None` for any.
fn cutoff_of(db: &Connection) -> Result<Option<i64>> {
    Ok(window_of(db)?.cutoff_ms(now_ms()))
}

/// Whether a thread is kept: its latest message inside the window, or a draft.
fn in_window(summary: &Summary, cutoff: Option<i64>) -> bool {
    cutoff.is_none_or(|cutoff| summary.timestamp_ms >= cutoff)
        || summary.labels.iter().any(|l| l == "DRAFT")
}

fn prune_window(tx: &Transaction, cutoff: i64) -> Result<()> {
    tx.execute(
        &format!("DELETE FROM listed WHERE timestamp_ms < ?1 AND {NOT_A_DRAFT_ROW}"),
        params![cutoff],
    )?;
    tx.execute(
        &format!(
            "DELETE FROM search WHERE rowid IN
             (SELECT rowid FROM threads WHERE timestamp_ms < ?1 AND {NOT_A_DRAFT})"
        ),
        params![cutoff],
    )?;
    tx.execute(
        &format!("DELETE FROM threads WHERE timestamp_ms < ?1 AND {NOT_A_DRAFT}"),
        params![cutoff],
    )?;
    // Each mailbox that had more than the window now has it down to the window; where
    // the server's page past it starts is found again from the top (`network::extend`).
    // One the store has all of, inside the window, stays whole (`past_window_in`).
    tx.execute(
        "UPDATE mailboxes SET edge_ms = ?1, edge_id = ?2, next_page = NULL, complete = 0,
         at_window = 1
         WHERE view <> ?3 AND edge_ms < ?1",
        params![cutoff, i64::MIN, View::Drafts.number() as i64],
    )?;
    Ok(())
}

/// A row older than the window, so not kept, now in kept mailboxes (the feed named it):
/// each that the store had all of has it only down to the window from now on, as the
/// prune leaves one (`prune_window`), so paging past its rows finds that row on the server.
fn past_window_in(
    tx: &Transaction,
    summary: &Summary,
    all: &[Mailbox],
    cutoff: Option<i64>,
) -> Result<()> {
    let Some(cutoff) = cutoff else {
        return Ok(());
    };
    let edge = Cursor {
        timestamp_ms: cutoff,
        thread: i64::MIN,
    };
    for kept in all.iter().filter(|m| m.complete && m.takes(summary)) {
        set_edge(tx, &kept.name, Some(edge), None, false, true)?;
    }
    Ok(())
}

fn relabel_in(tx: &Transaction, id: &str, add: &[String], remove: &[String]) -> Result<()> {
    let Some(mut kept) = stored_thread(tx, id)? else {
        return Ok(());
    };
    let summary = &mut kept.summary;
    let edit = |labels: &mut Vec<String>| {
        labels.retain(|l| !remove.contains(l));
        for label in add {
            if !labels.contains(label) {
                labels.push(label.clone());
            }
        }
    };
    edit(&mut summary.labels);
    summary.message_labels.iter_mut().for_each(edit);
    summary.unread = summary.labels.iter().any(|l| l == "UNREAD");
    summary.starred = summary.labels.iter().any(|l| l == "STARRED");
    let rowid = put_thread(tx, &kept.summary, None)?;
    place(tx, rowid, &kept.summary, &mailboxes(tx)?)?;
    // A change to a conversation is one to each of its messages (the feed confirms it).
    if !mail::is_message_row(id) {
        for message in messages_of(tx, id)? {
            relabel_in(tx, &message, add, remove)?;
        }
    }
    Ok(())
}

/// The label changes that go in one transaction: `first`, and those waiting right behind
/// it, `RELABELS_TOGETHER` at most. Never one behind another write, so all land in the
/// order they were handed over.
fn waiting_with(first: Relabel, jobs: &Lanes<Queued>) -> Vec<Relabel> {
    let mut relabels = vec![first];
    while relabels.len() < RELABELS_TOGETHER
        && let Some((Job::Relabel(relabel), _)) =
            jobs.next_if(|(job, _)| matches!(job, Job::Relabel(_)))
    {
        relabels.push(relabel);
    }
    relabels
}

/// Makes these label changes, in order, in one transaction. When anything in it fails, all
/// of it is rolled back and each is made again in a transaction of its own, so the one that
/// fails is the only one lost.
fn relabel_together(connection: &mut Connection, relabels: &[Relabel]) {
    // `None` when it panicked, which must not take the writes after it down too.
    let mut make = |relabels: &[Relabel]| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            in_transaction(connection, |tx| {
                relabels
                    .iter()
                    .try_for_each(|r| relabel_in(tx, &r.id, &r.add, &r.remove))
            })
        }))
        .ok()
    };
    if relabels.len() > 1 && matches!(make(relabels), Some(Ok(()))) {
        return;
    }
    for relabel in relabels {
        if let Some(Err(error)) = make(std::slice::from_ref(relabel)) {
            say_failed(&error);
        }
    }
}

/// Says in the log that a write nobody waits for failed, without its data.
fn say_failed(error: &anyhow::Error) {
    eprintln!(
        "nimbra: a mail database write failed: {}",
        error.root_cause()
    );
}

/// Signing out: closes the mail database in a record store's folder, if it is open,
/// before `store::wipe` removes the folder.
pub(crate) fn close_in(store_dir: &Path) {
    let path = store_dir.join(FOLDER).join(FILE);
    let open = locked(&OPEN).get(&path).and_then(Weak::upgrade);
    if let Some(db) = open {
        db.close();
    }
}

/// Forgets the mail kept in the account's database (Settings › clear kept mail), without
/// waiting: through its writer when it is open, else by removing its files. Its key stays.
pub fn clear(store: &Store) {
    let path = store.dir().join(FOLDER).join(FILE);
    let open = locked(&OPEN).get(&path).and_then(Weak::upgrade);
    match open {
        Some(db) => db.clear_soon(),
        None => remove_files(&path),
    }
}

// ---------------------------------------------------------------- connections

/// Lets the connections' page caches go once the database has been quiet (`QUIET`): they
/// fill to SQLite's 2 MB each while mail syncs and is read, and would hold it from then on.
/// The writer's prepared statements (`WRITER_STATEMENTS`) go too.
fn release_memory(writer: &Connection, readers: &Mutex<Vec<Connection>>) {
    writer.flush_prepared_statement_cache();
    let _ = writer.release_memory();
    for reader in locked(readers).iter() {
        let _ = reader.release_memory();
    }
}

/// Turns off SQLite's count of the memory it uses, once, before the first database opens. It
/// is one count for the whole process, under one mutex held around every allocation and every
/// free, so accounts filling side by side waited on each other though each has a database of
/// its own.
///
/// Gives up what reads that count: `sqlite3_memory_used` and `sqlite3_status`'s memory
/// figures, and SQLite's soft and hard heap limits. Nothing here uses them. The page cache's
/// limit and `release_memory` are each connection's own, and SQLCipher wipes its keys either
/// way.
///
/// SQLite takes the setting only before its first use in the process. Refused, it works as it
/// did, only slower, so that is said in the log and no error.
fn stop_counting_memory() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let off: std::ffi::c_int = 0;
        // SAFETY: this option takes one int. SQLite must not be in use on another thread
        // meanwhile: every database is opened through `connect`, which waits here first.
        let answer =
            unsafe { rusqlite::ffi::sqlite3_config(rusqlite::ffi::SQLITE_CONFIG_MEMSTATUS, off) };
        if answer != rusqlite::ffi::SQLITE_OK {
            eprintln!(
                "nimbra: SQLite was in use already; it goes on counting its memory ({answer})"
            );
        }
    });
}

fn connect(path: &Path, key: &DbKey, writer: bool) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    // Before SQLCipher first calls into OpenSSL (on Linux, the libcrypto it shares with
    // S/MIME): initialized without OpenSSL's cleanup at exit, which frees its locks while
    // the writer threads may still be committing, and a commit then crashes the process
    // as it ends.
    openssl::init();
    stop_counting_memory();
    let connection =
        Connection::open_with_flags(path, flags).context("opening the mail database")?;
    // Plans don't look at the values given to a statement. When they may, a lookup by a
    // parameter joined to another table (`kept_row`) is compiled again each time it is taken
    // from the cache: `prepare_cached` clears its parameters, and SQLite takes that for a
    // value that could call for another plan.
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG, true)?;
    // Before the first read: a file another connection holds for a moment is waited for,
    // not taken for one that does not open.
    connection.busy_timeout(Duration::from_secs(5))?;
    let hex: String = key.bytes().iter().map(|b| format!("{b:02x}")).collect();
    // A raw key: hex digits only, so nothing can be spliced in.
    connection
        .execute_batch(&format!("PRAGMA key = \"x'{hex}'\";"))
        .context("keying the mail database")?;
    drop(hex);
    // Fails here when the key is not this file's.
    connection
        .query_row("SELECT count(*) FROM sqlite_master", [], |r| {
            r.get::<_, i64>(0)
        })
        .context("reading the mail database")?;
    connection.execute_batch(
        "PRAGMA foreign_keys = ON; PRAGMA temp_store = MEMORY; PRAGMA synchronous = NORMAL;",
    )?;
    if writer {
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "cache_size", WRITER_CACHE)?;
        // Answers with the number it is set to.
        connection
            .pragma_update_and_check(None, "wal_autocheckpoint", CHECKPOINT_PAGES, |_| Ok(()))?;
        connection.set_prepared_statement_cache_capacity(WRITER_STATEMENTS);
    } else {
        // Before it only reads: a list of the connection's own, not of the file.
        near::list_words(&connection)?;
        connection.pragma_update(None, "query_only", true)?;
    }
    Ok(connection)
}

/// Sets an `option` of the search index to `wanted`, when the file has it otherwise. `own`
/// is FTS5's, which a file where it was never set has.
fn set_search(connection: &Connection, option: &str, own: i64, wanted: i64) -> Result<()> {
    let kept: Option<i64> = connection
        .query_row("SELECT v FROM search_config WHERE k = ?1", [option], |r| {
            r.get(0)
        })
        .optional()?;
    if kept.unwrap_or(own) != wanted {
        connection.execute(
            "INSERT INTO search (search, rank) VALUES (?1, ?2)",
            params![option, wanted],
        )?;
    }
    Ok(())
}

/// Rebuilds the file without its free pages, then folds the write-ahead log in and
/// truncates it.
fn compact(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch("VACUUM;")?;
    connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
}

fn in_transaction<R>(
    connection: &mut Connection,
    work: impl FnOnce(&Transaction) -> Result<R>,
) -> Result<R> {
    let tx = connection.transaction()?;
    let answer = work(&tx)?;
    tx.commit()?;
    Ok(answer)
}

fn files_of(path: &Path) -> Vec<PathBuf> {
    let mut files = vec![path.to_path_buf()];
    for suffix in ["-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        files.push(PathBuf::from(name));
    }
    files
}

/// Whether opening failed because the file is not this key's database, or is damaged:
/// what SQLCipher says (`NotADatabase`) when the key is wrong, and SQLite for a file
/// that is not a database or is corrupt. Never for a busy or locked file, or a disk error.
fn unreadable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(failure, _))
                if matches!(
                    failure.code,
                    rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt
                )
        )
    })
}

fn remove_files(path: &Path) {
    for file in files_of(path) {
        let _ = std::fs::remove_file(file);
    }
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) {}

fn migrate(connection: &mut Connection) -> Result<()> {
    let version: i32 = connection.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version == SCHEMA {
        return Ok(());
    }
    if version > SCHEMA {
        bail!("the mail database is from a newer Nimbra");
    }
    let tx = connection.transaction()?;
    if version == 1 {
        // Rows kept before `authenticity` was read: Unknown (NULL) until listed again. Their
        // brand domain was read from whichever `Authentication-Results` came first, which a
        // sender can write on IMAP: it goes too. Without the feed's point, the next sync
        // lists every kept mailbox's first page afresh, and the rest is checked as it is
        // paged (as when the feed expires), so nothing kept is lost.
        tx.execute_batch(
            "ALTER TABLE threads ADD COLUMN authenticity TEXT;
             UPDATE threads SET brand_domain = NULL;",
        )?;
        tx.execute("DELETE FROM state WHERE key = ?1", params![HISTORY])?;
        tx.pragma_update(None, "user_version", SCHEMA)?;
        tx.commit()?;
        return Ok(());
    }
    tx.execute_batch(
        "CREATE TABLE threads (
           rowid INTEGER PRIMARY KEY,
           id TEXT NOT NULL UNIQUE,
           history TEXT,
           sender TEXT NOT NULL,
           sender_address TEXT NOT NULL,
           brand_domain TEXT,
           authenticity TEXT,
           attachments INTEGER,
           invite INTEGER,
           recipient TEXT,
           recipient_address TEXT,
           subject TEXT NOT NULL,
           snippet TEXT NOT NULL,
           timestamp_ms INTEGER NOT NULL,
           message_count INTEGER NOT NULL,
           unread INTEGER NOT NULL,
           starred INTEGER NOT NULL,
           labels TEXT NOT NULL,
           message_labels TEXT NOT NULL,
           senders TEXT NOT NULL,
           fetched_ms INTEGER NOT NULL
         );
         CREATE INDEX threads_time ON threads (timestamp_ms DESC);
         CREATE TABLE members (
           mailbox TEXT NOT NULL,
           thread INTEGER NOT NULL REFERENCES threads (rowid) ON DELETE CASCADE,
           timestamp_ms INTEGER NOT NULL,
           PRIMARY KEY (mailbox, thread)
         ) WITHOUT ROWID;
         CREATE INDEX members_order ON members (mailbox, timestamp_ms DESC, thread DESC);
         CREATE INDEX members_thread ON members (thread);
         CREATE TABLE mailboxes (
           name TEXT PRIMARY KEY,
           view INTEGER NOT NULL,
           label_id TEXT,
           edge_ms INTEGER,
           edge_id INTEGER,
           next_page TEXT,
           complete INTEGER NOT NULL DEFAULT 0,
           stale INTEGER NOT NULL DEFAULT 0,
           at_window INTEGER NOT NULL DEFAULT 0,
           listed_ms INTEGER NOT NULL
         );
         CREATE TABLE contents (
           thread INTEGER PRIMARY KEY REFERENCES threads (rowid) ON DELETE CASCADE,
           snippet TEXT NOT NULL,
           message_count INTEGER NOT NULL,
           data BLOB NOT NULL, -- `packed`
           html TEXT, -- only through 0.1.149
           bytes INTEGER NOT NULL,
           opened_ms INTEGER NOT NULL
         );
         CREATE INDEX contents_opened ON contents (opened_ms);
         CREATE VIRTUAL TABLE search USING fts5 (
           subject, people, body,
           content = '', contentless_delete = 1,
           tokenize = 'unicode61 remove_diacritics 2'
         );
         CREATE TABLE state (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    // Every file is put in the index as its messages are kept: none is from before it.
    files::mark_settled(&tx)?;
    lists::mark_settled(&tx)?;
    set_value(&tx, INBOX_PROOF_READ, &1)?;
    tx.pragma_update(None, "user_version", SCHEMA)?;
    tx.commit()?;
    Ok(())
}

/// The state key set once `leave_spam_and_trash` ran (`tidy`).
const LEFT_SPAM_AND_TRASH: &str = "left_spam_and_trash";

/// Fixes, once, what earlier versions kept wrongly. A flag in `state` rather than a schema
/// version, so a database tidied this way still opens in those versions.
fn tidy(connection: &mut Connection) -> Result<()> {
    keep_columns(connection)?;
    answers::keep_met(connection)?;
    near::keep_words(connection)?;
    keep_brief(connection)?;
    keep_decrypted(connection)?;
    keep_listed(connection)?;
    keep_message_ids(connection)?;
    files::keep_files(connection)?;
    lists::keep_lists(connection)?;
    forget_misnamed(connection)?;
    relist_older_rows(connection)?;
    if get_value::<bool>(connection, LEFT_SPAM_AND_TRASH)?.is_some() {
        return Ok(());
    }
    let tx = connection.transaction()?;
    leave_spam_and_trash(&tx)?;
    set_value(&tx, LEFT_SPAM_AND_TRASH, &true)?;
    tx.commit()?;
    Ok(())
}

/// Has the next `sync` list the first page of each kept mailbox afresh when its rows were
/// kept in an older format (`listing::ROWS`). Not All Mail's: the fill would list all of it
/// again.
fn relist_older_rows(connection: &mut Connection) -> Result<()> {
    if get_value::<u32>(connection, ROWS_FORMAT)?.is_some_and(|kept| kept >= listing::ROWS) {
        return Ok(());
    }
    let tx = connection.transaction()?;
    let kept = mailboxes(&tx)?.into_iter();
    let names = kept.filter(|m| m.view != View::AllMail).map(|m| m.name);
    relist_next(&tx, names.collect())?;
    set_value(&tx, ROWS_FORMAT, &listing::ROWS)?;
    tx.commit()?;
    Ok(())
}

/// Takes out the kept labels with a long id still kept under its old record
/// (`listing::old_record`): named by the start of their id alone, labels whose ids began
/// alike (an IMAP shared mailbox's folders) shared one and showed each other's mail. Each
/// is listed afresh under its own. Every other mailbox is left as it is.
fn forget_misnamed(connection: &mut Connection) -> Result<()> {
    let misnamed: Vec<String> = mailboxes(connection)?
        .into_iter()
        .filter(|m| {
            // A list of messages is named so after `MESSAGES`.
            let name = m.name.strip_prefix(MESSAGES).unwrap_or(&m.name);
            matches!(m.view, View::Label(_))
                && m.label_id
                    .as_deref()
                    .and_then(listing::old_record)
                    .is_some_and(|old| name == old)
        })
        .map(|m| m.name)
        .collect();
    if misnamed.is_empty() {
        return Ok(());
    }
    let tx = connection.transaction()?;
    for name in misnamed {
        tx.execute("DELETE FROM members WHERE mailbox = ?1", params![name])?;
        tx.execute("DELETE FROM mailboxes WHERE name = ?1", params![name])?;
    }
    tx.commit()?;
    Ok(())
}

/// Adds to a database made before them, once, the `threads` columns that came later:
/// `attachments` and `invite` (`Summary::has_attachments`, `Summary::has_invite`: 1, 0, or
/// NULL when not known), `message_id` (the latest message's Message-ID, from
/// `Summary::message_ids`, for a link to the row), `people` (`Row::cast`, as JSON),
/// `decrypted` (`Decrypted`, as JSON), `received_ms` (`Summary::received_ms`),
/// `arrived_ms` (`Summary::arrived_ms`), `proof` (`Summary::proof`, `proof_text`) and
/// `urgent` (`Summary::urgent`).
/// Columns older versions do not name, so the database still opens in them. Rows kept
/// before them are NULL: the flags until an app asks for them (`attachment_flags`), as it
/// does for any row shown that does not know; the Message-ID and people until the row is
/// listed again, and the proof and the importance until then too. What was decrypted is
/// filled in at once (`keep_decrypted`).
fn keep_columns(connection: &mut Connection) -> Result<()> {
    for (column, kind) in [
        ("attachments", "INTEGER"),
        ("invite", "INTEGER"),
        ("message_id", "TEXT"),
        ("people", "TEXT"),
        ("decrypted", "TEXT"),
        ("received_ms", "INTEGER"),
        ("arrived_ms", "INTEGER"),
        ("proof", "TEXT"),
        ("urgent", "INTEGER"),
    ] {
        let has: bool = connection.query_row(
            "SELECT count(*) > 0 FROM pragma_table_info('threads') WHERE name = ?1",
            [column],
            |row| row.get(0),
        )?;
        if !has {
            connection.execute(
                &format!("ALTER TABLE threads ADD COLUMN {column} {kind}"),
                [],
            )?;
        }
    }
    Ok(())
}

/// Adds the index that has what is asked of every row kept: when, which kind of row
/// (`rows_of`), its labels, its messages and when it was kept. Answered from it, a question
/// of them all (`MailStore::kept`, `kept_for`, `newest_found`) reads a few pages of a large
/// database, where the rows themselves are most of it. An index older versions do not name
/// but keep up, so the database still opens in them.
fn keep_brief(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS threads_brief
           ON threads (timestamp_ms DESC, id, message_count, labels, fetched_ms);",
    )?;
    Ok(())
}

fn put_decrypted(tx: &Transaction, rowid: i64, content: &Content) -> Result<()> {
    tx.execute(
        "UPDATE threads SET decrypted = ?2 WHERE rowid = ?1 AND decrypted IS NOT ?2",
        params![rowid, content.decrypted().map(|d| to_json(&d))],
    )?;
    Ok(())
}

/// Adds the `listed` table (`MailStore::listed`) to a database made before it was. A
/// table older versions do not name, so the database still opens in them.
fn keep_listed(connection: &mut Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS listed (
           id TEXT NOT NULL,
           recipient INTEGER NOT NULL,
           version TEXT NOT NULL,
           timestamp_ms INTEGER NOT NULL,
           row TEXT NOT NULL,
           PRIMARY KEY (id, recipient)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS listed_time ON listed (timestamp_ms DESC);",
    )?;
    Ok(())
}

/// The state key marking `message_ids` filled from the contents kept before it was.
const MESSAGE_IDS_FILLED: &str = "message_ids_filled";

/// Adds the `message_ids` table (`MailStore::find_message`): each kept message's
/// Message-ID and the row it is in, filled as rows and contents are kept (`put_message_ids`).
/// A table older versions do not name, so the database still opens in them; its rows go
/// with their thread's. The first time, it is filled from the contents already kept, in
/// SQL (reading them in Rust would hold the opening up on a large store).
fn keep_message_ids(connection: &mut Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS message_ids (
           message_id TEXT NOT NULL,
           thread INTEGER NOT NULL REFERENCES threads (rowid) ON DELETE CASCADE,
           PRIMARY KEY (message_id, thread)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS message_ids_thread ON message_ids (thread);",
    )?;
    // Each message's header in the kept contents (`Content`): the latest's, the earlier
    // ones' and those set aside. Only what reads as a Message-ID (in angle brackets, no
    // space), trimmed as `mail::normal_message_id` keeps them.
    once(
        connection,
        MESSAGE_IDS_FILLED,
        "INSERT OR IGNORE INTO message_ids (message_id, thread)
         SELECT id, thread FROM (
           SELECT trim(json_extract(CAST(data AS TEXT), '$.header.message_id')) AS id,
             thread FROM contents WHERE json_valid(CAST(data AS TEXT))
           UNION ALL
           SELECT trim(json_extract(e.value, '$.header.message_id')), c.thread
             FROM contents c, json_each(CAST(c.data AS TEXT), '$.earlier') e
             WHERE json_valid(CAST(c.data AS TEXT))
           UNION ALL
           SELECT trim(json_extract(e.value, '$.header.message_id')), c.thread
             FROM contents c, json_each(CAST(c.data AS TEXT), '$.aside') e
             WHERE json_valid(CAST(c.data AS TEXT))
         )
         WHERE id LIKE '<%>' AND length(id) BETWEEN 3 AND 998 AND instr(id, ' ') = 0
           AND instr(substr(id, 2, length(id) - 2), '<') = 0
           AND instr(substr(id, 2, length(id) - 2), '>') = 0",
    )
}

/// Keeps `ids` (Message-IDs, put in `mail::normal_message_id`'s form here) as the
/// messages of row `rowid`. Ids kept before stay: a row written again with fewer (from a
/// cache that kept none) loses none, and a thread that goes takes its ids with it.
fn put_message_ids<'a>(
    tx: &Transaction,
    rowid: i64,
    ids: impl IntoIterator<Item = &'a str>,
) -> Result<()> {
    let mut insert = tx
        .prepare_cached("INSERT OR IGNORE INTO message_ids (message_id, thread) VALUES (?1, ?2)")?;
    for id in ids.into_iter().filter_map(mail::normal_message_id) {
        insert.execute(params![id, rowid])?;
    }
    Ok(())
}

/// Takes out of every mailbox but Spam and Trash the threads listed there only by a
/// message in one of those two (as versions before kept them: a draft moved to Trash
/// stayed in Drafts, where Gmail no longer lists it). Their rows stay, for Trash or Spam.
fn leave_spam_and_trash(tx: &Transaction) -> Result<()> {
    for kept in mailboxes(tx)? {
        let mut statement = tx.prepare(&format!(
            "SELECT {COLUMNS} FROM members m JOIN threads t ON t.rowid = m.thread
             {NO_CONTENTS} WHERE m.mailbox = ?1"
        ))?;
        let listed = statement
            .query_map(params![kept.name], read_stored)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for thread in listed {
            let labels = &thread.summary.labels;
            let held = kept.view.holds(labels, kept.label_id.as_deref()) == Some(true);
            if held && !kept.takes(&thread.summary) {
                tx.execute(
                    "DELETE FROM members WHERE mailbox = ?1 AND thread = ?2",
                    params![kept.name, thread.rowid],
                )?;
            }
        }
    }
    Ok(())
}

/// Set once the threads kept under the old HTML limits (2 MB of HTML, 6 MB of embedded
/// images, before 0.1.67) are let go. A mark of its own, as `QUOTES_INDEXED`.
const HTML_LIMITS_RAISED: &str = "html_limits_raised";

/// Lets go, once, of the kept messages that may have been cut by the old HTML limits: a
/// message with no HTML (too large then, or plain text) or with an embedded image left out
/// (a `cid:` link). A kept thread is never fetched again on its own, so without this they
/// would never show as HTML. They are fetched again when opened; their search entries stay
/// until then, as when a thread changes (`put_thread`).
fn refetch_html_cut_by_old_limits(connection: &mut Connection) -> Result<()> {
    // An earlier message's HTML is in `data` (`Earlier::html`).
    once(
        connection,
        HTML_LIMITS_RAISED,
        "DELETE FROM contents
         WHERE html IS NULL OR html LIKE '%cid:%'
            OR CAST(data AS TEXT) LIKE '%\"html\":null%'
            OR CAST(data AS TEXT) LIKE '%cid:%'",
    )
}

/// Set once the threads kept with an S/MIME message read before 0.1.79 are let go: they
/// were kept with its signature as a file and no verdict, or still encrypted, and are read
/// again, opened (`smime`).
const SMIME_READ: &str = "smime_read";

fn refetch_smime(connection: &mut Connection) -> Result<()> {
    once(
        connection,
        SMIME_READ,
        "DELETE FROM contents WHERE CAST(data AS TEXT) LIKE '%pkcs7%'",
    )
}

/// Set once the threads kept with PGP/MIME mail read before OpenPGP was told from S/MIME
/// are let go: a signed one was kept with an S/MIME "Invalid" verdict and its
/// `signature.asc` as a file, an encrypted one as not encrypted. They are read again
/// (`mime::is_openpgp_type`).
const OPENPGP_MISREAD: &str = "refetch_openpgp_misread";

fn refetch_openpgp_misread(connection: &mut Connection) -> Result<()> {
    once(
        connection,
        OPENPGP_MISREAD,
        "DELETE FROM contents
         WHERE CAST(data AS TEXT) LIKE '%pgp-signature%'
            OR CAST(data AS TEXT) LIKE '%pgp-encrypted%'
            OR CAST(data AS TEXT) LIKE '%encrypted.asc%'",
    )
}

/// Set once the threads kept with a signed message read before its signed part stopped
/// naming the sender are let go: one may be kept with a sender its writer made up. They are
/// read again (`protection::layers::spliced`). Signed mail is found by its verdict, and
/// encrypted mail, whose decrypted entity was put under the outer headers the same way, by
/// its `encryption` (`Security`, written only when it is not `None`).
///
/// The limit: an OpenPGP `multipart/signed` message without its signature part was read as
/// ordinary mail and kept with no `Security` at all, so nothing kept marks it, and it is
/// not read again. Only core 0.1.113 and 0.1.114, which read OpenPGP, kept one that way.
const SIGNED_SENDER: &str = "refetch_signed_sender";

fn refetch_signed_sender(connection: &mut Connection) -> Result<()> {
    once(
        connection,
        SIGNED_SENDER,
        "DELETE FROM contents
         WHERE CAST(data AS TEXT) LIKE '%\"verdict\":%'
            OR CAST(data AS TEXT) LIKE '%\"encryption\":%'",
    )
}

/// Set once the threads kept with an embedded picture left out for its label
/// (`application/octet-stream`, `image/jpg`) are let go: their `cid:` link is still in the
/// HTML. They are read again, the picture told by its bytes (`mail::picture_type`).
const PICTURES_BY_BYTES: &str = "refetch_mislabelled_pictures";

fn refetch_mislabelled_pictures(connection: &mut Connection) -> Result<()> {
    once(
        connection,
        PICTURES_BY_BYTES,
        "DELETE FROM contents
         WHERE html LIKE '%cid:%' OR CAST(data AS TEXT) LIKE '%cid:%'",
    )
}

/// Set once the inbox's threads kept before the checks on where mail came from were kept
/// with it (`Header::proof` and `on_list`, core 0.1.134) are read again: the scam checks
/// (`scam::check`) can't weigh a sender they don't know to be proven or not, so the inbox's
/// older mail was checked by half. The fill does it last (`backfill::read_inbox_again`), and
/// what is kept stays until its new copy is here, so nothing is missing offline meanwhile.
/// The inbox only, where mail waits to be acted on: the rest of what is kept is read again
/// only as it changes or is opened. A thread none of whose messages has `proof` was kept
/// before, or its provider wrote no checks down: read again once either way. A new store has
/// nothing kept from before (`migrate`).
const INBOX_PROOF_READ: &str = "inbox_proof_read";
/// How far that is: the oldest thread it looked at (`filling::Place`).
const INBOX_PROOF_AT: &str = "inbox_proof_at";

/// Set once `threads.decrypted` is filled in from the messages kept before it was: a thread
/// that does not change is never kept again on its own, so a list would show its encrypted
/// message's Subject for good. After those let go of above, which are read again.
const DECRYPTED_KEPT: &str = "decrypted_kept";

fn keep_decrypted(connection: &mut Connection) -> Result<()> {
    if get_value::<i32>(connection, DECRYPTED_KEPT)?.is_some() {
        return Ok(());
    }
    let tx = connection.transaction()?;
    let kept: Vec<(i64, Vec<u8>)> = tx
        .prepare(
            "SELECT t.rowid, c.data FROM contents c JOIN threads t ON t.rowid = c.thread
             WHERE CAST(c.data AS TEXT) LIKE '%\"encryption\":%'
               AND c.snippet = t.snippet AND c.message_count = t.message_count",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (rowid, data) in kept {
        if let Ok(content) = packed::messages::<Content>(&data) {
            put_decrypted(&tx, rowid, &content)?;
        }
    }
    set_value(&tx, DECRYPTED_KEPT, &1)?;
    tx.commit()?;
    Ok(())
}

/// Runs `sql` the first time a database is opened after `mark` came in, then never again.
fn once(connection: &mut Connection, mark: &str, sql: &str) -> Result<()> {
    let tx = connection.transaction()?;
    let done: Option<String> = tx
        .query_row(
            "SELECT value FROM state WHERE key = ?1",
            params![mark],
            |r| r.get(0),
        )
        .optional()?;
    if done.is_some() {
        return Ok(());
    }
    tx.execute(sql, [])?;
    tx.execute(
        "INSERT INTO state (key, value) VALUES (?1, '1')",
        params![mark],
    )?;
    tx.commit()?;
    Ok(())
}

// ---------------------------------------------------------------- mailboxes

/// The state key of the change feed's point.
const HISTORY: &str = "history";

/// Set once the threads kept before quoted history was indexed (`Content::text_into`) are
/// indexed again. A mark of its own, not a new schema, so older versions still open the
/// store.
const QUOTES_INDEXED: &str = "quotes_indexed";

/// Indexes again, once, the kept threads with Gmail-style quoted history.
fn index_quotes(connection: &mut Connection) -> Result<()> {
    let tx = connection.transaction()?;
    let done: Option<String> = tx
        .query_row(
            "SELECT value FROM state WHERE key = ?1",
            params![QUOTES_INDEXED],
            |r| r.get(0),
        )
        .optional()?;
    if done.is_some() {
        return Ok(());
    }
    let rows: Vec<i64> = tx
        .prepare(
            "SELECT thread FROM contents
             WHERE html LIKE '%gmail_quote%' OR CAST(data AS TEXT) LIKE '%gmail_quote%'",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for rowid in rows {
        index(&tx, rowid)?;
    }
    tx.execute(
        "INSERT INTO state (key, value) VALUES (?1, '1')",
        params![QUOTES_INDEXED],
    )?;
    tx.commit()?;
    Ok(())
}

/// The mailbox a view is kept under, when it is kept: one the change feed can keep up to
/// date (not a search, Snoozed, Reminders or every account's).
pub fn stored_name(view: View, label_id: Option<&str>) -> Option<String> {
    if view.is_every() || matches!(view, View::Search) || !view.syncs(label_id) {
        return None;
    }
    if matches!(view, View::Label(_)) && label_id.is_none() {
        return None;
    }
    Some(listing::record(view, label_id))
}

/// How the mailbox of a view's messages listed one by one is named: before its
/// conversations' name (`stored_messages_name`).
const MESSAGES: &str = "messages/";

/// The kept rows of one kind, in SQL on `threads.id` (as `t`, or alone): message rows
/// (`mail::is_message_row`) with `messages`, else conversations'. A range on the id, from
/// `mail::MESSAGE_ROW`, so the index on `threads.id` answers it without reading every row.
fn rows_of(messages: bool) -> &'static str {
    static KINDS: LazyLock<[String; 2]> = LazyLock::new(|| {
        let (from, to) = (mail::MESSAGE_ROW, past_prefix(mail::MESSAGE_ROW));
        [
            format!("(id < '{from}' OR id >= '{to}')"),
            format!("(id >= '{from}' AND id < '{to}')"),
        ]
    });
    &KINDS[usize::from(messages)]
}

/// The rows of the threads kept with their messages, in SQL, for `rowid IN`: read once from
/// the small index on `contents.opened_ms`, which holds them. Without the `+`, SQLite looks
/// each thread up in `contents` instead, reading and decrypting about a page for each.
const WITH_CONTENTS: &str = "(SELECT +thread FROM contents)";

/// `MailStore::counts`: the threads kept, and how many of them with their messages.
fn counts_sql() -> String {
    format!(
        "SELECT count(*), count(CASE WHEN rowid IN {WITH_CONTENTS} THEN 1 END)
         FROM threads WHERE {}",
        rows_of(false)
    )
}

/// What sorts right after every text that starts with `prefix` (ASCII, never empty): those
/// texts are the ones from `prefix` up to it, a range an index answers.
fn past_prefix(prefix: &str) -> String {
    let (head, last) = prefix.split_at(prefix.len() - 1);
    format!("{head}{}", char::from(last.as_bytes()[0] + 1))
}

/// The state key of the threads whose message rows a sync could not read: read again with
/// the next changes (`network::keep_message_rows`).
const MESSAGES_DUE: &str = "messages_due";

/// The state key of a relist under way (`network::relist`): the feed's point it saves once
/// done, and the kept mailboxes still to list. A relist cut short goes on from it.
const RELIST_DUE: &str = "relist_due";

/// The state key of the rows' format the store was last opened with (`listing::ROWS`).
const ROWS_FORMAT: &str = "rows_format";

/// The state key of a sync under way (`network::SyncDue`): the changed threads it has read
/// so far. One cut short goes on from it.
const SYNC_DUE: &str = "sync_due";

/// The mailbox a view's messages are kept under when listed one by one
/// (`Provider::messages_page`), beside its conversations' (`stored_name`): both lists are
/// kept, each its own rows. `None` where the view is not kept.
pub fn stored_messages_name(view: View, label_id: Option<&str>) -> Option<String> {
    stored_name(view, label_id).map(|name| format!("{MESSAGES}{name}"))
}

/// `stored_name`, or `stored_messages_name` with `messages`.
pub(crate) fn stored_name_of(view: View, label_id: Option<&str>, messages: bool) -> Option<String> {
    if messages {
        stored_messages_name(view, label_id)
    } else {
        stored_name(view, label_id)
    }
}

/// Whether a kept mailbox lists messages one by one (`stored_messages_name`).
pub(crate) fn lists_messages(name: &str) -> bool {
    name.starts_with(MESSAGES)
}

/// The All Mail a kept mailbox is part of: its conversations', or its messages'.
fn all_mail_of(messages: bool) -> String {
    let all = listing::record(View::AllMail, None);
    if messages {
        format!("{MESSAGES}{all}")
    } else {
        all
    }
}

/// Mailboxes whose threads are all in All Mail: All Mail's edge is theirs too. A label's
/// are only when it is the account's own (`borrows_all_mail`).
fn in_all_mail(view: View) -> bool {
    !matches!(view, View::Spam | View::Trash | View::AllMail)
}

/// Whether a kept mailbox (`name`) goes as far down as All Mail: one in All Mail, but a
/// shared mailbox's folder, which never is. `shared`: whether the label is one, as the
/// account's labels say (`MailStore::shared_label`); not known there, as a thread kept with
/// it says (`shared_by_rows`).
fn borrows_all_mail(
    db: &Connection,
    view: View,
    name: &str,
    label_id: Option<&str>,
    shared: Option<bool>,
) -> Result<bool> {
    if !in_all_mail(view) || !matches!(view, View::Label(_)) {
        return Ok(in_all_mail(view));
    }
    let shared = match shared {
        Some(shared) => shared,
        None => shared_by_rows(db, name, label_id)?,
    };
    Ok(!shared)
}

/// Whether a thread kept with a label (the first in its kept mailbox `name`, else any)
/// carries `mail::SHARED`: the label is a shared mailbox's folder. None kept: not.
fn shared_by_rows(db: &Connection, name: &str, label_id: Option<&str>) -> Result<bool> {
    let Some(label_id) = label_id else {
        return Ok(false);
    };
    let shared: Option<bool> = db
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM json_each(labels) WHERE value = ?3) FROM threads
             WHERE rowid = coalesce(
               (SELECT thread FROM members WHERE mailbox = ?1 LIMIT 1),
               (SELECT t.rowid FROM threads t
                WHERE EXISTS (SELECT 1 FROM json_each(t.labels) WHERE value = ?2) LIMIT 1))",
            params![name, label_id, mail::SHARED],
            |r| r.get(0),
        )
        .optional()?;
    Ok(shared == Some(true))
}

/// In Sent and Drafts a row names its recipient.
fn names_recipient(view: View) -> bool {
    matches!(view, View::Sent | View::Drafts)
}

/// Where a list is: a row's place in a mailbox, newest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Cursor {
    timestamp_ms: i64,
    thread: i64,
}

impl Cursor {
    const TOP: Cursor = Cursor {
        timestamp_ms: i64::MAX,
        thread: i64::MAX,
    };
    const BOTTOM: Cursor = Cursor {
        timestamp_ms: i64::MIN,
        thread: i64::MIN,
    };

    fn parse(text: &str) -> Result<Cursor> {
        let (time, thread) = text.split_once(':').context("unexpected cursor")?;
        Ok(Cursor {
            timestamp_ms: time.parse().context("unexpected cursor")?,
            thread: thread.parse().context("unexpected cursor")?,
        })
    }

    fn text(self) -> String {
        format!("{}:{}", self.timestamp_ms, self.thread)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Mailbox {
    name: String,
    view: View,
    label_id: Option<String>,
    edge: Option<Cursor>,
    next_page: Option<String>,
    complete: bool,
    stale: bool,
    /// The store has it down to the window, and `next_page` is where the server's page
    /// that crosses the window starts (`None`: from the top).
    at_window: bool,
    /// It lists messages one by one (`stored_messages_name`): only message rows go in it,
    /// and only conversations' in the others.
    messages: bool,
    /// The one label Done is, where it is one (`DONE_LABEL`).
    done_label: Option<String>,
}

impl Mailbox {
    /// A mailbox not kept yet: nothing of it known.
    fn new(name: &str, view: View, label_id: Option<&str>, done_label: Option<String>) -> Self {
        Mailbox {
            messages: lists_messages(name),
            done_label,
            name: name.to_string(),
            view,
            label_id: label_id.map(String::from),
            edge: None,
            next_page: None,
            complete: false,
            stale: false,
            at_window: false,
        }
    }

    fn takes(&self, summary: &Summary) -> bool {
        mail::is_message_row(&summary.id) == self.messages
            && self.view.takes_on(
                summary,
                self.label_id.as_deref(),
                self.done_label.as_deref(),
            )
    }
}

/// The one label the account's Done is, where it is one (`Provider::done_label`), as the
/// connection last said (`note_done`): its kept Done takes no mail filed elsewhere.
const DONE_LABEL: &str = "done_label";
/// What an older version kept instead: whether Done was the Archive folder alone.
const DONE_IS_ARCHIVE: &str = "done_is_archive";

fn done_label(db: &Connection) -> Result<Option<String>> {
    if let Some(label) = get_value::<Option<String>>(db, DONE_LABEL)? {
        return Ok(label);
    }
    let archive = get_value(db, DONE_IS_ARCHIVE)?.unwrap_or(false);
    Ok(archive.then(|| "ARCHIVE".to_string()))
}

/// Keeps what the account's Done is (`Provider::done_label`), before anything is
/// listed in it. When that is new, the kept Done is listed again from the threads kept: a
/// store kept before took mail filed in any folder. How far down it goes, and the server's
/// next page, were the other list's: the next `sync` lists it afresh (`RELIST_DUE`).
/// Blocking (disk, only when new).
pub(crate) fn note_done(client: &mail::Client, db: &MailStore) -> Result<()> {
    let now = client.done_label();
    if db.read(done_label)? == now {
        return Ok(());
    }
    db.write(move |tx| {
        set_value(tx, DONE_LABEL, &now)?;
        let mut names = std::collections::BTreeSet::new();
        for kept in mailboxes(tx)?.iter().filter(|m| m.view == View::Done) {
            place_in(tx, kept, &kept_for(tx, kept, None)?)?;
            set_edge(tx, &kept.name, kept.edge, None, false, false)?;
            names.insert(kept.name.clone());
        }
        relist_next(tx, names)
    })
}

/// Has the next `sync` list these kept mailboxes afresh (`RELIST_DUE`), with those a relist
/// under way has still to list. The feed is then followed from where it was.
fn relist_next(tx: &Transaction, mut names: std::collections::BTreeSet<String>) -> Result<()> {
    // Without a point in the feed, the next sync lists every mailbox again anyway.
    if let (false, Some(point)) = (names.is_empty(), get_value(tx, HISTORY)?) {
        let mut due = get_value::<network::RelistDue>(tx, RELIST_DUE)?.unwrap_or_else(|| {
            network::RelistDue {
                point,
                names: Default::default(),
            }
        });
        due.names.append(&mut names);
        set_value(tx, RELIST_DUE, &due)?;
    }
    Ok(())
}

fn mailboxes(db: &Connection) -> Result<Vec<Mailbox>> {
    let mut statement = db.prepare_cached(
        "SELECT name, view, label_id, edge_ms, edge_id, next_page, complete, stale, at_window
         FROM mailboxes",
    )?;
    let done_label = done_label(db)?;
    let all = statement
        .query_map([], |row| {
            let edge = match (row.get::<_, Option<i64>>(3)?, row.get::<_, Option<i64>>(4)?) {
                (Some(timestamp_ms), Some(thread)) => Some(Cursor {
                    timestamp_ms,
                    thread,
                }),
                _ => None,
            };
            let name: String = row.get(0)?;
            Ok(Mailbox {
                messages: lists_messages(&name),
                name,
                view: View::from_number(row.get::<_, i64>(1)?.max(0) as usize),
                label_id: row.get(2)?,
                edge,
                next_page: row.get(5)?,
                complete: row.get(6)?,
                stale: row.get(7)?,
                at_window: row.get(8)?,
                done_label: done_label.clone(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(all)
}

fn mailbox(db: &Connection, name: &str) -> Result<Option<Mailbox>> {
    Ok(mailboxes(db)?.into_iter().find(|m| m.name == name))
}

/// Starts keeping a mailbox: every thread kept already that belongs in it is listed in it.
fn add_mailbox(
    tx: &Transaction,
    name: &str,
    view: View,
    label_id: Option<&str>,
) -> Result<Mailbox> {
    let added = insert_mailbox(tx, name, view, label_id)?;
    for kept in kept_for(tx, &added, None)? {
        if added.takes(&kept.summary) {
            tx.execute(
                "INSERT OR IGNORE INTO members (mailbox, thread, timestamp_ms) VALUES (?1, ?2, ?3)",
                params![name, kept.rowid, kept.summary.shown_ms(view)],
            )?;
        }
    }
    Ok(added)
}

/// The row of a mailbox starting to be kept, with none of its threads listed yet.
fn insert_mailbox(
    tx: &Transaction,
    name: &str,
    view: View,
    label_id: Option<&str>,
) -> Result<Mailbox> {
    tx.execute(
        "INSERT OR IGNORE INTO mailboxes (name, view, label_id, listed_ms) VALUES (?1, ?2, ?3, ?4)",
        params![name, view.number() as i64, label_id, now_ms()],
    )?;
    Ok(Mailbox::new(name, view, label_id, done_label(tx)?))
}

/// The kept threads a mailbox may take (each still to be asked, `Mailbox::takes`): of its
/// kind of row, and of its label for a label's. With `since`, every one of its kind kept
/// at or after it (`fetched_ms`), with the label or not: one taken out of the label since
/// must be found to come out of the mailbox.
fn kept_for(db: &Connection, kept: &Mailbox, since: Option<i64>) -> Result<Vec<Kept>> {
    // A label's threads all carry it: only those are read (a store can hold tens of
    // thousands), then each is asked as any other.
    // A list of messages takes message rows alone, and a list of conversations none.
    let label = matches!(kept.view, View::Label(_))
        .then_some(kept.label_id.as_deref())
        .flatten()
        .filter(|_| since.is_none());
    let mut every = db.prepare(&format!(
        "SELECT {COLUMNS} FROM threads t {NO_CONTENTS} WHERE t.rowid IN (
           SELECT rowid FROM threads WHERE {}
             AND (?1 IS NULL OR EXISTS (SELECT 1 FROM json_each(labels) WHERE value = ?1))
             AND (?2 IS NULL OR fetched_ms >= ?2))",
        rows_of(kept.messages)
    ))?;
    let threads = every
        .query_map(params![label, since], read_stored)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(threads)
}

/// The threads a mailbox never listed starts with, picked on a reader (`adoption`) so the
/// write that adopts it (`adopt`) only adds them.
struct Adoption {
    /// The kept threads it takes, as the reader saw them.
    members: Vec<i64>,
    /// The latest a thread the reader saw was kept (`fetched_ms`). Writes go one after
    /// the other, each stamping its threads as it runs, so any thread kept after the
    /// reader looked is stamped at or after it, and is asked again in the write.
    seen_ms: Option<i64>,
}

/// How far back from `Adoption::seen_ms` the write asks again: a clock set back a little
/// (by the network's time) must not hide a thread kept meanwhile.
const CLOCK_SLACK_MS: i64 = 5 * 60 * 1000;

/// Whether a mailbox can be adopted (`adopt`): never listed, part of All Mail
/// (`borrows_all_mail`), and the fill has that All Mail down to the window. That All
/// Mail when it can.
fn adoptable(
    db: &Connection,
    name: &str,
    view: View,
    label_id: Option<&str>,
    shared: Option<bool>,
) -> Result<Option<Mailbox>> {
    if names_recipient(view)
        || mailbox(db, name)?.is_some()
        || !borrows_all_mail(db, view, name, label_id, shared)?
    {
        return Ok(None);
    }
    let Some(all) = mailbox(db, &all_mail_of(lists_messages(name)))? else {
        return Ok(None);
    };
    Ok(down_to_window(db, &all)?.then_some(all))
}

/// Picks what a mailbox never listed would start with (`adopt`), when it can be adopted.
/// Reads every kept thread of its kind: on a reader, never the writer.
fn adoption(
    db: &Connection,
    name: &str,
    view: View,
    label_id: Option<&str>,
    shared: Option<bool>,
) -> Result<Option<Adoption>> {
    if adoptable(db, name, view, label_id, shared)?.is_none() {
        return Ok(None);
    }
    let seen_ms: Option<i64> =
        db.query_row("SELECT max(fetched_ms) FROM threads", [], |r| r.get(0))?;
    let wanted = Mailbox::new(name, view, label_id, done_label(db)?);
    let members = kept_for(db, &wanted, None)?
        .into_iter()
        .filter(|kept| wanted.takes(&kept.summary))
        .map(|kept| kept.rowid)
        .collect();
    Ok(Some(Adoption { members, seen_ms }))
}

/// Starts keeping a mailbox never listed from what the store has, as far down as All
/// Mail, when it can be adopted (`adoptable`): it opens without the server, and `sync`
/// keeps it up to date. A list of messages one by one (`stored_messages_name`) is adopted
/// so from the messages' All Mail. Its threads are those `adoption` picked, with any kept
/// since asked again, so the writer never reads the whole store. Whether it did.
fn adopt(
    tx: &Transaction,
    name: &str,
    view: View,
    label_id: Option<&str>,
    shared: Option<bool>,
    picked: Adoption,
) -> Result<bool> {
    let Some(all) = adoptable(tx, name, view, label_id, shared)? else {
        return Ok(false);
    };
    let added = insert_mailbox(tx, name, view, label_id)?;
    // A thread gone since the reader looked is not listed.
    let mut listing = tx.prepare_cached(
        "INSERT OR IGNORE INTO members (mailbox, thread, timestamp_ms)
         SELECT ?1, rowid, coalesce(received_ms, timestamp_ms) FROM threads WHERE rowid = ?2",
    )?;
    // Never Sent, Drafts or All Mail (`adoptable`): listed by the newest received message.
    for rowid in picked.members {
        listing.execute(params![name, rowid])?;
    }
    // Kept since (or the store had none): listed as they are now, in or out.
    let since = picked.seen_ms.map(|seen| seen - CLOCK_SLACK_MS);
    place_in(tx, &added, &kept_for(tx, &added, since)?)?;
    set_edge(tx, name, all.edge, None, all.complete, all.at_window)?;
    Ok(true)
}

/// Lists each of `threads` in `kept` when it belongs there, and takes it out when not.
fn place_in(tx: &Transaction, kept: &Mailbox, threads: &[Kept]) -> Result<()> {
    for thread in threads {
        if kept.takes(&thread.summary) {
            tx.execute(
                "INSERT INTO members (mailbox, thread, timestamp_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT DO UPDATE SET timestamp_ms = excluded.timestamp_ms",
                params![kept.name, thread.rowid, thread.summary.shown_ms(kept.view)],
            )?;
        } else {
            tx.execute(
                "DELETE FROM members WHERE mailbox = ?1 AND thread = ?2",
                params![kept.name, thread.rowid],
            )?;
        }
    }
    Ok(())
}

/// Whether the store has all of a kept mailbox, or all of it down to the window (and the
/// window no longer than when it got there), and is not checking it again (`stale`).
fn down_to_window(db: &Connection, kept: &Mailbox) -> Result<bool> {
    let at_window = kept.at_window
        && cutoff_of(db)?.is_some_and(|cutoff| kept.edge.is_none_or(|e| cutoff >= e.timestamp_ms));
    Ok(!kept.stale && (kept.complete || at_window))
}

fn set_edge(
    tx: &Transaction,
    name: &str,
    edge: Option<Cursor>,
    next_page: Option<&str>,
    complete: bool,
    at_window: bool,
) -> Result<()> {
    tx.execute(
        "UPDATE mailboxes SET edge_ms = ?2, edge_id = ?3, next_page = ?4, complete = ?5,
         at_window = ?6 WHERE name = ?1",
        params![
            name,
            edge.map(|e| e.timestamp_ms),
            edge.map(|e| e.thread),
            next_page,
            complete,
            at_window
        ],
    )?;
    Ok(())
}

/// How far down a mailbox's rows can be shown from the store: its own edge, or All Mail's
/// when that is further down and the mailbox is part of All Mail (`borrows_all_mail`);
/// never past the window (but in Drafts). The second: whether the server has nothing past
/// it, nor the store a row it leaves out (`lists_past_window`).
fn shown_down_to(db: &Connection, kept: &Mailbox, shared: Option<bool>) -> Result<(Cursor, bool)> {
    let known = known_down_to(db, kept, shared)?;
    let cutoff = cutoff_of(db)?;
    let floor = match cutoff {
        Some(cutoff) if kept.view != View::Drafts => known.max(Cursor {
            timestamp_ms: cutoff,
            thread: i64::MIN,
        }),
        _ => known,
    };
    let whole = known == Cursor::BOTTOM && !lists_past_window(db, kept, cutoff)?;
    Ok((floor, whole))
}

/// Whether a kept mailbox lists rows older than the window, which its pages from the store
/// leave out (`shown_down_to`): a conversation kept for its draft, or for a reply sent since
/// the last message received. Even with all of the mailbox in the store, those are still to
/// come from the server (`network::past_window`). Never in Drafts, shown whatever its age.
fn lists_past_window(db: &Connection, kept: &Mailbox, cutoff: Option<i64>) -> Result<bool> {
    let Some(cutoff) = cutoff.filter(|_| kept.view != View::Drafts) else {
        return Ok(false);
    };
    Ok(db.query_row(
        "SELECT EXISTS (SELECT 1 FROM members WHERE mailbox = ?1 AND timestamp_ms < ?2)",
        params![kept.name, cutoff],
        |r| r.get(0),
    )?)
}

fn known_down_to(db: &Connection, kept: &Mailbox, shared: Option<bool>) -> Result<Cursor> {
    if kept.complete {
        return Ok(Cursor::BOTTOM);
    }
    let own = kept.edge.unwrap_or(Cursor::TOP);
    if !borrows_all_mail(db, kept.view, &kept.name, kept.label_id.as_deref(), shared)? {
        return Ok(own);
    }
    let all_mail = mailbox(db, &all_mail_of(kept.messages))?;
    Ok(match all_mail {
        Some(all) if !all.stale && all.complete => Cursor::BOTTOM,
        Some(all) if !all.stale => own.min(all.edge.unwrap_or(Cursor::TOP)),
        _ => own,
    })
}

/// What the store has of a mailbox past a cursor (`MailStore::page`).
#[derive(Default)]
pub struct StoredPage {
    pub rows: Vec<Row>,
    /// Where the page after these rows starts: hand it back as `cursor`.
    pub cursor: Option<String>,
    /// The store has none of it past these rows (paging further asks the server).
    pub at_edge: bool,
    /// The server has nothing past these rows either.
    pub end: bool,
}

/// A page's rows, without their messages (`MailStore::page`).
fn stored_page(
    db: &Connection,
    name: &str,
    view: View,
    after: Option<Cursor>,
    count: usize,
    shared: Option<bool>,
) -> Result<StoredPage> {
    let Some(kept) = mailbox(db, name)? else {
        return Ok(StoredPage {
            at_edge: true,
            ..Default::default()
        });
    };
    let (floor, all_known) = shown_down_to(db, &kept, shared)?;
    let after = after.unwrap_or(Cursor::TOP);
    let mut statement = db.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM members m JOIN threads t ON t.rowid = m.thread
         {NO_CONTENTS}
         WHERE m.mailbox = ?1 AND (m.timestamp_ms, m.thread) < (?2, ?3)
           AND (m.timestamp_ms, m.thread) >= (?4, ?5)
         ORDER BY m.timestamp_ms DESC, m.thread DESC LIMIT ?6"
    ))?;
    let recipient = names_recipient(view);
    let found = statement
        .query_map(
            params![
                name,
                after.timestamp_ms,
                after.thread,
                floor.timestamp_ms,
                floor.thread,
                count as i64
            ],
            |row| read_row(row, recipient, Some(view)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let short = found.len() < count;
    let last = found.last().map(|(rowid, row)| Cursor {
        timestamp_ms: row.timestamp_ms,
        thread: *rowid,
    });
    // The end: the server has nothing past what the store has, and none of that is past
    // the window (the prune would have said otherwise).
    let end = short && all_known;
    Ok(StoredPage {
        cursor: last.or(Some(after)).filter(|_| !end).map(Cursor::text),
        rows: found.into_iter().map(|(_, row)| row).collect(),
        at_edge: short,
        end,
    })
}

// ---------------------------------------------------------------- listed rows

/// The most rows `listed` keeps: past it, the oldest go (`prune`).
const MOST_LISTED: i64 = 20_000;

impl MailStore {
    /// The rows a provider listed for these threads (`recipient`: named as Sent and Drafts
    /// name them), each with the version it was listed at (`keep_listed_soon`), in the
    /// order asked: what the provider need not fetch again while the thread has not moved.
    /// Rows handed over a moment ago may not be read yet. Blocking (disk).
    pub fn listed(&self, keys: &[(String, bool)]) -> Result<Vec<Option<(String, Summary)>>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        // A shortcut: what is kept now, never waiting behind the writer.
        self.read_after_writes(false, |db| {
            let mut statement = db.prepare_cached(
                "SELECT version, row FROM listed WHERE id = ?1 AND recipient = ?2",
            )?;
            keys.iter()
                .map(|(id, recipient)| {
                    let found = statement
                        .query_row(params![id, recipient], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .optional()?;
                    Ok(found.and_then(|(version, row)| {
                        Some((version, serde_json::from_str(&row).ok()?))
                    }))
                })
                .collect()
        })
    }

    /// Keeps rows a provider listed, each `(id, recipient, version, row)`, after the
    /// writes handed over before, and returns at once. Rows older than the window are not
    /// kept, as no other mail of theirs is.
    pub fn keep_listed_soon(&self, rows: Vec<(String, bool, String, Summary)>) {
        if rows.is_empty() {
            return;
        }
        self.write_soon(move |tx| {
            let cutoff = cutoff_of(tx)?;
            let mut statement = tx.prepare_cached(
                "INSERT OR REPLACE INTO listed (id, recipient, version, timestamp_ms, row)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (id, recipient, version, summary) in &rows {
                if in_window(summary, cutoff) {
                    let row = serde_json::to_string(summary)?;
                    statement.execute(params![
                        id,
                        recipient,
                        version,
                        summary.timestamp_ms,
                        row
                    ])?;
                }
            }
            Ok(())
        });
    }
}

/// Keeps `listed` to its newest `MOST_LISTED`.
fn prune_listed(tx: &Transaction) -> Result<()> {
    tx.execute(
        "DELETE FROM listed WHERE (id, recipient) IN
         (SELECT id, recipient FROM listed ORDER BY timestamp_ms DESC LIMIT -1 OFFSET ?1)",
        params![MOST_LISTED],
    )?;
    Ok(())
}

// ---------------------------------------------------------------- threads

/// What a thread read without its content joins as `c`: its content's columns, all NULL
/// (`read_stored`). A row of NULLs, not `contents` itself: `LEFT JOIN contents c ON 0`
/// walks the whole table for each thread, and drops every row only after.
const NO_CONTENTS: &str = "LEFT JOIN (SELECT NULL AS snippet, NULL AS message_count,
    NULL AS data, NULL AS html) c ON 0";

/// The columns a thread is read with (`read_row`), its content's beside them.
const COLUMNS: &str = "t.rowid, t.id, t.sender, t.sender_address, t.brand_domain, t.recipient,
    t.recipient_address, t.subject, t.snippet, t.timestamp_ms, t.message_count, t.unread,
    t.starred, t.labels, t.message_labels, t.senders, t.history,
    c.snippet, c.message_count, c.data, c.html, t.authenticity, t.attachments, t.invite,
    t.message_id, t.people, t.decrypted,
    (SELECT json_group_array(m.message_id) FROM message_ids m WHERE m.thread = t.rowid),
    t.received_ms, t.arrived_ms, t.proof, t.urgent";

/// What `MailStore::kept` asks: how many conversations, their messages, the oldest's time.
fn kept_sql() -> String {
    format!(
        "SELECT count(*), coalesce(sum(message_count), 0), min(timestamp_ms)
         FROM threads WHERE {}",
        rows_of(false)
    )
}

/// Up to this many found, each is looked up; past it, the rows are gone through from the
/// newest until enough of them are among those found. A common word is in most of the mail
/// kept, and looking all of that up to sort it takes far longer.
const LOOK_UP: usize = if cfg!(test) { 10 } else { 1000 };

/// The rows a search finds (`matching`), newest first: `most` at most, none a shared
/// mailbox's, and only those listed after `past` (a row's time and rowid).
fn newest_found(
    db: &Connection,
    matching: &Found,
    messages: bool,
    most: usize,
    past: (i64, i64),
) -> Result<Vec<i64>> {
    crate::quota::go_on()?;
    let listed = format!(
        "{} AND NOT EXISTS (SELECT 1 FROM json_each(labels) WHERE value = ?1)
         AND (timestamp_ms, rowid) < (?2, ?3)",
        rows_of(messages)
    );
    let (words, named) = match matching {
        Found::Words { words, named } => (words, named),
        // Without words, the rows their own columns keep. Filters carry their own dates
        // and labels in SQL, so only the unfiltered scan is cached.
        Found::Rows(only) => {
            let take = |stmt: &mut rusqlite::Statement<'_>| -> Result<Vec<i64>> {
                Ok(stmt
                    .query_map(params![mail::SHARED, past.0, past.1], |row| row.get(0))?
                    .take(most)
                    .collect::<rusqlite::Result<_>>()?)
            };
            if only.is_empty() {
                let mut stmt = db.prepare_cached(&newest_first_sql(&listed))?;
                return take(&mut stmt);
            }
            let filtered = only
                .iter()
                .fold(listed, |all, sql| format!("{sql} AND {all}"));
            return take(&mut db.prepare(&newest_first_sql(&filtered))?);
        }
    };
    let mut found = db
        .prepare_cached("SELECT rowid FROM search WHERE search MATCH ?1")?
        .query_map([words], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    if !named.is_empty() {
        found.extend(named);
        found.sort_unstable();
        found.dedup();
    }
    crate::quota::go_on()?;
    if found.len() <= LOOK_UP {
        let mut look = db.prepare_cached(&format!(
            "SELECT timestamp_ms, rowid FROM threads WHERE rowid = ?4 AND {listed}"
        ))?;
        let mut rows: Vec<(i64, i64)> = Vec::new();
        for rowid in found {
            let row = look.query_row(params![mail::SHARED, past.0, past.1, rowid], |r| {
                Ok((r.get(0)?, r.get(1)?))
            });
            rows.extend(row.optional()?);
        }
        rows.sort_unstable_by(|a, b| b.cmp(a));
        rows.truncate(most);
        return Ok(rows.into_iter().map(|(_, rowid)| rowid).collect());
    }
    found.sort_unstable();
    let mut newest = Vec::new();
    let mut every = db.prepare_cached(&newest_first_sql(&listed))?;
    let mut rows = every.query(params![mail::SHARED, past.0, past.1])?;
    while newest.len() < most
        && let Some(row) = rows.next()?
    {
        let rowid = row.get(0)?;
        if found.binary_search(&rowid).is_ok() {
            newest.push(rowid);
        }
    }
    Ok(newest)
}

/// Every kept row that is `listed`, newest first, from the index that has all it takes
/// (`keep_brief`).
fn newest_first_sql(listed: &str) -> String {
    format!("SELECT rowid FROM threads WHERE {listed} ORDER BY timestamp_ms DESC, rowid DESC")
}

/// How `threads.authenticity` keeps it (NULL, for rows kept before it was, is `Unknown`).
fn authenticity_text(authenticity: mail::Authenticity) -> Option<&'static str> {
    match authenticity {
        mail::Authenticity::Pass => Some("pass"),
        mail::Authenticity::Fail => Some("fail"),
        mail::Authenticity::Unknown => None,
    }
}

fn authenticity_of(text: Option<String>) -> mail::Authenticity {
    match text.as_deref() {
        Some("pass") => mail::Authenticity::Pass,
        Some("fail") => mail::Authenticity::Fail,
        _ => mail::Authenticity::Unknown,
    }
}

/// How `threads.proof` keeps it (NULL, for rows kept before it was, is `Unread`).
fn proof_text(proof: mail::Proof) -> Option<&'static str> {
    match proof {
        mail::Proof::Sender => Some("sender"),
        mail::Proof::Elsewhere => Some("elsewhere"),
        mail::Proof::Nothing => Some("nothing"),
        mail::Proof::Unread => None,
    }
}

fn proof_of(text: Option<String>) -> mail::Proof {
    match text.as_deref() {
        Some("sender") => mail::Proof::Sender,
        Some("elsewhere") => mail::Proof::Elsewhere,
        Some("nothing") => mail::Proof::Nothing,
        _ => mail::Proof::Unread,
    }
}

/// A thread as kept: its row's summary, and its recipient's name for Sent and Drafts.
struct Kept {
    rowid: i64,
    summary: Summary,
    recipient: Option<(String, String)>,
}

fn json<T: serde::de::DeserializeOwned + Default>(text: Option<String>) -> T {
    text.and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn read_stored(row: &rusqlite::Row) -> rusqlite::Result<Kept> {
    let recipient = match (
        row.get::<_, Option<String>>(5)?,
        row.get::<_, Option<String>>(6)?,
    ) {
        (Some(name), Some(address)) => Some((name, address)),
        _ => None,
    };
    Ok(Kept {
        rowid: row.get(0)?,
        summary: Summary {
            id: row.get(1)?,
            sender: row.get(2)?,
            sender_address: row.get(3)?,
            brand_domain: row.get(4)?,
            authenticity: authenticity_of(row.get(21)?),
            proof: proof_of(row.get(30)?),
            subject: row.get(7)?,
            snippet: row.get(8)?,
            timestamp_ms: row.get(9)?,
            received_ms: row.get(28)?,
            arrived_ms: row.get(29)?,
            message_count: row.get::<_, i64>(10)?.max(0) as usize,
            unread: row.get(11)?,
            starred: row.get(12)?,
            labels: json(row.get(13)?),
            message_labels: json(row.get(14)?),
            senders: json(row.get(15)?),
            // Every known Message-ID from `message_ids`, keeping `threads.message_id` last: the
            // last is taken for the latest message's. None while that one is not known, or
            // any other message's would be.
            message_ids: match row.get::<_, Option<String>>(24)? {
                Some(latest) => {
                    let mut ids: Vec<String> = json(row.get(27)?);
                    ids.retain(|id| id != &latest);
                    ids.push(latest);
                    ids
                }
                None => Vec::new(),
            },
            has_attachments: row.get::<_, Option<i64>>(22)?.map(|n| n != 0),
            has_invite: row.get::<_, Option<i64>>(23)?.map(|n| n != 0),
            urgent: row.get::<_, Option<bool>>(31)?.unwrap_or(false),
            people: Vec::new(),
            shapes: Vec::new(),
        },
        recipient,
    })
}

/// A row as an app lists it, with its messages when they are kept and still current.
/// In `view`, it shows what that mailbox shows of the thread (`Row::place`).
fn read_row(
    row: &rusqlite::Row,
    recipient: bool,
    view: Option<View>,
) -> rusqlite::Result<(i64, Row)> {
    let kept = read_stored(row)?;
    let content: Option<(String, i64, Vec<u8>, Option<String>)> =
        match row.get::<_, Option<Vec<u8>>>(19)? {
            Some(data) => Some((row.get(17)?, row.get(18)?, data, row.get(20)?)),
            None => None,
        };
    let mut listed = match view {
        Some(view) => Row::listed(kept.summary.clone(), view),
        None => Row::from_summary(kept.summary.clone()),
    };
    if let Some(cast) = row.get::<_, Option<String>>(25)? {
        listed.cast = json(Some(cast));
    }
    if let Some(decrypted) = row.get::<_, Option<String>>(26)? {
        let decrypted: Decrypted = json(Some(decrypted));
        if let Some(subject) = decrypted.subject {
            listed.subject = subject;
        }
        listed.decrypted_preview = decrypted.preview;
    }
    if recipient && let Some((name, address)) = kept.recipient {
        listed.sender = name.clone();
        listed.participants = name;
        listed.sender_address = address;
        listed.brand_domain = None;
        listed.authenticity = mail::Authenticity::Unknown;
        listed.proof = mail::Proof::Unread;
    }
    if let Some((snippet, count, data, html)) = content
        && snippet == kept.summary.snippet
        && count as usize == kept.summary.message_count
        && let Ok((content, html)) = packed::with_html::<Content>(&data, html)
        && content.filed_as(&kept.summary.message_labels)
    {
        let listed_in = listed.listed_in;
        content.fill(&mut listed);
        listed.html = html.map(listing::Shared::from);
        if view.is_some() && listed.listed_in != listed_in {
            listed.listed_in = listed_in;
            listed.rearrange();
        }
    }
    Ok((kept.rowid, listed))
}

fn stored_thread(db: &Connection, id: &str) -> Result<Option<Kept>> {
    let mut statement = db.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM threads t {NO_CONTENTS} WHERE t.id = ?1"
    ))?;
    Ok(statement.query_row(params![id], read_stored).optional()?)
}

/// A thread's row, with its messages when they are kept and still current.
fn kept_row(db: &Connection, id: &str, view: Option<View>) -> Result<Option<Row>> {
    let mut statement = db.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM threads t LEFT JOIN contents c ON c.thread = t.rowid
         WHERE t.id = ?1"
    ))?;
    Ok(statement
        .query_row(params![id], |row| read_row(row, false, view))
        .optional()?
        .map(|(_, row)| row))
}

/// Whether `summary` differs from the thread as kept, with its messages, only by its
/// preview, and those are the very messages it has now: over IMAP a short preview is made
/// again later (`imap_mail`'s `fill_previews`), and a message never changes under its
/// Message-ID, but for a draft. Elsewhere, or when any message's id is not known, another
/// preview may be another text.
fn previewed_again(tx: &Transaction, summary: &Summary) -> Result<bool> {
    let ids = |ids: &mut dyn Iterator<Item = &str>| {
        let mut ids: Vec<_> = ids.map(mail::normal_message_id).collect();
        ids.sort_unstable();
        ids
    };
    let count = summary.message_count;
    let now = ids(&mut summary.message_ids.iter().map(String::as_str));
    let mut labels = summary
        .labels
        .iter()
        .chain(summary.message_labels.iter().flatten());
    let draft = labels.any(|label| label == "DRAFT");
    if draft || now.len() != count || now.contains(&None) {
        return Ok(false);
    }
    let kept: Option<Vec<u8>> = tx
        .prepare_cached(
            "SELECT c.data FROM threads t JOIN contents c ON c.thread = t.rowid
             WHERE t.id = ?1 AND t.timestamp_ms = ?2 AND c.message_count = ?3
               AND c.snippet <> ?4",
        )?
        .query_row(
            params![
                summary.id,
                summary.timestamp_ms,
                count as i64,
                summary.snippet
            ],
            |row| row.get(0),
        )
        .optional()?;
    let Some(kept) = kept else {
        return Ok(false);
    };
    // Its Done is the Archive folder: an IMAP server's, but Gmail's.
    if done_label(tx)?.as_deref() != Some("ARCHIVE") {
        return Ok(false);
    }
    let Ok(kept) = packed::messages::<Content>(&kept) else {
        return Ok(false);
    };
    let headers = std::iter::once(&kept.header)
        .chain(kept.earlier.iter().map(|m| &m.header))
        .chain(kept.aside.iter().map(|m| &m.header));
    Ok(ids(&mut headers.map(|h| h.message_id.as_str())) == now)
}

/// Keeps a thread's row (and, from Sent or Drafts, its recipient's name), and its search
/// entry. A kept content made for another snippet or message count goes: the thread
/// changed. So does one of a thread whose date moved with neither (a draft saved again,
/// or sent). One of the same messages under a better preview stays (`previewed_again`).
/// Its rowid.
///
/// The search entry is made again only when what it is made of changed (`INDEXED`, or a
/// kept content gone), or the thread has none: making it reads the thread's kept HTML,
/// every quoted reply in it, so doing it for each thread a page lists again unchanged
/// held the database for a minute on a big account. A change to how entries are made
/// (`index`, `Content::text_into`) indexes the kept threads again once, as
/// `QUOTES_INDEXED` does.
fn put_thread(tx: &Transaction, summary: &Summary, recipient: Option<(&str, &str)>) -> Result<i64> {
    let (rowid, out_of_date) = put_row(tx, summary, recipient)?;
    if out_of_date {
        index(tx, rowid)?;
    }
    Ok(rowid)
}

/// `put_thread`, but for the search entry: the row's id, and whether its entry is to be made
/// again (`index`). Statements here open savepoints, and at each one the search index writes
/// the words it was still gathering, so many rows go faster with their entries after them all.
fn put_row(
    tx: &Transaction,
    summary: &Summary,
    recipient: Option<(&str, &str)>,
) -> Result<(i64, bool)> {
    let before = indexed_of(tx, &summary.id)?;
    let previewed_again = previewed_again(tx, summary)?;
    if previewed_again {
        tx.prepare_cached(
            "UPDATE contents SET snippet = ?2
             WHERE thread = (SELECT rowid FROM threads WHERE id = ?1)",
        )?
        .execute(params![summary.id, summary.snippet])?;
    }
    // Prepared once and kept, as `place`'s are: a page listed or a selection changed runs
    // them for each of its threads.
    let mut changed = tx
        .prepare_cached(
            "DELETE FROM contents WHERE thread =
               (SELECT rowid FROM threads WHERE id = ?1 AND timestamp_ms <> ?2)",
        )?
        .execute(params![summary.id, summary.timestamp_ms])?
        > 0;
    // A message of it deleted: its files are not listed, and the others' are again once the
    // thread is read again.
    tx.prepare_cached(
        "DELETE FROM files WHERE thread =
           (SELECT rowid FROM threads WHERE id = ?1 AND message_count > ?2)",
    )?
    .execute(params![summary.id, summary.message_count as i64])?;
    lists::message_gone(tx, &summary.id, summary.message_count)?;
    let mut put = tx.prepare_cached(
        "INSERT INTO threads (id, sender, sender_address, brand_domain, recipient,
           recipient_address, subject, snippet, timestamp_ms, message_count, unread, starred,
           labels, message_labels, senders, fetched_ms, authenticity, attachments,
           invite, message_id, people, received_ms, arrived_ms, proof, urgent)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
           ?19, ?20, ?21, ?22, ?23, ?25, ?26)
         ON CONFLICT (id) DO UPDATE SET
           sender = excluded.sender, sender_address = excluded.sender_address,
           brand_domain = excluded.brand_domain, authenticity = excluded.authenticity,
           proof = excluded.proof, urgent = excluded.urgent,
           recipient = coalesce(excluded.recipient, recipient),
           recipient_address = coalesce(excluded.recipient_address, recipient_address),
           subject = excluded.subject, snippet = excluded.snippet,
           timestamp_ms = excluded.timestamp_ms, message_count = excluded.message_count,
           unread = excluded.unread, starred = excluded.starred, labels = excluded.labels,
           message_labels = excluded.message_labels, senders = excluded.senders,
           fetched_ms = excluded.fetched_ms,
           attachments = CASE
             WHEN excluded.timestamp_ms <> timestamp_ms
               OR excluded.message_count <> message_count THEN excluded.attachments
             WHEN attachments IS NOT NULL AND rowid IN (SELECT thread FROM contents)
               THEN attachments
             ELSE coalesce(excluded.attachments, attachments) END,
           invite = CASE
             WHEN excluded.timestamp_ms <> timestamp_ms
               OR excluded.message_count <> message_count THEN excluded.invite
             WHEN invite IS NOT NULL AND rowid IN (SELECT thread FROM contents) THEN invite
             ELSE coalesce(excluded.invite, invite) END,
           message_id = coalesce(excluded.message_id, message_id),
           people = coalesce(excluded.people, people),
           received_ms = CASE
             WHEN excluded.recipient IS NULL THEN excluded.received_ms
             ELSE coalesce(excluded.received_ms, received_ms) END,
           arrived_ms = CASE
             WHEN excluded.timestamp_ms <> timestamp_ms
               OR excluded.message_count <> message_count THEN excluded.arrived_ms
             ELSE coalesce(excluded.arrived_ms, arrived_ms) END,
           decrypted = CASE
             WHEN excluded.timestamp_ms <> timestamp_ms
               OR (excluded.snippet <> snippet AND NOT ?24)
               OR excluded.message_count <> message_count THEN NULL
             ELSE decrypted END
         RETURNING rowid",
    )?;
    let rowid: i64 = put.query_row(
        params![
            summary.id,
            summary.sender,
            summary.sender_address,
            summary.brand_domain,
            recipient.map(|r| r.0),
            recipient.map(|r| r.1),
            summary.subject,
            summary.snippet,
            summary.timestamp_ms,
            summary.message_count as i64,
            summary.unread,
            summary.starred,
            to_json(&summary.labels),
            to_json(&summary.message_labels),
            to_json(&summary.senders),
            now_ms(),
            authenticity_text(summary.authenticity),
            summary.has_attachments,
            summary.has_invite,
            summary
                .message_ids
                .last()
                .and_then(|id| mail::normal_message_id(id)),
            Some(mail::Cast::of(&summary.people))
                .filter(|cast| !cast.is_empty())
                .map(|cast| to_json(&cast)),
            summary.received_ms,
            summary.arrived_ms,
            previewed_again,
            proof_text(summary.proof),
            summary.urgent,
        ],
        |row| row.get(0),
    )?;
    changed |=
        tx.prepare_cached(
            "DELETE FROM contents WHERE thread = ?1 AND (snippet <> ?2 OR message_count <> ?3)",
        )?
        .execute(params![
            rowid,
            summary.snippet,
            summary.message_count as i64
        ])? > 0;
    // Each mailbox's by the time it shows there (`Summary::shown_ms`).
    tx.prepare_cached(
        "UPDATE members SET timestamp_ms = CASE
           WHEN (SELECT view FROM mailboxes WHERE name = members.mailbox) IN (?4, ?5, ?6)
             THEN ?2
           ELSE ?3 END
         WHERE thread = ?1",
    )?
    .execute(params![
        rowid,
        summary.timestamp_ms,
        summary.shown_ms(View::Inbox),
        View::Sent.number() as i64,
        View::Drafts.number() as i64,
        View::AllMail.number() as i64
    ])?;
    put_message_ids(tx, rowid, summary.message_ids.iter().map(String::as_str))?;
    let unindexed = || -> Result<bool> {
        Ok(tx
            .prepare_cached("SELECT 1 FROM search WHERE rowid = ?1")?
            .query_row(params![rowid], |_| Ok(()))
            .optional()?
            .is_none())
    };
    let out_of_date =
        changed || before.is_none() || before != indexed_of(tx, &summary.id)? || unindexed()?;
    Ok((rowid, out_of_date))
}

/// Lists a kept thread in every kept mailbox it belongs in, and in none it does not.
fn place(tx: &Transaction, rowid: i64, summary: &Summary, all: &[Mailbox]) -> Result<()> {
    let mut list = tx.prepare_cached(
        "INSERT INTO members (mailbox, thread, timestamp_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT DO UPDATE SET timestamp_ms = excluded.timestamp_ms",
    )?;
    let mut take_out =
        tx.prepare_cached("DELETE FROM members WHERE mailbox = ?1 AND thread = ?2")?;
    for kept in all {
        if kept.takes(summary) {
            list.execute(params![kept.name, rowid, summary.shown_ms(kept.view)])?;
        } else {
            take_out.execute(params![kept.name, rowid])?;
        }
    }
    Ok(())
}

fn delete_thread(tx: &Transaction, id: &str) -> Result<()> {
    if !mail::is_message_row(id) {
        delete_messages_of(tx, id, &std::collections::HashSet::new())?;
    }
    let rowid: Option<i64> = tx
        .query_row(
            "SELECT rowid FROM threads WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(rowid) = rowid {
        tx.execute("DELETE FROM search WHERE rowid = ?1", params![rowid])?;
        tx.execute("DELETE FROM threads WHERE rowid = ?1", params![rowid])?;
    }
    tx.execute("DELETE FROM listed WHERE id = ?1", params![id])?;
    Ok(())
}

/// `MailStore::forget_messages`, in a transaction.
pub(super) fn forget_messages_in(tx: &Transaction) -> Result<()> {
    let ids = {
        let mut statement =
            tx.prepare(&format!("SELECT id FROM threads WHERE {}", rows_of(true)))?;
        statement
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?
    };
    for id in ids {
        delete_thread(tx, &id)?;
    }
    for table in [
        "DELETE FROM members WHERE mailbox >= ?1 AND mailbox < ?2",
        "DELETE FROM mailboxes WHERE name >= ?1 AND name < ?2",
    ] {
        tx.execute(table, params![MESSAGES, past_prefix(MESSAGES)])?;
    }
    tx.execute("DELETE FROM state WHERE key = ?1", params![MESSAGES_DUE])?;
    Ok(())
}

/// The ids of a thread's kept message rows (`mail::message_row_id`).
fn messages_of(db: &Connection, thread: &str) -> Result<Vec<String>> {
    // Every message row of the thread starts so.
    let from = mail::message_row_id(thread, "");
    let to = past_prefix(&from);
    let mut statement = db.prepare_cached("SELECT id FROM threads WHERE id >= ?1 AND id < ?2")?;
    let ids = statement
        .query_map(params![from, to], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    // Not another thread's whose id starts with this one's and a colon.
    Ok(ids
        .into_iter()
        .filter(|id| mail::message_row(id).is_some_and(|(t, _)| t == thread))
        .collect())
}

/// Takes a thread's message rows out of the store, but those in `keep`.
fn delete_messages_of(
    tx: &Transaction,
    thread: &str,
    keep: &std::collections::HashSet<String>,
) -> Result<()> {
    for id in messages_of(tx, thread)? {
        if !keep.contains(&id) {
            delete_thread(tx, &id)?;
        }
    }
    Ok(())
}

/// What a thread's search entry is made of from its row (`index`), besides its kept
/// content: its subject, its people and its snippet. `put_thread` makes the entry again
/// when these change, so anything `index` reads from the row goes here.
const INDEXED: &str = "t.subject, t.sender || ' ' || t.sender_address || ' ' ||
    coalesce(t.recipient, '') || ' ' || coalesce(t.recipient_address, '') || ' ' || t.senders,
    t.snippet";

/// A kept thread's `INDEXED`, by its id. None when it is not kept.
fn indexed_of(tx: &Transaction, id: &str) -> Result<Option<(String, String, String)>> {
    Ok(tx
        .prepare_cached(&format!("SELECT {INDEXED} FROM threads t WHERE t.id = ?1"))?
        .query_row(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?)
}

/// Makes a thread's search entry again, from its row and what is kept of its messages.
fn index(tx: &Transaction, rowid: i64) -> Result<()> {
    #[allow(clippy::type_complexity)]
    let (row, data, html): ((String, String, String), Option<Vec<u8>>, Option<String>) = tx
        .prepare_cached(&format!(
            "SELECT {INDEXED}, c.data, c.html
             FROM threads t LEFT JOIN contents c ON c.thread = t.rowid WHERE t.rowid = ?1"
        ))?
        .query_row(params![rowid], |r| {
            Ok(((r.get(0)?, r.get(1)?, r.get(2)?), r.get(3)?, r.get(4)?))
        })?;
    let words = data
        .and_then(|data| packed::with_html::<Content>(&data, html).ok())
        .map(|(content, html)| Words::of(&content, html.as_deref()))
        .unwrap_or_default();
    put_entry(tx, rowid, row, &words)
}

/// What a thread's search entry has of its messages, beside what it has of its row
/// (`INDEXED`): made before the write that keeps them, as reading every quoted reply in
/// them takes a while.
#[derive(Default)]
struct Words {
    people: String,
    text: String,
    /// The Subject their encryption hid: found by it, as it is listed.
    subject: Option<String>,
}

impl Words {
    fn of(content: &Content, html: Option<&str>) -> Words {
        let mut words = Words {
            subject: content.protected_subject().map(String::from),
            ..Default::default()
        };
        content.text_into(&mut words.people, &mut words.text, html);
        words
    }
}

/// Keeps a thread's search entry, in place of what it had: its subject, its people (each
/// message's sender too, so that a `with:` search finds a thread they wrote to before its
/// last message) and its text. `row` is its `INDEXED`.
fn put_entry(
    tx: &Transaction,
    rowid: i64,
    (subject, mut people, mut text): (String, String, String),
    words: &Words,
) -> Result<()> {
    people.push_str(&words.people);
    text.push_str(&words.text);
    let subject = words.subject.as_ref().unwrap_or(&subject);
    tx.prepare_cached("DELETE FROM search WHERE rowid = ?1")?
        .execute(params![rowid])?;
    tx.prepare_cached("INSERT INTO search (rowid, subject, people, body) VALUES (?1, ?2, ?3, ?4)")?
        .execute(params![rowid, subject, people, text])?;
    Ok(())
}

/// A kept row as its messages are put beside it (`put_data`).
struct Target {
    rowid: i64,
    snippet: String,
    message_count: i64,
    timestamp_ms: i64,
    /// Whether it has messages kept, still current or not.
    kept: bool,
    /// Its `INDEXED`.
    indexed: (String, String, String),
}

/// The row messages kept for thread `id` go beside. None when it is not kept.
fn target(tx: &Transaction, id: &str) -> Result<Option<Target>> {
    Ok(tx
        .prepare_cached(&format!(
            "SELECT t.rowid, t.message_count, t.timestamp_ms,
               EXISTS (SELECT 1 FROM contents c WHERE c.thread = t.rowid), t.snippet, {INDEXED}
             FROM threads t WHERE t.id = ?1"
        ))?
        .query_row(params![id], |r| {
            Ok(Target {
                rowid: r.get(0)?,
                message_count: r.get::<_, i64>(1)?.max(0),
                timestamp_ms: r.get(2)?,
                kept: r.get(3)?,
                snippet: r.get(4)?,
                indexed: (r.get(5)?, r.get(6)?, r.get(7)?),
            })
        })
        .optional()?)
}

fn put_content(tx: &Transaction, id: &str, content: &Content, html: Option<&str>) -> Result<bool> {
    let Some(target) = target(tx, id)? else {
        return Ok(false);
    };
    let data = packed::pack(&serde_json::to_vec(content)?, html)?;
    let words = Words::of(content, html);
    put_data(tx, id, target, content, &data, &words)?;
    Ok(true)
}

/// Keeps a thread's messages beside its row: `data` is `content` and its HTML as they are
/// kept (`packed`).
fn put_data(
    tx: &Transaction,
    id: &str,
    target: Target,
    content: &Content,
    data: &[u8],
    words: &Words,
) -> Result<()> {
    let rowid = target.rowid;
    tx.prepare_cached(
        "INSERT INTO contents (thread, snippet, message_count, data, bytes, opened_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (thread) DO UPDATE SET snippet = excluded.snippet,
           message_count = excluded.message_count, data = excluded.data, html = NULL,
           bytes = excluded.bytes, opened_ms = excluded.opened_ms",
    )?
    .execute(params![
        rowid,
        target.snippet,
        target.message_count,
        data,
        data.len() as i64,
        now_ms()
    ])?;
    answers::forget(tx, rowid)?;
    let headers = std::iter::once(&content.header)
        .chain(content.earlier.iter().map(|e| &e.header))
        .chain(content.aside.iter().map(|e| &e.header));
    put_message_ids(tx, rowid, headers.map(|h| h.message_id.as_str()))?;
    // A message on its own is in its thread too, whose files are listed.
    if !mail::is_message_row(id) {
        files::put_files(tx, rowid, content)?;
        lists::put_lists(tx, rowid, content)?;
    }
    let (files, invite) = content.attached();
    let decrypted = content.decrypted().map(|d| to_json(&d));
    // Left alone when it says so already: the row is not written again for nothing.
    tx.prepare_cached(
        "UPDATE threads SET attachments = ?2, invite = ?3, decrypted = ?4
         WHERE rowid = ?1
           AND (attachments IS NOT ?2 OR invite IS NOT ?3 OR decrypted IS NOT ?4)",
    )?
    .execute(params![rowid, files, invite, decrypted])?;
    put_entry(tx, rowid, target.indexed, words)
}

fn get_value<T: serde::de::DeserializeOwned>(db: &Connection, key: &str) -> Result<Option<T>> {
    let text: Option<String> = db
        .prepare_cached("SELECT value FROM state WHERE key = ?1")?
        .query_row(params![key], |r| r.get(0))
        .optional()?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
}

fn set_value<T: Serialize>(tx: &Transaction, key: &str, value: &T) -> Result<()> {
    tx.execute(
        "INSERT INTO state (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, serde_json::to_string(value)?],
    )?;
    Ok(())
}

/// JSON for a column.
fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "[]".into())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// What a list shows of a thread's messages that only decrypting them told, kept with its
/// row: a page is read without its messages (`stored_page`), and the server's Subject and
/// snippet are the encrypted message's.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Decrypted {
    /// `Content::protected_subject`.
    subject: Option<String>,
    /// `Row::decrypted_preview`. `None` when some of its messages are set aside, as the
    /// latest one shown is then not the same in every mailbox.
    preview: Option<String>,
}

/// What a row has once its messages are fetched (`Row::fill`), as kept beside it.
#[derive(Serialize, Deserialize, Default)]
struct Content {
    participants: String,
    earlier: Vec<Earlier>,
    /// What the row it was kept from set aside (`Row::aside`): it is laid out again for the
    /// mailbox it is read into.
    #[serde(default)]
    aside: Vec<Earlier>,
    #[serde(default)]
    listed_in: Option<mail::Bin>,
    #[serde(default)]
    latest_sender: String,
    #[serde(default)]
    latest_snippet: String,
    body: Vec<Block>,
    reply: Option<(String, mail::ReplyTo)>,
    reply_all: Vec<String>,
    header: Header,
}

impl Content {
    fn of(row: &Row) -> Self {
        // Kept as it is laid out with what it sets aside put away (`Row::show_aside`).
        if row.showing_aside {
            let mut row = row.clone();
            row.show_aside(false);
            return Content::of(&row);
        }
        Content {
            participants: row.participants.clone(),
            earlier: row.earlier.to_vec(),
            aside: row.aside.to_vec(),
            listed_in: row.listed_in,
            latest_sender: row.latest_sender.clone(),
            latest_snippet: row.latest_snippet.clone(),
            body: row.body.to_vec(),
            reply: row.reply.clone(),
            reply_all: row.reply_all.clone(),
            header: row.header.clone(),
        }
    }

    fn fill(self, row: &mut Row) {
        row.participants = self.participants;
        row.earlier = self.earlier.into();
        row.body = self.body.into();
        row.reply = self.reply;
        row.reply_all = self.reply_all;
        row.header = self.header;
        // Laid out as it was kept: `Row::place` lays it out again for another mailbox.
        row.aside = self.aside.into();
        row.listed_in = self.listed_in;
        row.latest_sender = self.latest_sender;
        row.latest_snippet = self.latest_snippet;
        row.loaded = true;
        row.protect_subject();
    }

    /// Whether its messages have files attached, and an invitation, as the reader lists
    /// them (`mime`: never a picture the text shows, nor a signature): what the row's
    /// paperclip and `has:attachment` go by once its messages are kept, whatever the
    /// server guessed.
    fn attached(&self) -> (bool, bool) {
        let mut found = (false, false);
        let headers = std::iter::once(&self.header)
            .chain(self.earlier.iter().map(|m| &m.header))
            .chain(self.aside.iter().map(|m| &m.header));
        for file in headers.flat_map(|h| &h.attachments) {
            if mail::is_invite_file(&file.name, &file.mime) {
                found.1 = true;
            } else {
                found.0 = true;
            }
        }
        found
    }

    /// The Subject its messages' encryption hid, newest first (`Row::protect_subject`).
    fn protected_subject(&self) -> Option<&str> {
        std::iter::once(&self.header)
            .chain(self.earlier.iter().map(|m| &m.header))
            .find_map(|header| header.protected_subject.as_deref())
    }

    /// What a list shows of it that the server does not know, when anything.
    fn decrypted(&self) -> Option<Decrypted> {
        let subject = self.protected_subject().map(String::from);
        let preview = self
            .header
            .decrypted_from_openpgp()
            .then(|| self.latest_snippet.clone())
            .filter(|preview| !preview.is_empty() && self.aside.is_empty());
        (subject.is_some() || preview.is_some()).then_some(Decrypted { subject, preview })
    }

    /// Whether its messages are in Trash and Spam, and drafts, as the row's labels have them
    /// now: a message moved in or out since they were kept (a reply trashed after the rest)
    /// would be set aside where it is not, and a draft sent since (or kept before
    /// `Header::draft`) would show as what it is not. True when the labels do not say
    /// (`message_labels`).
    fn filed_as(&self, message_labels: &[Vec<String>]) -> bool {
        let key = |bin: Option<mail::Bin>, draft: bool| (bin.map_or(0, |bin| bin as u8 + 1), draft);
        let mut kept: Vec<(u8, bool)> = self
            .earlier
            .iter()
            .chain(&self.aside)
            .map(|m| &m.header)
            .chain([&self.header])
            .map(|header| key(header.bin, header.draft))
            .collect();
        let mut now: Vec<(u8, bool)> = message_labels
            .iter()
            .map(|labels| key(mail::Bin::of_labels(labels), mail::is_unsent(labels)))
            .collect();
        kept.sort_unstable();
        now.sort_unstable();
        kept.len() != now.len() || kept == now
    }

    /// Its people and text, for the search index.
    /// Its people and text, for the index. `html` is its latest message's (kept beside
    /// it). The quoted history Gmail-style replies wrap (`gmail_quote`), which the reader's
    /// blocks leave out, is read from each message's HTML, so a word only quoted is found.
    fn text_into(&self, people: &mut String, body: &mut String, html: Option<&str>) {
        let mut add_people = |header: &Header| {
            for person in std::iter::once(&header.from)
                .chain(&header.to)
                .chain(&header.cc)
            {
                people.push(' ');
                people.push_str(&person.name);
                people.push(' ');
                people.push_str(&person.address);
            }
        };
        add_people(&self.header);
        for earlier in &self.earlier {
            add_people(&earlier.header);
        }
        let blocks = self
            .body
            .iter()
            .chain(self.earlier.iter().flat_map(|e| &e.blocks));
        for block in blocks {
            body.push('\n');
            body.push_str(&block.text);
        }
        let pages = html
            .into_iter()
            .chain(self.earlier.iter().filter_map(|e| e.html.as_deref()));
        for page in pages.filter(|page| page.contains("gmail_quote")) {
            body.push('\n');
            body.push_str(&crate::signature::to_text(page));
        }
    }
}

/// Whether the kept mail can answer a search (`MailStore::search`): it has words to look up
/// in the index (a word, a phrase, `with:`, `from:`, `to:`, `cc:` or `subject:`), and none
/// it could only guess at (a word in an `OR` with other kinds of words), or no words and
/// only what each row says (`is:`, `in:`, `has:attachment`, `before:`, `after:`). People and
/// subjects may be in an `OR` with each other.
pub fn can_search(query: &Query) -> bool {
    kept_query(query).is_some()
}

/// Whether the kept mail answers a search whole, not only surely: words the index finds
/// (or leaves out), and nothing each row cannot settle for sure (`MailStore::search` drops
/// a row it cannot settle). When every message is kept, the servers add nothing.
pub fn answers_whole(query: &Query) -> bool {
    use crate::query::{Place, Term};
    // What each kept row settles for sure: its people (with its messages kept, as they all
    // are then), subject, flags, date and folders. Not Bcc (others' copies don't show it),
    // Trash, Spam or Done (the kept mail may not hold them), nor file names or Gmail words.
    // Files attached are settled by the messages kept (`Content::attached`).
    let settled = |term: &Term| match &term.what {
        What::In(place) => matches!(
            place,
            Place::Inbox | Place::Sent | Place::Drafts | Place::Named(_)
        ),
        What::Text(_)
        | What::Word(_)
        | What::From(_)
        | What::To(_)
        | What::Cc(_)
        | What::With(_)
        | What::Subject(_)
        | What::Is(_)
        | What::Since(_)
        | What::Before(_)
        | What::Attachment => true,
        _ => false,
    };
    can_search(query) && query.terms().all(settled)
}

/// What the kept mail is asked for a search: its words as `fts_query` has them, and the
/// rest for each row; with no words, a search of what each row settles alone (`is:`,
/// `in:`, `has:attachment`, `before:`, `after:`) reads the rows, newest first, only those
/// its own columns keep where a part says it in SQL, the rest settled by each. `None` when
/// the kept mail cannot answer it.
fn kept_query(query: &Query) -> Option<(Found, Query)> {
    use crate::query::{Flag, Place};
    if let Some((matching, rest)) = fts_query(query, &near::Near::default()) {
        let words = Found::Words {
            words: matching,
            named: Vec::new(),
        };
        return Some((words, rest));
    }
    // Anything else needs words to find its rows, or its messages to settle each, but
    // beside files attached, which are few.
    let settled = |term: &Term| match &term.what {
        What::In(place) => !matches!(place, Place::Done),
        What::Is(_) | What::Attachment | What::Since(_) | What::Before(_) => true,
        _ => false,
    };
    let files = query.groups.iter().any(|group| {
        matches!(
            group.0.as_slice(),
            [Term {
                what: What::Attachment,
                ..
            }]
        )
    });
    let words = query
        .terms()
        .any(|term| matches!(term.what, What::Text(_) | What::Word(_) | What::With(_)));
    // `in:anywhere` alone says where to look, not what to find.
    let anything = query
        .terms()
        .any(|term| !matches!(term.what, What::In(Place::Anywhere)));
    if query.groups.len() > SEARCH_WORDS
        || words
        || !anything
        || !(files || query.terms().all(settled))
    {
        return None;
    }
    let today = crate::query::today();
    let midnight = |when: &crate::query::When| {
        when.day(today)
            .map(|day| crate::query::midnight(day).saturating_mul(1000))
    };
    // A part alone in its group, as SQL on the row's own columns, said as `Query::matches`
    // says it.
    let sql = |term: &Term| -> Option<String> {
        let (yes, no) = match &term.what {
            What::Is(Flag::Unread) => ("unread = 1".into(), "unread = 0".into()),
            What::Is(Flag::Read) => ("unread = 0".into(), "unread = 1".into()),
            What::Is(Flag::Starred) => ("starred = 1".into(), "starred = 0".into()),
            What::Attachment => (
                "(attachments = 1 OR invite = 1)".into(),
                "attachments = 0 AND invite = 0".into(),
            ),
            What::In(place) => {
                let label = match place {
                    Place::Inbox => "INBOX",
                    Place::Sent => "SENT",
                    Place::Drafts => "DRAFT",
                    Place::Trash => "TRASH",
                    Place::Spam => "SPAM",
                    _ => return None,
                };
                let has =
                    format!("EXISTS (SELECT 1 FROM json_each(labels) WHERE value = '{label}')");
                (has.clone(), format!("NOT {has}"))
            }
            What::Since(when) => {
                let at = midnight(when)?;
                (
                    format!("timestamp_ms >= {at}"),
                    format!("timestamp_ms < {at}"),
                )
            }
            What::Before(when) => {
                let at = midnight(when)?;
                (
                    format!("timestamp_ms < {at}"),
                    format!("timestamp_ms >= {at}"),
                )
            }
            _ => return None,
        };
        Some(if term.not { no } else { yes })
    };
    let mut only = Vec::new();
    let mut rest = Query::default();
    for group in &query.groups {
        match group.0.as_slice() {
            [term] if let Some(sql) = sql(term) => only.push(sql),
            _ => rest.groups.push(group.clone()),
        }
    }
    Some((Found::Rows(only), rest))
}

/// What the kept mail reads for a search (`kept_query`): the rows its words find, or with
/// none, every row its SQL conditions keep.
#[derive(Clone)]
enum Found {
    /// An FTS5 query, and rows found beside it by the names of their files (`near`).
    Words {
        words: String,
        named: Vec<i64>,
    },
    Rows(Vec<String>),
}

/// An address without its last part, all the index is asked for: words starting as its end
/// does ("com") are in every email. Its rows are settled one by one.
fn before_its_end(address: &str) -> Option<&str> {
    if !address.contains('@') {
        return None;
    }
    let between = |c: char| c.is_ascii() && !c.is_ascii_alphanumeric();
    let before = &address[..address.trim_end().rfind(between)?];
    before.contains(char::is_alphanumeric).then_some(before)
}

/// An FTS5 query for a search's words, and the rest of the search, for each row found: each
/// word a quoted string (quotes doubled), any word starting so, all of them (`OR` between
/// words as typed, `NOT` before those left out); the people and subject words as words in
/// those columns, to narrow it (any of several in an `OR`). Never the words as syntax. `None`
/// when nothing narrows it (it would read every row) or a word sits in an `OR` with other
/// kinds. Each word is looked for with those `near` has beside it.
fn fts_query(query: &Query, near: &near::Near) -> Option<(String, Query)> {
    let quoted = |text: &str| format!("\"{}\"", text.replace('"', "\"\""));
    let word = |term: &Term| match &term.what {
        What::Text(text) if !term.not => Some(near.or(text, format!("{}*", quoted(text)))),
        // That word whole: not one it starts.
        What::Word(text) if !term.not => Some(quoted(text)),
        What::With(address) if !term.not => Some(format!("people : {}", quoted(address))),
        _ => None,
    };
    let narrowed = |term: &Term| {
        let (column, v) = match &term.what {
            _ if term.not => return None,
            What::From(v) | What::To(v) | What::Cc(v) => ("people", v),
            What::Subject(v) => ("subject", v),
            _ => return None,
        };
        let words = match before_its_end(v).filter(|_| column == "people") {
            Some(before) => quoted(before),
            None => near.or(v, format!("{}*", quoted(v))),
        };
        Some(format!("{column} : {words}"))
    };
    let mut all = Vec::new();
    let mut left_out = Vec::new();
    let mut rest = Query::default();
    if query.groups.len() > SEARCH_WORDS {
        return None;
    }
    for group in &query.groups {
        let words: Vec<String> = group.0.iter().filter_map(word).collect();
        if words.len() == group.0.len() {
            all.push(match words.as_slice() {
                [one] => one.clone(),
                _ => format!("({})", words.join(" OR ")),
            });
            continue;
        }
        match group.0.as_slice() {
            [
                Term {
                    not: true,
                    what: What::Text(text),
                },
            ] => {
                left_out.push(format!("{}*", quoted(text)));
                continue;
            }
            [
                Term {
                    not: true,
                    what: What::Word(text),
                },
            ] => {
                left_out.push(quoted(text));
                continue;
            }
            // Several of them: the rows any one finds.
            terms if terms.iter().all(|t| narrowed(t).is_some()) => {
                let mut columns: Vec<String> = Vec::new();
                for column in terms.iter().filter_map(narrowed) {
                    // To or Cc of the same person look in the same place.
                    if !columns.contains(&column) {
                        columns.push(column);
                    }
                }
                all.push(match columns.as_slice() {
                    [one] => one.clone(),
                    _ => format!("({})", columns.join(" OR ")),
                });
            }
            terms
                if terms
                    .iter()
                    .any(|t| matches!(t.what, What::Text(_) | What::Word(_))) =>
            {
                return None;
            }
            _ => {}
        }
        rest.groups.push(group.clone());
    }
    if all.is_empty() {
        return None;
    }
    // Written out: words side by side mean it too, but not beside a parenthesis.
    let mut matching = all.join(" AND ");
    for word in left_out {
        matching = format!("{matching} NOT {word}");
    }
    Some((matching, rest))
}

#[cfg(test)]
mod fill_tests;
#[cfg(test)]
mod overlap_tests;
#[cfg(test)]
mod tests;
