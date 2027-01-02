//! How the messages the fill read are kept: the same as ever in the store and its search
//! index, behind every other write, and never over a newer change.

use super::*;

fn reopen(db: Arc<MailStore>) -> Arc<MailStore> {
    let path = db.path().to_path_buf();
    db.close();
    drop(db);
    Arc::new(MailStore::open_at(&path, DbKey::from_bytes([3; 32])).unwrap())
}

/// The one-time marks and settings a store has.
fn state_keys(db: &MailStore) -> BTreeSet<String> {
    db.read(|c| {
        Ok(c.prepare("SELECT key FROM state")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    })
    .unwrap()
}

/// A listed thread's messages, as the fill reads them.
fn read_of(db: &MailStore, fake: &Fake, id: &str) -> Read {
    let listed = db.thread(id).unwrap().unwrap();
    let mut row = listed.clone();
    row.fill(fake.thread(id).unwrap());
    Read::of(id.into(), &listed, row).unwrap()
}

#[test]
fn a_new_or_cleared_store_has_no_files_left_to_settle() {
    let db = MailStore::temp();
    assert!(db.files_settled().unwrap(), "new");
    // One with mail kept before the index was, half settled, then cleared.
    db.write(|tx| {
        tx.execute("DELETE FROM state WHERE key = 'files_settled'", [])?;
        set_value(tx, "files_settled_to", &7)
    })
    .unwrap();
    let db = reopen(db);
    assert!(!db.files_settled().unwrap(), "never one that was there");
    db.clear_soon();
    assert!(db.files_settled().unwrap(), "cleared");
    assert!(!state_keys(&db).contains("files_settled_to"));
    remove_db(&db);
}

#[test]
fn mail_kept_after_a_clear_is_not_fetched_again_at_the_next_launch() {
    let db = MailStore::temp();
    let fake = inbox(1);
    page(&*fake, &db, View::Inbox, None, None, 10).unwrap();
    let new = MailStore::temp();
    let marks = state_keys(&new);
    remove_db(&new);
    assert!(marks.contains(HTML_LIMITS_RAISED), "{marks:?}");
    db.clear_soon();
    let left = state_keys(&db);
    assert!(marks.is_subset(&left), "{marks:?} {left:?}");
    assert!(!left.contains(HISTORY));
    page(&*fake, &db, View::Inbox, None, None, 10).unwrap();
    // No HTML: what the mark lets go of once.
    keep_with(&db, &fake, "t0", None);
    let db = reopen(db);
    assert!(db.thread("t0").unwrap().unwrap().loaded);
    remove_db(&db);
}

#[test]
fn a_draft_saved_again_while_the_fill_had_it_is_left_for_a_later_step() {
    let db = MailStore::temp();
    let fake = inbox(1);
    page(&*fake, &db, View::Inbox, None, None, 10).unwrap();
    let read = read_of(&db, &fake, "t0");
    // The same snippet and count, at another time: other text further down.
    let mut again = fake.threads.lock().unwrap()[0].clone();
    again.timestamp_ms += 1_000;
    db.write(move |tx| put_thread(tx, &again, None).map(|_| ()))
        .unwrap();
    db.keep_read(vec![read]).unwrap();
    assert!(!db.thread("t0").unwrap().unwrap().loaded);
    remove_db(&db);
}

/// Thread `t0` kept with its messages, then its row put again as `change` makes it, its date
/// and count the same. `imap`: from an IMAP server, not Gmail's. Whether its messages are
/// still kept, and what is found.
fn put_again(imap: bool, change: impl Fn(&mut Summary)) -> (bool, [usize; 2], Option<String>) {
    let db = MailStore::temp();
    let fake = inbox(1);
    fake.done_is_archive.store(imap, Ordering::SeqCst);
    fake.threads.lock().unwrap()[0].message_ids = vec!["<t0@example.com>".into()];
    page(&*fake, &db, View::Inbox, None, None, 10).unwrap();
    note_done(&*fake, &db).unwrap();
    db.keep_thread("t0", fake.thread("t0").unwrap()).unwrap();
    assert!(db.thread("t0").unwrap().unwrap().loaded);
    let mut again = fake.threads.lock().unwrap()[0].clone();
    change(&mut again);
    db.write(move |tx| {
        tx.execute(
            "UPDATE threads SET decrypted = '{\"subject\":\"Hidden\"}'",
            [],
        )?;
        put_thread(tx, &again, None).map(|_| ())
    })
    .unwrap();
    let row = db.thread("t0").unwrap().unwrap();
    assert_eq!(db.wanted(10).unwrap().is_empty(), row.loaded);
    let found = ["body", "wombat"].map(|word| db.typed(word, 10).unwrap().len());
    let decrypted = db
        .read(|db| Ok(db.query_row("SELECT decrypted FROM threads", [], |r| r.get(0))?))
        .unwrap();
    remove_db(&db);
    (row.loaded, found, decrypted)
}

#[test]
fn a_preview_made_again_costs_no_messages_and_is_found() {
    let (loaded, found, decrypted) = put_again(true, |row| row.snippet = "A wombat".into());
    assert!(loaded, "its text stays");
    assert_eq!(found, [1, 1], "by its text, and by its new preview");
    assert!(decrypted.is_some());
}

/// The date and the count stay the same in each: only the preview says it changed.
#[test]
fn a_conversation_that_changed_under_another_preview_lets_go_of_its_messages() {
    let preview = |row: &mut Summary| row.snippet = "A wombat".into();
    let let_go = |what: &str, imap: bool, change: &dyn Fn(&mut Summary)| {
        let (loaded, found, decrypted) = put_again(imap, |row| {
            preview(row);
            change(row);
        });
        assert!(!loaded && decrypted.is_none(), "{what}");
        assert_eq!(found, [0, 1], "{what}");
    };
    // Its date, count and Message-ID the same, as an editor may leave them.
    let_go("a draft edited", true, &|row| {
        row.labels = vec!["DRAFT".into()];
        row.message_labels = vec![row.labels.clone()];
    });
    let_go("a draft by its own labels alone", true, &|row| {
        row.message_labels = vec![vec!["DRAFT".into()]];
    });
    let_go("one message gone and another come", true, &|row| {
        row.message_ids = vec!["<other@example.com>".into()];
    });
    let_go("a message with no id", true, &|row| row.message_ids.clear());
    let_go("another provider's", false, &|_| {});
}

/// A write in the fill's lane that runs until the sender is told, once it has begun.
fn held_fill(db: &MailStore) -> (std::sync::mpsc::Sender<()>, Asked<()>) {
    held(db, Lane::Fill)
}

/// The same, in `lane`.
fn held(db: &MailStore, lane: Lane) -> (std::sync::mpsc::Sender<()>, Asked<()>) {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (begin, begun) = std::sync::mpsc::channel::<()>();
    let asked = db
        .ask(lane, move |_| {
            begin.send(()).ok();
            released.recv().ok();
            Ok(())
        })
        .unwrap();
    begun.recv().unwrap();
    (release, asked)
}

fn soon(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms)
}

