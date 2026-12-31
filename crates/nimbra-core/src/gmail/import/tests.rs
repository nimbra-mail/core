//! A message put under a label from another account (`Provider::import_message`), against
//! a scripted Gmail.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::json;

use super::super::{Client, Config};
use crate::fetching::serve::{Asked, Reply, Server};
use crate::mail::{Carried, NoMessageId};

/// One message Gmail keeps.
#[derive(Clone)]
struct Mail {
    id: String,
    thread: String,
    labels: Vec<String>,
    raw: Vec<u8>,
}

/// What the scripted Gmail keeps, and how it answers an insert.
#[derive(Default)]
struct Kept {
    mail: Vec<Mail>,
    /// Every insert as it was asked: its query, and its metadata.
    inserts: Vec<(HashMap<String, String>, serde_json::Value)>,
    /// The next insert is kept, but its answer cannot be read.
    lose_answer: bool,
    /// An insert that names a thread is refused with this code: 400 as for another subject,
    /// 404 as for a thread deleted since.
    refuse_threads: Option<u16>,
    /// The search finds nothing put there since, as Gmail's for a while.
    search_behind: bool,
    /// What `history` answers.
    history: serde_json::Value,
}

impl Kept {
    fn add(&mut self, thread: Option<&str>, labels: &[&str], raw: &str) -> Mail {
        let n = self.mail.len() + 1;
        let mail = Mail {
            id: format!("m{n}"),
            thread: thread.map_or(format!("t{n}"), str::to_string),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            raw: raw.as_bytes().to_vec(),
        };
        self.mail.push(mail.clone());
        mail
    }
}

fn shown(mail: &Mail) -> serde_json::Value {
    json!({ "id": mail.id, "threadId": mail.thread, "labelIds": mail.labels })
}

/// The scripted Gmail's answer to one request.
fn answer(kept: &Mutex<Kept>, asked: &Asked) -> Option<Reply> {
    let url = url::Url::parse(&format!("https://gmail.test{}", asked.path)).ok()?;
    let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
    let mut kept = kept.lock().unwrap();
    let path = url.path();
    let method = asked.method.as_str();
    if (method, path) == ("POST", "/token") {
        return Some(Reply::json(
            200,
            &json!({"access_token": "fresh", "expires_in": 3600}),
        ));
    }
    if (method, path) == ("POST", "/upload/gmail/v1/users/me/messages") {
        // Two parts: the metadata, then the message as it is.
        let body = String::from_utf8_lossy(&asked.body).into_owned();
        let boundary = body.lines().next().unwrap_or_default().to_string();
        let mut parts = body.split(&boundary).skip(1);
        let part = |text: &str| {
            text.split_once("\r\n\r\n")
                .map(|(_, rest)| rest.to_string())
        };
        let metadata: serde_json::Value = serde_json::from_str(&part(parts.next()?)?).ok()?;
        let raw = part(parts.next()?)?;
        let raw = raw.strip_suffix("\r\n").unwrap_or(&raw).to_string();
        kept.inserts.push((query, metadata.clone()));
        if metadata.get("threadId").is_some()
            && let Some(code) = kept.refuse_threads
        {
            return Some(Reply::json(
                code,
                &json!({"error": {"message": "Invalid thread_id value"}}),
            ));
        }
        let labels: Vec<String> = serde_json::from_value(metadata["labelIds"].clone()).ok()?;
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let mail = kept.add(metadata["threadId"].as_str(), &labels, &raw);
        if std::mem::take(&mut kept.lose_answer) {
            return Some(Reply::ok("not what was asked for"));
        }
        return Some(Reply::json(200, &shown(&mail)));
    }
    let rest = path.strip_prefix("/gmail/v1/users/me/")?;
    match (method, rest) {
        ("GET", "messages") => {
            let wanted = format!("<{}>", query.get("q")?.strip_prefix("rfc822msgid:")?);
            let known = if kept.search_behind {
                0
            } else {
                kept.mail.len()
            };
            let found: Vec<_> = (kept.mail[..known].iter())
                .filter(|mail| !mail.labels.iter().any(|l| l == "TRASH" || l == "SPAM"))
                .filter(|mail| {
                    crate::mime::headers(&mail.raw).is_some_and(|head| head.message_id == wanted)
                })
                .map(|mail| json!({ "id": mail.id, "threadId": mail.thread }))
                .collect();
            Some(Reply::json(200, &json!({ "messages": found })))
        }
        ("GET", "history") => Some(Reply::json(200, &kept.history)),
        ("GET", _) => {
            let mail = kept
                .mail
                .iter()
                .find(|m| rest == format!("messages/{}", m.id))?;
            Some(match query.get("format").map(String::as_str) {
                Some("raw") => {
                    Reply::json(200, &json!({ "raw": URL_SAFE_NO_PAD.encode(&mail.raw) }))
                }
                _ => Reply::json(200, &shown(mail)),
            })
        }
        ("POST", _) => {
            let id = rest.strip_prefix("messages/")?.strip_suffix("/modify")?;
            let add: Vec<String> =
                serde_json::from_value(asked.json()["addLabelIds"].clone()).ok()?;
            let mail = kept.mail.iter_mut().find(|m| m.id == id)?;
            mail.labels.extend(add);
            Some(Reply::json(200, &shown(mail)))
        }
        _ => None,
    }
}