const LONG: u64 = 20_000;

#[test]
fn reads_never_wait_for_the_fills_writes() {
    let db = MailStore::temp();
    let fake = inbox(2);
    page(&*fake, &db, View::Inbox, None, None, 10).unwrap();
    let (release, held) = held_fill(&db);
    let keeping = db.keep_read_soon(vec![read_of(&db, &fake, "t0")]).unwrap();
    // One running and one waiting: a read answers all the same, a quit does not.
    let asked = Instant::now();
    assert!(!db.thread("t0").unwrap().unwrap().loaded);
    assert!(asked.elapsed() < READ_WAIT / 2, "{:?}", asked.elapsed());
    assert!(!db.fill_written(soon(50)));
    assert!(!db.flush(soon(50)));
    release.send(()).unwrap();
    assert!(db.fill_written(soon(LONG)));
    held.wait().unwrap();
    assert!(db.thread("t0").unwrap().unwrap().loaded);
    assert_eq!(keeping.wait().unwrap(), 1);
    assert!(db.flush(soon(LONG)));
    remove_db(&db);
}

#[test]
fn reads_never_wait_while_the_space_of_cleared_mail_is_given_back() {
    let db = MailStore::temp();
    let fake = inbox(2);
    page(&*fake, &db, View::Inbox, None, None, 10).unwrap();
    let (release, held) = held(&db, Lane::Space);
    // One running: a read answers all the same, a quit does not.
    let asked = Instant::now();
    assert_eq!(db.counts().unwrap().0, 2);
    assert!(asked.elapsed() < READ_WAIT / 2, "{:?}", asked.elapsed());
    assert!(!db.flush(soon(50)));
    release.send(()).unwrap();
    held.wait().unwrap();
    assert!(db.flush(soon(LONG)));
    remove_db(&db);
}

#[test]
fn every_other_write_goes_before_the_fills() {
    let db = MailStore::temp();
    let fake = inbox(1);
    page(&*fake, &db, View::Inbox, None, None, 10).unwrap();
    let (release, _held) = held_fill(&db);
    let keeping = db.keep_read_soon(vec![read_of(&db, &fake, "t0")]).unwrap();
    // Handed over after it, and written before it.
    let (say, said) = std::sync::mpsc::channel();
    for _ in 0..2 {
        let say = say.clone();
        db.write_soon(move |tx| {
            let kept: i64 = tx.query_row("SELECT count(*) FROM contents", [], |r| r.get(0))?;
            say.send(kept)?;
            Ok(())
        });
    }
    release.send(()).unwrap();
    assert_eq!(keeping.wait().unwrap(), 1);
    assert_eq!([said.recv().unwrap(), said.recv().unwrap()], [0, 0]);
    remove_db(&db);
}

#[test]
fn what_the_fill_kept_late_never_undoes_a_newer_write() {
    let db = MailStore::temp();
    let fake = inbox(6);
    page(&*fake, &db, View::Inbox, None, None, 10).unwrap();
    let ids: Vec<String> = (0..6).map(|n| format!("t{n}")).collect();
    let reads = ids.iter().map(|id| read_of(&db, &fake, id)).collect();
    let mut opened = db.thread("t3").unwrap().unwrap();
    let (release, _held) = held_fill(&db);
    let keeping = db.keep_read_soon(reads).unwrap();
    // After it was handed over: one deleted, one replied to, one draft saved again, one
    // opened with newer text, one starred.
    db.write_soon(|tx| delete_thread(tx, "t0"));
    let summary = |n: usize| fake.threads.lock().unwrap()[n].clone();
    let (mut replied, mut saved) = (summary(1), summary(2));
    replied.snippet = "A reply".into();
    saved.timestamp_ms += 1_000;
    db.write_soon(move |tx| {
        put_thread(tx, &replied, None)?;
        put_thread(tx, &saved, None)?;
        Ok(())
    });
    let mut newer = fake.thread("t3").unwrap();
    newer[0].blocks[0].text = "Newer words".into();
    opened.fill(newer);
    db.keep_content_soon(opened);
    db.relabel_soon("t4", vec!["STARRED".into()], Vec::new());
    release.send(()).unwrap();
    assert_eq!(keeping.wait().unwrap(), 2, "t4 and t5");
    let loaded: Vec<Option<bool>> = db
        .threads(&ids)
        .unwrap()
        .into_iter()
        .map(|row| row.map(|row| row.loaded))
        .collect();
    let (no, yes) = (Some(false), Some(true));
    assert_eq!(loaded, [None, no, no, yes, yes, yes]);
    let row = |id: &str| db.thread(id).unwrap().unwrap();
    assert_eq!(row("t3").body[0].text, "Newer words");
    assert!(row("t4").starred);
    assert_eq!(ids_found(&db, "Body"), ["t4", "t5"]);
    // Cleared after it was handed over: nothing comes back.
    let (release, _held) = held_fill(&db);
    let keeping = db.keep_read_soon(vec![read_of(&db, &fake, "t1")]);
    db.clear_soon();
    release.send(()).unwrap();
    assert_eq!(keeping.unwrap().wait().unwrap(), 0);
    assert_eq!(db.counts().unwrap(), (0, 0));
    assert!(ids_found(&db, "t1").is_empty());
    remove_db(&db);
}