/// A scripted Gmail, what it keeps, and a client of it.
fn gmail() -> (Server, Arc<Mutex<Kept>>, Client) {
    crate::testing::keychain_in_memory();
    let server = Server::start(&["oauth2.googleapis.com", "gmail.googleapis.com"]);
    let kept: Arc<Mutex<Kept>> = Arc::default();
    let seen = kept.clone();
    server.handle(move |asked| answer(&seen, asked));
    let client = Client::new(Config::new("id", None).unwrap(), "r".into(), "imp1".into());
    (server, kept, client)
}

fn message(id: &str, subject: &str, extra: &str, body: &str) -> String {
    format!(
        "Message-ID: <{id}>\r\nFrom: Cy <cy@far.test>\r\nTo: you@far.test\r\nSubject: {subject}\r\nDate: Thu, 3 Dec 2026 10:00:00 +0000\r\n{extra}MIME-Version: 1.0\r\nContent-Type: text/plain; charset=UTF-8\r\n\r\n{body}\r\n"
    )
}

fn raw() -> String {
    message("q1@far.test", "Quote", "", "As agreed.")
}

/// Read and starred.
fn was() -> Carried {
    Carried {
        unread: false,
        starred: true,
        received_ms: Some(1_700_000_000_000),
    }
}

const WORK: &str = "Label_7";

#[test]
fn a_message_is_put_under_the_label_with_what_it_keeps() {
    let (_server, kept, client) = gmail();
    let row = client
        .import_message(raw().as_bytes(), WORK, &was())
        .unwrap();
    let kept = kept.lock().unwrap();
    let [mail] = kept.mail.as_slice() else {
        panic!("one message");
    };
    assert_eq!(mail.raw, raw().as_bytes());
    assert_eq!(mail.labels, [WORK, "STARRED"]);
    assert_eq!(row, crate::mail::message_row_id(&mail.thread, &mail.id));
    // Dated by its own Date header, and in no thread: it answers nothing.
    let (query, metadata) = &kept.inserts[0];
    assert_eq!(query["internalDateSource"], "dateHeader");
    assert_eq!(query["uploadType"], "multipart");
    assert!(metadata.get("threadId").is_none());
}

#[test]
fn an_unread_message_goes_to_the_inbox_unread() {
    let (_server, kept, client) = gmail();
    let unread = Carried {
        unread: true,
        ..Carried::default()
    };
    client
        .import_message(raw().as_bytes(), "INBOX", &unread)
        .unwrap();
    assert_eq!(kept.lock().unwrap().mail[0].labels, ["INBOX", "UNREAD"]);
}