fn ids_found(db: &MailStore, typed: &str) -> Vec<String> {
    ids(&db.typed(typed, 100).unwrap())
}

#[test]
fn closing_writes_what_the_fill_handed_over_and_answers_what_comes_after() {
    let db = MailStore::temp();
    let fake = inbox(2);
    page(&*fake, &db, View::Inbox, None, None, 10).unwrap();
    let late = read_of(&db, &fake, "t1");
    let (release, _held) = held_fill(&db);
    let keeping = db.keep_read_soon(vec![read_of(&db, &fake, "t0")]).unwrap();
    db.write_soon(|tx| set_value(tx, "main", &1));
    let closing = {
        let db = db.clone();
        std::thread::spawn(move || db.close())
    };
    while !db.closed.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    assert!(db.keep_read(vec![late]).is_err(), "never waits for good");
    release.send(()).unwrap();
    closing.join().unwrap();
    assert_eq!(keeping.wait().unwrap(), 1);
    // Nothing is left that a quit would wait for.
    assert!(db.flush(Instant::now()) && db.fill_written(Instant::now()));
    let db = reopen(db);
    assert_eq!(db.value::<i32>("main").unwrap(), Some(1));
    let loaded = |id: &str| db.thread(id).unwrap().unwrap().loaded;
    assert!(loaded("t0") && !loaded("t1"));
    remove_db(&db);
}

#[test]
fn the_same_thread_read_twice_is_kept_once_and_nothing_read_is_no_write() {
    let db = MailStore::temp();
    let fake = inbox(1);
    page(&*fake, &db, View::Inbox, None, None, 10).unwrap();
    let twice = vec![read_of(&db, &fake, "t0"), read_of(&db, &fake, "t0")];
    let handed = db.lanes.handed(Lane::Fill);
    assert_eq!(db.keep_read(Vec::new()).unwrap(), 0);
    assert_eq!(db.lanes.handed(Lane::Fill), handed);
    assert_eq!(db.keep_read(twice).unwrap(), 1);
    remove_db(&db);
}

#[test]
fn the_fills_questions_are_answered_as_one_by_one() {
    let db = MailStore::temp();
    let fake = messages();
    for n in 0..30 {
        fake.add_message(&format!("m{n}"), "one", &["INBOX"], now_ms() - DAY - n);
    }
    let same = || {
        let (told, counted) = (backfill_progress(&db).unwrap(), db.fill_counted().unwrap());
        let listed = db.fill_listed().unwrap();
        assert_eq!(counted.listed, listed);
        assert_eq!(
            (told.listed, told.messages_listed, told.oldest_ms, told.done),
            (
                listed.listed,
                listed.messages_listed,
                listed.oldest_ms,
                counted.done()
            )
        );
        assert_eq!(
            [
                told.threads,
                told.messages,
                told.with_messages,
                told.without_messages
            ],
            [
                counted.threads,
                counted.messages,
                counted.with_messages,
                counted.without_messages
            ]
        );
        told
    };
    assert!(!same().listed);
    messages_page(&*fake, &db, View::Inbox, None, None, 5).unwrap();
    let mut wants = Vec::new();
    loop {
        let step = backfill_step(&*fake, &db).unwrap();
        let without = same().without_messages as usize;
        let wanted = db.wanted(usize::MAX).unwrap();
        assert_eq!(wanted.len(), without);
        assert_eq!(db.wanted(3).unwrap(), wanted[..wanted.len().min(3)]);
        wants.push(without);
        if step == Step::Done {
            break;
        }
    }
    assert!(wants.iter().any(|n| *n > 10) && wants.last() == Some(&0));
    // Each thread's row, in the order asked, with none for one not kept.
    let asked: Vec<String> = ["m7", "nothing", "m2", "m7"].map(String::from).into();
    let rows = db.threads(&asked).unwrap();
    let json = |row: &Option<Row>| serde_json::to_value(row).unwrap();
    assert!(rows[0].as_ref().unwrap().loaded && rows[1].is_none());
    for (id, row) in asked.iter().zip(&rows) {
        assert_eq!(json(row), json(&db.thread(id).unwrap()), "{id}");
    }
    remove_db(&db);
}