#[test]
fn asked_twice_it_is_there_once() {
    let (_server, kept, client) = gmail();
    let first = client
        .import_message(raw().as_bytes(), WORK, &was())
        .unwrap();
    let again = client
        .import_message(raw().as_bytes(), WORK, &was())
        .unwrap();
    assert_eq!(first, again);
    assert_eq!(kept.lock().unwrap().mail.len(), 1);
    assert_eq!(kept.lock().unwrap().inserts.len(), 1);
}

#[test]
fn the_same_message_under_another_label_gets_this_one_too() {
    let (_server, kept, client) = gmail();
    let there = kept.lock().unwrap().add(None, &["INBOX", "UNREAD"], &raw());
    let row = client
        .import_message(raw().as_bytes(), WORK, &was())
        .unwrap();
    assert_eq!(row, crate::mail::message_row_id(&there.thread, &there.id));
    let kept = kept.lock().unwrap();
    assert!(kept.inserts.is_empty());
    // It stays as it was, unread too.
    assert_eq!(kept.mail[0].labels, ["INBOX", "UNREAD", WORK]);
}

#[test]
fn another_message_with_the_same_message_id_or_one_in_trash_does_not_count() {
    let (_server, kept, client) = gmail();
    let other = message("q1@far.test", "Quote", "", "Something else.");
    kept.lock().unwrap().add(None, &["INBOX"], &other);
    kept.lock().unwrap().add(None, &["TRASH"], &raw());
    client
        .import_message(raw().as_bytes(), WORK, &was())
        .unwrap();
    let kept = kept.lock().unwrap();
    assert_eq!(kept.mail.len(), 3);
    assert_eq!(kept.mail[0].labels, ["INBOX"]);
    assert_eq!(kept.mail[1].labels, ["TRASH"]);
}

#[test]
fn a_reply_joins_the_conversation_of_the_message_it_answers() {
    let (_server, kept, client) = gmail();
    let first = client
        .import_message(raw().as_bytes(), WORK, &was())
        .unwrap();
    let reply = message(
        "q2@far.test",
        "Re: Quote",
        "In-Reply-To: <q1@far.test>\r\nReferences: <q0@far.test> <q1@far.test>\r\n",
        "And the rest.",
    );
    let second = client
        .import_message(reply.as_bytes(), WORK, &was())
        .unwrap();
    assert_eq!(
        crate::mail::thread_of_row(&second),
        crate::mail::thread_of_row(&first)
    );
    // A thread Gmail will not take it into, or deleted since: it is kept on its own.
    for (code, id) in [(400, "q3@far.test"), (404, "q4@far.test")] {
        kept.lock().unwrap().refuse_threads = Some(code);
        let other = reply.replace("q2@far.test", id);
        let alone = client
            .import_message(other.as_bytes(), WORK, &was())
            .unwrap();
        assert_ne!(
            crate::mail::thread_of_row(&alone),
            crate::mail::thread_of_row(&first)
        );
    }
    assert_eq!(kept.lock().unwrap().mail.len(), 4);
}

#[test]
fn a_conversation_put_at_once_stays_one_though_the_search_is_behind() {
    let (_server, kept, client) = gmail();
    kept.lock().unwrap().search_behind = true;
    let first = client
        .import_message(raw().as_bytes(), WORK, &was())
        .unwrap();
    let mut last = "q1@far.test".to_string();
    for n in 2..5 {
        let id = format!("q{n}@far.test");
        let answers = format!("In-Reply-To: <{last}>\r\nReferences: <{last}>\r\n");
        let reply = message(&id, "Re: Quote", &answers, "More.");
        let row = client
            .import_message(reply.as_bytes(), WORK, &was())
            .unwrap();
        assert_eq!(
            crate::mail::thread_of_row(&row),
            crate::mail::thread_of_row(&first)
        );
        last = id;
    }
}