#[test]
fn the_writers_settings_are_sqlites_own_until_measured_otherwise() {
    let db = MailStore::temp();
    let of_reader = |pragma: &str| -> i64 {
        db.read(|c| Ok(c.pragma_query_value(None, pragma, |r| r.get(0))?))
            .unwrap()
    };
    assert_eq!(of_reader("cache_size"), WRITER_CACHE);
    assert_eq!(of_reader("wal_autocheckpoint"), CHECKPOINT_PAGES);
    let of_search = |db: &MailStore, option: &'static str| -> Option<i64> {
        db.read(move |c| {
            let sql = "SELECT v FROM search_config WHERE k = ?1";
            Ok(c.query_row(sql, [option], |r| r.get(0)).optional()?)
        })
        .unwrap()
    };
    assert_eq!(of_search(&db, "automerge"), None, "FTS5's own, not written");
    assert_eq!(of_search(&db, "hashsize"), Some(SEARCH_HASH));
    assert_eq!(of_search(&db, "deletemerge"), Some(SEARCH_DELETE_MERGE));
    db.write(|tx| {
        tx.execute_batch(
            "INSERT INTO search (search, rank) VALUES ('automerge', 9);
             DELETE FROM search_config WHERE k IN ('hashsize', 'deletemerge');",
        )?;
        Ok(())
    })
    .unwrap();
    // As a crash while it was set otherwise leaves it, and as a file made before it was set.
    let db = reopen(db);
    assert_eq!(of_search(&db, "automerge"), Some(SEARCH_AUTOMERGE));
    assert_eq!(of_search(&db, "hashsize"), Some(SEARCH_HASH));
    assert_eq!(of_search(&db, "deletemerge"), Some(SEARCH_DELETE_MERGE));
    remove_db(&db);
}

/// How messages were kept through 0.1.132, word for word: read back from what was just
/// written and indexed from that. What is kept now is held against it.
mod before {
    use super::*;

    pub fn put_read(
        tx: &Transaction,
        id: &str,
        listed: &Row,
        content: &Content,
        data: &[u8],
        html: Option<&str>,
    ) -> Result<()> {
        let as_listed = kept_row(tx, id, None)?.is_some_and(|row| {
            !row.loaded
                && row.snippet == listed.snippet
                && row.message_count == listed.message_count
        });
        if as_listed {
            put_data(tx, id, content, data, html)?;
        }
        Ok(())
    }

    fn put_data(
        tx: &Transaction,
        id: &str,
        content: &Content,
        data: &[u8],
        html: Option<&str>,
    ) -> Result<bool> {
        let Some(kept) = stored_thread(tx, id)? else {
            return Ok(false);
        };
        let bytes = data.len() + html.map_or(0, str::len);
        tx.execute(
            "INSERT INTO contents (thread, snippet, message_count, data, html, bytes, opened_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (thread) DO UPDATE SET snippet = excluded.snippet,
               message_count = excluded.message_count, data = excluded.data, html = excluded.html,
               bytes = excluded.bytes, opened_ms = excluded.opened_ms",
            params![
                kept.rowid,
                kept.summary.snippet,
                kept.summary.message_count as i64,
                data,
                html,
                bytes as i64,
                now_ms()
            ],
        )?;
        let headers = std::iter::once(&content.header)
            .chain(content.earlier.iter().map(|e| &e.header))
            .chain(content.aside.iter().map(|e| &e.header));
        put_message_ids(tx, kept.rowid, headers.map(|h| h.message_id.as_str()))?;
        put_decrypted(tx, kept.rowid, content)?;
        if !mail::is_message_row(id) {
            files::put_files(tx, kept.rowid, content)?;
            lists::put_lists(tx, kept.rowid, content)?;
        }
        let (files, invite) = content.attached();
        tx.execute(
            "UPDATE threads SET attachments = ?2, invite = ?3 WHERE rowid = ?1",
            params![kept.rowid, files, invite],
        )?;
        index(tx, kept.rowid)?;
        Ok(true)
    }