#[test]
fn a_conversation_put_newest_first_or_without_its_start_stays_one() {
    let (_server, kept, client) = gmail();
    kept.lock().unwrap().search_behind = true;
    let answer = |n: usize, to: &str| {
        let answers = format!("In-Reply-To: <{to}>\r\nReferences: <q1@far.test> <{to}>\r\n");
        message(&format!("q{n}@far.test"), "Re: Quote", &answers, "More.")
    };
    // The last answer first, then one beside it, then what they answer.
    let rows: Vec<String> = [
        answer(3, "q2@far.test"),
        answer(4, "q2@far.test"),
        answer(2, "q1@far.test"),
        raw(),
    ]
    .iter()
    .map(|mail| {
        client
            .import_message(mail.as_bytes(), WORK, &was())
            .unwrap()
    })
    .collect();
    for row in &rows {
        assert_eq!(
            crate::mail::thread_of_row(row),
            crate::mail::thread_of_row(&rows[0])
        );
    }
}

#[test]
fn an_answer_that_never_came_is_looked_for_and_not_sent_again() {
    let (_server, kept, client) = gmail();
    kept.lock().unwrap().lose_answer = true;
    let row = client
        .import_message(raw().as_bytes(), WORK, &was())
        .unwrap();
    assert_eq!(
        client
            .import_message(raw().as_bytes(), WORK, &was())
            .unwrap(),
        row
    );
    assert_eq!(kept.lock().unwrap().inserts.len(), 1);
    assert_eq!(kept.lock().unwrap().mail.len(), 1);
}

#[test]
fn what_cannot_be_put_there_is_refused_before_anything_is_asked() {
    let (server, kept, client) = gmail();
    let no_id = raw().replace("Message-ID: <q1@far.test>\r\n", "");
    let failed = client
        .import_message(no_id.as_bytes(), WORK, &was())
        .unwrap_err();
    assert!(failed.is::<NoMessageId>(), "{failed:#}");
    for label in ["UNREAD", "TRASH", "Label 7", "label_7"] {
        assert!(
            client
                .import_message(raw().as_bytes(), label, &was())
                .is_err(),
            "{label}"
        );
    }
    assert_eq!(server.requests(), 0);
    assert!(kept.lock().unwrap().mail.is_empty());
}

#[test]
fn a_message_put_in_the_inbox_unread_is_not_new_mail() {
    not_new_mail(false);
}

/// Nor one that was only found there, as Gmail's answer to it never came.
#[test]
fn a_message_put_there_with_its_answer_lost_is_not_new_mail() {
    not_new_mail(true);
}

fn not_new_mail(lose_answer: bool) {
    let (_server, kept, client) = gmail();
    kept.lock().unwrap().lose_answer = lose_answer;
    let unread = Carried {
        unread: true,
        ..Carried::default()
    };
    let row = client
        .import_message(raw().as_bytes(), "INBOX", &unread)
        .unwrap();
    let thread = crate::mail::thread_of_row(&row).to_string();
    // The feed names it, and one that did arrive.
    kept.lock().unwrap().history = json!({ "historyId": "9", "history": [
        { "id": "8", "messagesAdded": [
            { "message": { "id": "m1", "threadId": thread, "labelIds": ["INBOX", "UNREAD"] } },
            { "message": { "id": "m5", "threadId": "t5", "labelIds": ["INBOX", "UNREAD"] } },
        ] },
    ] });
    let changes = client.history("7").unwrap();
    assert_eq!(changes.new_unread_inbox, ["t5"]);
    assert!(changes.threads.contains(&thread), "{:?}", changes.threads);
    // Told once more (by another device's look, say), it is mail like any other.
    let again = client.history("7").unwrap();
    assert_eq!(again.new_unread_inbox, [thread, "t5".to_string()]);
}