    fn index(tx: &Transaction, rowid: i64) -> Result<()> {
        #[allow(clippy::type_complexity)]
        let (subject, people, snippet, data, html): (
            String,
            String,
            String,
            Option<Vec<u8>>,
            Option<String>,
        ) = tx.query_row(
            &format!(
                "SELECT {INDEXED}, c.data, c.html
                 FROM threads t LEFT JOIN contents c ON c.thread = t.rowid WHERE t.rowid = ?1"
            ),
            params![rowid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        let mut people = people;
        let mut body = snippet;
        let mut subject = subject;
        if let Some(content) = data.and_then(|d| packed::messages::<Content>(&d).ok()) {
            content.text_into(&mut people, &mut body, html.as_deref());
            if let Some(protected) = content.protected_subject() {
                subject = protected.to_string();
            }
        }
        tx.execute("DELETE FROM search WHERE rowid = ?1", params![rowid])?;
        tx.execute(
            "INSERT INTO search (rowid, subject, people, body) VALUES (?1, ?2, ?3, ?4)",
            params![rowid, subject, people, body],
        )?;
        Ok(())
    }
}

/// Everything the store has, but when it was written: each table's rows, and every word of
/// the search index with where it is.
fn everything(db: &MailStore) -> Vec<String> {
    db.write(|tx| {
        tx.execute_batch(
            "CREATE VIRTUAL TABLE temp.words USING fts5vocab(main, search, instance);",
        )?;
        let mut all = Vec::new();
        for table in [
            "threads",
            "contents",
            "members",
            "mailboxes",
            "files",
            "lists",
            "message_ids",
            // Not when each began to count openings.
            "state WHERE key <> 'opens_since'",
            "listed",
            "temp.words",
        ] {
            let mut statement = tx.prepare(&format!("SELECT * FROM {table}"))?;
            let columns: Vec<String> = statement.column_names().map(|c| c.to_string()).collect();
            let mut rows = statement.query([])?;
            let mut lines = Vec::new();
            while let Some(row) = rows.next()? {
                let mut line = table.to_string();
                for (n, column) in columns.iter().enumerate() {
                    if !["fetched_ms", "opened_ms", "listed_ms"].contains(&column.as_str()) {
                        line += &format!("|{column}={:?}", row.get_ref(n)?);
                    }
                }
                lines.push(line);
            }
            lines.sort();
            all.append(&mut lines);
        }
        tx.execute_batch("DROP TABLE temp.words")?;
        Ok(all)
    })
    .unwrap()
}

/// How many messages of thread `n` of `every_shape` there are, and whether message `m` is in
/// Trash: set aside.
fn shape(n: usize) -> (usize, impl Fn(usize) -> bool) {
    let messages = 1 + n % 4;
    (messages, move |m| n % 5 == 3 && m == 0 && messages > 1)
}

/// `count` threads of every shape a thread is kept in (`shaped`).
fn every_shape(count: usize) -> Arc<Fake> {
    let fake = Fake::new("me@example.com");
    for n in 0..count {
        let id = format!("t{n}");
        let mut summary = Fake::thread(&id, &["INBOX"], now_ms() - DAY - n as i64 * 1_000);
        let (messages, binned) = shape(n);
        summary.message_count = messages;
        summary.message_labels = (0..messages)
            .map(|m| vec![if binned(m) { "TRASH" } else { "INBOX" }.to_string()])
            .collect();
        if n % 7 == 2 {
            summary.subject = "Ünïcode \"quoted\" 件名 🎉 it''s".into();
            summary.sender = "Zoë \u{0} O'Hara".into();
        }
        fake.add(summary);
    }
    fake
}

/// The messages of thread `n` of `every_shape`.
fn shaped(fake: &Fake, n: usize) -> Vec<mail::Message> {
    use crate::mail::{Attachment, Bin, Person};
    use crate::protection::{Encryption, Scheme, Security};
    let id = format!("t{n}");
    let (messages, binned) = shape(n);
    (0..messages)
        .map(|m| {
            let mut message = fake.thread(&id).unwrap().remove(0);
            let word = format!("word{n}x{m}");
            message.key = format!("{id}-{m}");
            message.message_id = format!("<{id}.{m}@example.com>");
            message.timestamp_ms += m as i64 - messages as i64;
            message.from = Person {
                name: format!("Writer {word}"),
                address: format!("{word}@example.org"),
            };
            message.cc = vec![Person {
                name: "Ça \u{0} va".into(),
                address: format!("cc{n}@example.org"),
            }];
            message.blocks[0].text = format!("Text {word} straße \u{0} 你好 \u{feff}\t😀\n{n}");
            message.bin = binned(m).then_some(Bin::Trash);
            message.unsubscribe = n
                .is_multiple_of(2)
                .then(|| format!("https://list.example/{word}"));
            message.html = match n % 3 {
                0 => None,
                1 => Some(format!("<p>Shown {word}</p>")),
                _ => Some(format!(
                    "<p>Shown</p><div class='gmail_quote'><blockquote>quoted{word} &amp; \
                         <b>bo</b>ld</blockquote></div>"
                )),
            };
            if n % 4 == 1 {
                message.attachments = ["plan.pdf", "invite.ics"]
                    .iter()
                    .take(1 + n % 2 * (m + 1))
                    .map(|name| Attachment {
                        message_id: message.key.clone(),
                        attachment_id: format!("{m}"),
                        name: name.to_string(),
                        mime: "text/calendar".into(),
                        size: 9 + m as u64,
                        rfc_message_id: Some(message.message_id.clone()),
                    })
                    .collect();
            }
            if n % 6 == 5 {
                message.security = Security {
                    scheme: Scheme::OpenPgp,
                    encryption: Encryption::Decrypted,
                    ..Default::default()
                };
                message.protected_subject = Some(format!("Hidden {word}"));
            }
            message
        })
        .collect()
}

#[test]
fn messages_are_kept_and_found_exactly_as_before() {
    const THREADS: usize = 60;
    let fake = every_shape(THREADS);
    let [was, now, opened] = [(); 3].map(|()| {
        let db = MailStore::temp();
        page(&*fake, &db, View::Inbox, None, None, 100).unwrap();
        // Some with messages kept for another snippet, still there.
        db.write(|tx| {
            tx.execute(
                "INSERT INTO contents (thread, snippet, message_count, data, bytes, opened_ms)
                 SELECT rowid, 'Older', 1, CAST('{}' AS BLOB), 2, 0 FROM threads WHERE rowid % 9 = 4",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        db
    });
    assert_eq!(everything(&was), everything(&now));
    let filled = |db: &MailStore, id: &str, messages: Vec<mail::Message>| {
        let listed = db.thread(id).unwrap().unwrap();
        let mut row = listed.clone();
        row.fill(messages);
        (listed, row)
    };
    // Twice: the second time once each thread changed, with other words and fewer files. A
    // new snippet lets go of what was kept; a move to Trash leaves it, no longer current.
    for round in 0..2 {
        for (n, db) in (0..THREADS).flat_map(|n| [(n, &was), (n, &now), (n, &opened)]) {
            let id = format!("t{n}");
            if round == 1 && n % 2 == 1 {
                db.relabel(&id, &["TRASH"], &[]).unwrap();
            } else if round == 1 {
                db.write(move |tx| {
                    let mut summary = stored_thread(tx, &id)?.unwrap().summary;
                    summary.snippet.push_str(" replied");
                    put_thread(tx, &summary, None).map(|_| ())
                })
                .unwrap();
            }
        }
        let mut reads = Vec::new();
        for n in 0..THREADS {
            let id = &format!("t{n}");
            let messages = || {
                let mut messages = shaped(&fake, n);
                if round == 1 {
                    messages[0].blocks[0].text.push_str(" again");
                    messages[0].attachments.clear();
                }
                messages
            };
            let (listed, row) = filled(&was, id, messages());
            let (name, content, html) = (id.clone(), Content::of(&row), row.html.clone());
            let data = serde_json::to_vec(&content).unwrap();
            was.write(move |tx| {
                before::put_read(tx, &name, &listed, &content, &data, html.as_deref())
            })
            .unwrap();
            let (listed, row) = filled(&now, id, messages());
            reads.push(Read::of(id.clone(), &listed, row).unwrap());
            let (_, row) = filled(&opened, id, messages());
            assert!(opened.keep_content(&row).unwrap());
        }
        // Not in the order of their rows.
        reads.reverse();
        reads.rotate_left(17);
        assert_eq!(now.keep_read(reads).unwrap(), THREADS);
        // The same but for how the messages are packed.
        now.write(packed::as_before).unwrap();
        opened.write(packed::as_before).unwrap();
        let (was, now, opened) = (everything(&was), everything(&now), everything(&opened));
        assert!(
            was.iter()
                .filter(|line| line.starts_with("temp.words"))
                .count()
                > 1_000
        );
        for (was, now) in was.iter().zip(&now) {
            assert_eq!(was, now);
        }
        assert_eq!((was.len(), &was), (now.len(), &opened));
    }
    for typed in [
        "word7x1",
        "quotedword5x0",
        "strasse",
        "straße",
        "你好",
        "hidden",
        "Subject",
        "Ünïcode",
        "bold",
        "writer -shown",
        "subject:hidden",
        "from:word3x2",
        "with:cc8@example.org",
        "has:attachment",
        "snippet OR hidden",
        "nothing",
    ] {
        assert_eq!(ids_found(&was, typed), ids_found(&now, typed), "{typed}");
    }
    assert_eq!(ids_found(&now, "quotedword5x0"), ["t5"]);
    assert_eq!(ids_found(&now, "subject:hidden").len(), 10);
    // An entry made again from what is kept is the one that was made before the write.
    let kept = everything(&now);
    now.write(|tx| {
        let rows: Vec<i64> = tx
            .prepare("SELECT rowid FROM threads")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter().try_for_each(|rowid| index(tx, rowid))
    })
    .unwrap();
    assert_eq!(kept, everything(&now));
    for db in [was, now, opened] {
        remove_db(&db);
    }
}

#[test]
fn a_listed_page_is_put_in_the_search_index_in_one_go() {
    let db = MailStore::temp();
    let fake = Fake::new("me@example.com");
    for k in 0..40 {
        fake.add(Fake::thread(
            &format!("t{k}"),
            &["INBOX"],
            now_ms() - k * 60_000,
        ));
    }
    backfill_step(&*fake, &db).unwrap();
    // One segment: a statement between two entries would begin another.
    let segments: i64 = db
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(DISTINCT id >> 37) FROM search_data WHERE id > 10",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(segments, 1);
    let found: i64 = db
        .read(|db| Ok(db.query_row("SELECT count(*) FROM search", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(found, 40);
    remove_db(&db);
}
