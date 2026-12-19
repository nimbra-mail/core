//! Graph mailbox transport. Each immutable message ID is also its single-message thread ID.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;

use super::{API, MAX_REQUEST, SendAccess, Unsent, segment, unix_ms};
use crate::mail::*;
use crate::microsoft::Tokens;

const FOLDERS: &[(&str, &str)] = &[
    ("INBOX", "inbox"),
    ("SENT", "sentitems"),
    ("DRAFT", "drafts"),
    ("TRASH", "deleteditems"),
    ("SPAM", "junkemail"),
    ("ARCHIVE", "archive"),
];
const SKIPPED_FOLDERS: &[&str] = &[
    "outbox",
    "syncissues",
    "conversationhistory",
    "searchfolders",
];
const MAX_FOLDERS: usize = 5_000;
const DELTA_PAGES: usize = 12;
const META: &str = "id,parentFolderId,internetMessageId,subject,bodyPreview,from,toRecipients,ccRecipients,receivedDateTime,isRead,isDraft,flag,hasAttachments,importance";

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Folder {
    id: String,
    display_name: String,
    #[serde(default)]
    parent_folder_id: String,
    #[serde(default, rename = "@odata.type")]
    odata_type: Option<String>,
    #[serde(default)]
    child_folder_count: usize,
    #[serde(default)]
    unread_item_count: u32,
    #[serde(default)]
    total_item_count: u32,
}

#[derive(Deserialize)]
struct FolderId {
    id: String,
}

#[derive(Clone, Default)]
struct KnownFolders {
    roles: HashMap<String, String>,
    excluded: HashSet<String>,
}

#[derive(Deserialize)]
struct Page<T> {
    value: Vec<T>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
    #[serde(rename = "@odata.deltaLink")]
    delta: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Address {
    email_address: Person,
}

#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Flag {
    flag_status: String,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    id: String,
    parent_folder_id: String,
    internet_message_id: Option<String>,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    body_preview: String,
    from: Option<Address>,
    #[serde(default)]
    to_recipients: Vec<Address>,
    #[serde(default)]
    cc_recipients: Vec<Address>,
    #[serde(default)]
    received_date_time: String,
    #[serde(default)]
    is_read: bool,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    flag: Flag,
    #[serde(default)]
    has_attachments: bool,
    #[serde(default)]
    importance: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeltaItem {
    id: String,
    #[serde(default)]
    is_read: Option<bool>,
    #[serde(default)]
    received_date_time: String,
    #[serde(rename = "@removed")]
    removed: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
struct ListCursor {
    path: String,
    skip: usize,
}

const DELTA_CURSOR_VERSION: u8 = 2;

#[derive(Serialize, Deserialize)]
struct Cursor {
    version: u8,
    folders: BTreeMap<String, String>,
    at_ms: i64,
    #[serde(default)]
    progress: BTreeMap<String, FolderProgress>,
    #[serde(default)]
    turn: usize,
}

#[derive(Serialize, Deserialize)]
struct FolderProgress {
    since_ms: i64,
    started_ms: Option<i64>,
}

type FolderListing = Vec<(Folder, String)>;

struct DeltaRows {
    owner: std::thread::ThreadId,
    writes: u64,
    at: Instant,
    items: HashMap<String, Item>,
}

const BIN_ORIGINS: &str = "graph-bin-origins";

#[derive(Default)]
struct BinOrigins {
    folders: HashMap<String, String>,
    store: Option<Arc<crate::store::Store>>,
}

impl BinOrigins {
    fn save(&self) -> Result<()> {
        if let Some(store) = &self.store {
            store.save(BIN_ORIGINS, &self.folders)?;
        }
        Ok(())
    }
}

pub struct MailClient {
    account: String,
    email: String,
    tokens: Arc<Tokens>,
    known_folders: Mutex<Option<KnownFolders>>,
    folder_listing: Mutex<Option<(Instant, FolderListing)>>,
    delta_rows: Mutex<Option<DeltaRows>>,
    bin_origins: Mutex<BinOrigins>,
    writes: AtomicU64,
    clock: crate::listing::CountClock,
}

fn endpoint(path: &str) -> Result<String> {
    if path.starts_with("me/") {
        return Ok(format!("{API}/{path}"));
    }
    let url = url::Url::parse(path).context("Invalid Microsoft Graph continuation")?;
    if url.scheme() != "https"
        || url.host_str() != Some("graph.microsoft.com")
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || !url.path().starts_with("/v1.0/")
        || url.fragment().is_some()
    {
        bail!("Invalid Microsoft Graph continuation");
    }
    Ok(url.into())
}

enum Payload<'a> {
    None,
    Json(serde_json::Value),
    Mime(&'a str),
}

fn request(
    tokens: &Tokens,
    account: &str,
    method: &str,
    path: &str,
    payload: Payload<'_>,
) -> Result<Vec<u8>> {
    let url = endpoint(path)?;
    let limit = super::limit::Limit::of(account);
    for _ in 0..2 {
        let token = tokens.mail_write_token()?;
        let _permit = limit.acquire(tokens.deadline())?;
        let request = crate::http::direct()
            .request(method, &url)
            .timeout(std::time::Duration::from_secs(60))
            .set("Authorization", &format!("Bearer {token}"))
            .set("Prefer", "IdType=\"ImmutableId\"");
        let request = if url.contains("/messages/delta") {
            request.set("Prefer", "IdType=\"ImmutableId\", odata.maxpagesize=100")
        } else {
            request
        };
        let response = match &payload {
            Payload::None => request.call(),
            Payload::Json(value) => request.send_json(value.clone()),
            Payload::Mime(mime) => request
                .set("Content-Type", "text/plain")
                .send_bytes(mime.as_bytes()),
        };
        match response {
            Ok(response) if (200..300).contains(&response.status()) => {
                let mut bytes = Vec::new();
                response
                    .into_reader()
                    .take(100_000_001)
                    .read_to_end(&mut bytes)
                    .map_err(|_| anyhow!(Offline))?;
                if bytes.len() > 100_000_000 {
                    bail!("Microsoft Graph response is too large");
                }
                return Ok(bytes);
            }
            Ok(_) => bail!("Unexpected Microsoft Graph response"),
            Err(crate::http::Error::Status(401, _)) => tokens.forget_access(&token),
            Err(crate::http::Error::Status(404, _)) => {
                return Err(Answered::gone("That item is no longer in Microsoft Graph.").into());
            }
            Err(crate::http::Error::Status(410, _)) => return Err(HistoryExpired.into()),
            Err(crate::http::Error::Status(status, response))
                if status == 429 || (status == 503 && response.header("Retry-After").is_some()) =>
            {
                limit.slow_down(status, response.header("Retry-After"));
                return Err(RateLimited.into());
            }
            Err(crate::http::Error::Status(503, _)) => {
                eprintln!("nimbra: Microsoft Graph unavailable (503)");
                return Err(Offline.into());
            }
            Err(crate::http::Error::Status(status, response)) => {
                if status < 500 && url.contains("/messages/delta") {
                    let mut body = String::new();
                    let _ = response
                        .into_reader()
                        .take(256 * 1024)
                        .read_to_string(&mut body);
                    if serde_json::from_str::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|value| value["error"]["code"].as_str().map(str::to_owned))
                        .is_some_and(|code| {
                            matches!(code.as_str(), "syncStateNotFound" | "resyncRequired")
                        })
                    {
                        return Err(HistoryExpired.into());
                    }
                }

                return Err(Answered {
                    code: status,
                    text: format!("Microsoft Graph refused the request ({status})"),
                    from: None,
                }
                .into());
            }
            Err(_) => return Err(Offline.into()),
        }
    }
    Err(SignedOut {
        account: account.into(),
    }
    .into())
}

pub fn check_mail_login(tokens: &Tokens) -> Result<()> {
    request(
        tokens,
        "",
        "GET",
        "me/mailFolders/inbox?$select=id",
        Payload::None,
    )?;
    tokens.send_token()?;
    Ok(())
}

impl MailClient {
    pub fn new(account: String, email: String, tokens: Arc<Tokens>) -> Self {
        Self {
            account,
            email,
            tokens,
            known_folders: Mutex::new(None),
            folder_listing: Mutex::new(None),
            delta_rows: Mutex::new(None),
            bin_origins: Mutex::new(BinOrigins::default()),
            writes: AtomicU64::new(0),
            clock: Default::default(),
        }
    }

    fn request(&self, method: &str, path: &str, payload: Payload<'_>) -> Result<Vec<u8>> {
        let answer = request(&self.tokens, &self.account, method, path, payload)?;
        if method != "GET" {
            self.writes.fetch_add(1, Ordering::Relaxed);
            *self.folder_listing.lock().unwrap() = None;
            *self.delta_rows.lock().unwrap() = None;
        }
        Ok(answer)
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        serde_json::from_slice(&self.request("GET", path, Payload::None)?)
            .context("Invalid Microsoft Graph response")
    }

    fn pages<T: DeserializeOwned>(&self, mut path: String) -> Result<Vec<T>> {
        let mut rows = Vec::new();
        loop {
            let page: Page<T> = self.get(&path)?;
            rows.extend(page.value);
            match page.next {
                Some(next) => path = next,
                None => return Ok(rows),
            }
        }
    }

    fn known_folders(&self) -> Result<KnownFolders> {
        let mut kept = self.known_folders.lock().unwrap();
        if let Some(known) = &*kept {
            return Ok(known.clone());
        }
        let mut known = KnownFolders::default();
        for (label, folder) in FOLDERS {
            match self.get::<FolderId>(&format!("me/mailFolders/{folder}?$select=id")) {
                Ok(folder) => {
                    known.roles.insert(folder.id, label.to_string());
                }
                Err(error) if is_gone(&error) && *label == "ARCHIVE" => {}
                Err(error) => return Err(error),
            }
        }
        for name in SKIPPED_FOLDERS {
            match self.get::<FolderId>(&format!("me/mailFolders/{name}?$select=id")) {
                Ok(folder) => {
                    known.excluded.insert(folder.id);
                }
                Err(error) if is_gone(&error) => {}
                Err(error) => return Err(error),
            }
        }
        *kept = Some(known.clone());
        Ok(known)
    }

    fn roles(&self) -> Result<HashMap<String, String>> {
        Ok(self.known_folders()?.roles)
    }

    fn folders(&self) -> Result<FolderListing> {
        let known = self.known_folders()?;
        let mut kept = self.folder_listing.lock().unwrap();
        if let Some((at, folders)) = &*kept
            && at.elapsed() < Duration::from_secs(5)
        {
            return Ok(folders.clone());
        }
        let mut pending: Vec<_> = self
            .pages::<Folder>("me/mailFolders?$top=100".into())?
            .into_iter()
            .map(|f| (f, String::new()))
            .collect();
        let mut folders = Vec::new();
        let mut seen = HashSet::new();
        while let Some((folder, prefix)) = pending.pop() {
            let search_folder = folder
                .odata_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("#microsoft.graph.mailSearchFolder"));
            if known.excluded.contains(&folder.id)
                || search_folder
                || !seen.insert(folder.id.clone())
            {
                continue;
            }
            if seen.len() > MAX_FOLDERS {
                bail!("Microsoft Graph folder listing is too large");
            }
            let name = if prefix.is_empty() {
                folder.display_name.clone()
            } else {
                format!("{prefix}/{}", folder.display_name)
            };
            if folder.child_folder_count > 0 {
                pending.extend(
                    self.pages::<Folder>(format!(
                        "me/mailFolders/{}/childFolders?$top=100",
                        segment(&folder.id)
                    ))?
                    .into_iter()
                    .map(|child| (child, name.clone())),
                );
            }
            folders.push((folder, name));
        }
        *kept = Some((Instant::now(), folders.clone()));
        Ok(folders)
    }

    fn folder_parent<'a>(&self, name: &'a str) -> Result<(Option<String>, &'a str)> {
        let Some((parent, leaf)) = name.rsplit_once('/') else {
            return Ok((None, name));
        };
        let id = self
            .folders()?
            .into_iter()
            .find_map(|(folder, path)| (path == parent).then_some(folder.id))
            .context("The parent folder no longer exists")?;
        Ok((Some(id), leaf))
    }

    fn folder_name(label: &str) -> &str {
        FOLDERS
            .iter()
            .find(|(name, _)| *name == label)
            .map_or(label, |(_, folder)| folder)
    }

    fn labels_of(item: &Item, roles: &HashMap<String, String>) -> Vec<String> {
        let mut labels = vec![
            roles
                .get(&item.parent_folder_id)
                .unwrap_or(&item.parent_folder_id)
                .clone(),
        ];
        if item.is_draft && !labels.iter().any(|l| l == "DRAFT") {
            labels.push("DRAFT".into());
        }
        if !item.is_read && !item.is_draft && !labels.iter().any(|label| label == "SENT") {
            labels.push("UNREAD".into());
        }
        if item.flag.flag_status == "flagged" {
            labels.push("STARRED".into());
        }
        if item.importance == "high" {
            labels.push("IMPORTANT".into());
        }
        labels
    }

    fn row(item: Item, roles: &HashMap<String, String>, recipient: bool) -> Summary {
        let labels = Self::labels_of(&item, roles);
        let person = item.from.map(|a| a.email_address).unwrap_or_default();
        let to: Vec<_> = item
            .to_recipients
            .into_iter()
            .map(|a| a.email_address)
            .collect();
        let cc = item
            .cc_recipients
            .into_iter()
            .map(|a| a.email_address)
            .collect();
        let named = if recipient {
            to.first().unwrap_or(&person)
        } else {
            &person
        };
        let timestamp_ms = unix_ms(&item.received_date_time).unwrap_or_default();
        Summary {
            id: item.id,
            sender: one_line(named.label()),
            sender_address: named.address.clone(),
            brand_domain: None,
            authenticity: Authenticity::Unknown,
            subject: one_line(&item.subject),
            snippet: one_line(&item.body_preview),
            timestamp_ms,
            message_count: 1,
            unread: !item.is_read && !item.is_draft && !labels.iter().any(|l| l == "SENT"),
            starred: item.flag.flag_status == "flagged",
            message_labels: vec![labels.clone()],
            senders: vec![person.address.to_lowercase()],
            message_ids: item
                .internet_message_id
                .as_deref()
                .and_then(normal_message_id)
                .into_iter()
                .collect(),
            has_attachments: Some(item.has_attachments),
            has_invite: (!item.has_attachments).then_some(false),
            people: vec![Met {
                from: person,
                to,
                cc,
                timestamp_ms,
                sent: labels.iter().any(|l| l == "SENT"),
            }],
            labels,
        }
    }

    fn item(&self, id: &str) -> Result<Item> {
        let id = thread_of_row(id);
        self.get(&format!("me/messages/{}?$select={META}", segment(id)))
    }

    fn raw(&self, id: &str) -> Result<Vec<u8>> {
        let id = thread_of_row(id);
        self.request(
            "GET",
            &format!("me/messages/{}/$value", segment(id)),
            Payload::None,
        )
    }

    fn keys(&self) -> crate::smime::Keys {
        crate::smime::Keys::of(&self.account, &self.email)
    }

    fn outgoing(&self, outgoing: &Outgoing, draft: bool) -> Result<Vec<u8>> {
        let from = outgoing.from.clone().unwrap_or_else(|| Person {
            name: String::new(),
            address: self.email.clone(),
        });
        let extra = outgoing
            .kept
            .iter()
            .map(|att| {
                Ok(OutgoingFile {
                    name: att.name.clone(),
                    mime: att.mime.clone(),
                    bytes: self.download(&att.message_id, &att.attachment_id)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        outgoing.to_rfc822_with_bcc_from(
            &from,
            &crate::mail::new_message_id(&from.address)?,
            draft,
            &extra,
            &self.keys(),
        )
    }

    fn modify(&self, id: &str, value: serde_json::Value) -> Result<()> {
        let id = thread_of_row(id);
        self.request(
            "PATCH",
            &format!("me/messages/{}", segment(id)),
            Payload::Json(value),
        )?;
        Ok(())
    }

    fn move_to(&self, id: &str, label: &str) -> Result<()> {
        let id = thread_of_row(id);
        let item = self.item(id)?;
        let roles = self.roles()?;
        let destination = roles.get(label).map_or(label, String::as_str);
        let to_bin = matches!(destination, "TRASH" | "SPAM");
        let from_bin = roles
            .get(&item.parent_folder_id)
            .is_some_and(|role| matches!(role.as_str(), "TRASH" | "SPAM"));
        let already_there = item.parent_folder_id == label
            || roles
                .get(&item.parent_folder_id)
                .is_some_and(|role| role == destination);
        if !already_there {
            if to_bin && !from_bin {
                let mut origins = self.bin_origins.lock().unwrap();
                origins
                    .folders
                    .insert(id.to_string(), item.parent_folder_id);
                origins.save()?;
            }
            self.request(
                "POST",
                &format!("me/messages/{}/move", segment(id)),
                Payload::Json(json!({"destinationId": Self::folder_name(label)})),
            )?;
        }
        if !to_bin {
            let mut origins = self.bin_origins.lock().unwrap();
            if origins.folders.remove(id).is_some() {
                let _ = origins.save();
            }
        }
        Ok(())
    }

    fn restore_bin(&self, id: &str) -> Result<()> {
        let id = thread_of_row(id);
        let original = self.bin_origins.lock().unwrap().folders.get(id).cloned();
        let destination = if let Some(original) = original
            && self
                .folders()?
                .iter()
                .any(|(folder, _)| folder.id == original)
        {
            original
        } else {
            "INBOX".to_string()
        };
        self.move_to(id, &destination)
    }

    fn delta(&self, mut cursor: Cursor) -> Result<Changes> {
        let at_ms = chrono::Utc::now().timestamp_millis();
        let writes = self.writes();
        let roles = self.roles()?;
        let mut folders = self.folders()?;
        folders.sort_by(|(a, _), (b, _)| {
            let inbox = |folder: &Folder| roles.get(&folder.id).is_some_and(|role| role == "INBOX");
            inbox(b).cmp(&inbox(a)).then_with(|| a.id.cmp(&b.id))
        });
        let ids: HashSet<_> = folders
            .iter()
            .map(|(folder, _)| folder.id.as_str())
            .collect();
        if cursor.folders.keys().any(|id| !ids.contains(id.as_str())) {
            return Err(HistoryExpired.into());
        }

        for (folder, _) in &folders {
            cursor
                .progress
                .entry(folder.id.clone())
                .or_insert(FolderProgress {
                    since_ms: cursor.at_ms,
                    started_ms: None,
                });
        }
        cursor.at_ms = at_ms;
        let mut changed = HashSet::new();
        let mut items = HashMap::new();
        let mut uncertain = HashSet::new();
        let mut inbox = HashSet::new();
        let mut elsewhere = HashSet::new();
        let mut pages = 0;
        let mut finished = HashSet::new();
        let mut pages_per_folder = HashMap::<String, usize>::new();

        while pages < DELTA_PAGES && finished.len() < folders.len() {
            let index = cursor.turn % folders.len();
            cursor.turn = (index + 1) % folders.len();
            let folder = &folders[index].0;
            if finished.contains(&folder.id) {
                continue;
            }
            let progress = cursor
                .progress
                .get_mut(&folder.id)
                .context("Missing Graph folder progress")?;
            let started_ms = progress.started_ms.unwrap_or(at_ms);
            let path = cursor.folders.get(&folder.id).cloned().unwrap_or_else(|| {
                format!(
                    "me/mailFolders/{}/messages/delta?$select={META}",
                    segment(&folder.id)
                )
            });
            let page: Page<serde_json::Value> = match self.get(&path) {
                Err(error) if is_gone(&error) => return Err(HistoryExpired.into()),
                Err(error)
                    if pages > 0
                        && (error.is::<RateLimited>()
                            || error.is::<Offline>()
                            || error.is::<Busy>()) =>
                {
                    cursor.turn = index;
                    break;
                }
                result => result?,
            };
            pages += 1;
            let count = pages_per_folder.entry(folder.id.clone()).or_default();
            *count += 1;
            for value in page.value {
                let item: DeltaItem =
                    serde_json::from_value(value.clone()).context("Invalid Graph delta message")?;
                if item.removed.is_none()
                    && item.is_read == Some(false)
                    && unix_ms(&item.received_date_time).is_some_and(|ms| ms >= progress.since_ms)
                {
                    match roles.get(&folder.id).map(String::as_str) {
                        Some("INBOX") => {
                            inbox.insert(item.id.clone());
                        }
                        None => {
                            elsewhere.insert(item.id.clone());
                        }
                        _ => {}
                    }
                }
                if !changed.insert(item.id.clone()) || item.removed.is_some() {
                    uncertain.insert(item.id.clone());
                    items.remove(&item.id);
                } else if META.split(',').all(|field| value.get(field).is_some())
                    && let Ok(full) = serde_json::from_value::<Item>(value)
                {
                    items.insert(item.id, full);
                }
            }
            if let Some(next) = page.next {
                cursor.folders.insert(folder.id.clone(), next);
                progress.started_ms = Some(started_ms);
                if *count >= 3 {
                    finished.insert(folder.id.clone());
                }
            } else {
                cursor.folders.insert(
                    folder.id.clone(),
                    page.delta.context("Graph omitted the delta continuation")?,
                );
                progress.since_ms = started_ms;
                progress.started_ms = None;
                finished.insert(folder.id.clone());
            }
        }
        elsewhere.retain(|id| !inbox.contains(id));
        items.retain(|id, _| !uncertain.contains(id));
        *self.delta_rows.lock().unwrap() = Some(DeltaRows {
            owner: std::thread::current().id(),
            writes,
            at: Instant::now(),
            items,
        });
        if !changed.is_empty() {
            *self.folder_listing.lock().unwrap() = None;
        }
        Ok(Changes {
            latest: serde_json::to_string(&cursor)?,
            threads: changed.into_iter().collect(),
            new_unread_inbox: inbox.into_iter().collect(),
            new_unread_elsewhere: elsewhere.into_iter().collect(),
        })
    }
}

impl Provider for MailClient {
    fn profile(&self) -> Result<(String, String)> {
        let _: Folder = self.get("me/mailFolders/inbox")?;
        let cursor = Cursor {
            version: DELTA_CURSOR_VERSION,
            folders: BTreeMap::new(),
            at_ms: chrono::Utc::now().timestamp_millis(),
            progress: BTreeMap::new(),
            turn: 0,
        };
        Ok((self.email.clone(), serde_json::to_string(&cursor)?))
    }
    fn profile_photo(&self) -> Result<Photo> {
        super::my_photo(self.tokens.as_ref())
    }
    fn writes(&self) -> u64 {
        self.writes.load(Ordering::Relaxed)
    }
    fn forget_rows(&self) {
        *self.known_folders.lock().unwrap() = None;
        *self.folder_listing.lock().unwrap() = None;
        *self.delta_rows.lock().unwrap() = None;
    }
    fn keep_rows_in(&self, store: &Arc<crate::store::Store>) {
        let mut origins = self.bin_origins.lock().unwrap();
        if origins.store.is_none() {
            let mut folders: HashMap<String, String> = store.load(BIN_ORIGINS).unwrap_or_default();
            folders.extend(std::mem::take(&mut origins.folders));
            origins.folders = folders;
            origins.store = Some(store.clone());
        }
    }
    fn history(&self, start: &str) -> Result<Changes> {
        let cursor: Cursor = serde_json::from_str(start).map_err(|_| HistoryExpired)?;
        if cursor.version != DELTA_CURSOR_VERSION {
            return Err(HistoryExpired.into());
        }
        self.delta(cursor)
    }
    fn threads_page(
        &self,
        view: View,
        label_id: Option<&str>,
        limit: usize,
        page: Option<&str>,
    ) -> Result<(Vec<Summary>, Option<String>)> {
        let roles = self.roles()?;
        let view = view.base();
        if let View::Label(_) = view
            && !self
                .folders()?
                .iter()
                .any(|(folder, _)| Some(folder.id.as_str()) == label_id)
        {
            return Ok((Vec::new(), None));
        }
        let account_wide = matches!(
            view,
            View::AllMail | View::Done | View::Starred | View::Important | View::Search
        );
        let visible = if account_wide {
            Some(
                self.folders()?
                    .into_iter()
                    .map(|(folder, _)| folder.id)
                    .collect::<HashSet<_>>(),
            )
        } else {
            None
        };
        let mut skip = 0;
        let path = if let Some(page) = page {
            if page.starts_with('{') {
                let cursor: ListCursor = serde_json::from_str(page)?;
                skip = cursor.skip;
                cursor.path
            } else {
                page.to_string()
            }
        } else {
            let folder = match view {
                View::Inbox | View::Primary | View::Updates | View::Promotions | View::Social => {
                    Some("inbox")
                }
                View::Sent => Some("sentitems"),
                View::Drafts => Some("drafts"),
                View::Trash => Some("deleteditems"),
                View::Spam => Some("junkemail"),
                View::Label(_) => label_id,
                _ => None,
            };
            let base = folder.map_or_else(
                || "me/messages".to_string(),
                |folder| format!("me/mailFolders/{}/messages", segment(folder)),
            );
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            query
                .append_pair("$select", META)
                .append_pair("$top", &limit.clamp(1, 100).to_string());
            if view == View::Search {
                let phrase = label_id
                    .unwrap_or_default()
                    .split_whitespace()
                    .filter(|word| !word.eq_ignore_ascii_case(ANYWHERE))
                    .collect::<Vec<_>>()
                    .join(" ")
                    .replace('"', " ");
                if phrase.trim().is_empty() {
                    return Ok((Vec::new(), None));
                }
                query.append_pair("$search", &format!("\"{phrase}\""));
            } else {
                query.append_pair("$orderby", "receivedDateTime desc");
                let extra = match view {
                    View::Starred => Some("flag/flagStatus eq 'flagged'"),
                    View::Important => Some("importance eq 'high'"),
                    _ => None,
                };
                if let Some(extra) = extra {
                    query.append_pair(
                        "$filter",
                        &format!("receivedDateTime ge 1900-01-01T00:00:00Z and {extra}"),
                    );
                }
            }
            format!("{base}?{}", query.finish())
        };
        let mut path = path;
        loop {
            let page: Page<Item> = match self.get(&path) {
                Ok(page) => page,
                Err(error)
                    if matches!(view, View::Label(_))
                        && (is_gone(&error)
                            || error
                                .downcast_ref::<Answered>()
                                .is_some_and(|e| e.code == 400)) =>
                {
                    return Ok((Vec::new(), None));
                }
                Err(error) => return Err(error),
            };
            let mut rows: Vec<_> = page
                .value
                .into_iter()
                .filter(|item| {
                    visible
                        .as_ref()
                        .is_none_or(|ids| ids.contains(&item.parent_folder_id))
                })
                .map(|item| Self::row(item, &roles, matches!(view, View::Sent | View::Drafts)))
                .filter(|row| match view {
                    View::Done | View::AllMail | View::Starred | View::Important => {
                        view.takes(row, label_id)
                    }
                    View::Search => {
                        label_id.is_some_and(searches_anywhere)
                            || Bin::of_labels(&row.labels).is_none()
                    }
                    _ => true,
                })
                .collect();
            let skipped = skip.min(rows.len());
            rows.drain(..skipped);
            if rows.len() > limit {
                rows.truncate(limit);
                let cursor = ListCursor {
                    path,
                    skip: skipped + limit,
                };
                return Ok((rows, Some(serde_json::to_string(&cursor)?)));
            }
            match page.next {
                Some(next) if rows.is_empty() => {
                    path = next;
                    skip = 0;
                }
                next => return Ok((rows, next)),
            }
        }
    }
    fn lists_messages(&self) -> bool {
        true
    }
    fn messages_page(
        &self,
        view: View,
        label_id: Option<&str>,
        limit: usize,
        page: Option<&str>,
    ) -> Result<(Vec<Summary>, Option<String>)> {
        let (mut rows, next) = self.threads_page(view, label_id, limit, page)?;
        for row in &mut rows {
            row.id = message_row_id(&row.id, &row.id);
        }
        Ok((rows, next))
    }
    fn message_rows(
        &self,
        threads: &[String],
        recipient: bool,
    ) -> Result<Vec<Option<Vec<Summary>>>> {
        self.summaries(threads, recipient).map(|rows| {
            rows.into_iter()
                .map(|row| {
                    row.map(|mut row| {
                        row.id = message_row_id(&row.id, &row.id);
                        vec![row]
                    })
                })
                .collect()
        })
    }
    fn people_page(&self, sent: bool, page: Option<&str>) -> Result<(Vec<Met>, Option<String>)> {
        let (rows, next) =
            self.threads_page(if sent { View::Sent } else { View::Inbox }, None, 100, page)?;
        Ok((rows.into_iter().flat_map(|row| row.people).collect(), next))
    }
    fn page_after(
        &self,
        view: View,
        label_id: Option<&str>,
        count: usize,
    ) -> Result<Option<String>> {
        let mut page = None;
        let mut left = count;
        while left > 0 {
            let (rows, next) = self.threads_page(view, label_id, left.min(100), page.as_deref())?;
            left = left.saturating_sub(rows.len());
            page = next;
            if page.is_none() {
                break;
            }
        }
        Ok(page)
    }
    fn summary(&self, id: &str, recipient: bool) -> Result<Summary> {
        Ok(Self::row(self.item(id)?, &self.roles()?, recipient))
    }
    fn summaries(&self, ids: &[String], recipient: bool) -> Result<Vec<Option<Summary>>> {
        let roles = self.roles()?;
        ids.iter()
            .map(|id| {
                let item = self
                    .delta_rows
                    .lock()
                    .unwrap()
                    .as_ref()
                    .filter(|rows| {
                        rows.owner == std::thread::current().id()
                            && rows.writes == self.writes()
                            && rows.at.elapsed() < Duration::from_secs(60)
                    })
                    .and_then(|rows| rows.items.get(id))
                    .cloned();
                match item.map_or_else(|| self.item(id), Ok) {
                    Ok(item) => Ok(Some(Self::row(item, &roles, recipient))),
                    Err(error) if is_gone(&error) => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .collect()
    }
    fn find_message(&self, message_id: &str) -> Result<Option<String>> {
        let Some(message_id) = normal_message_id(message_id) else {
            return Ok(None);
        };
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(
                "$filter",
                &format!(
                    "internetMessageId eq '{}'",
                    message_id.replace(char::from(39), "''")
                ),
            )
            .append_pair("$select", "id")
            .append_pair("$top", "1")
            .finish();
        let page: Page<FolderId> = self.get(&format!("me/messages?{query}"))?;
        Ok(page.value.into_iter().next().map(|item| item.id))
    }
    fn thread(&self, id: &str) -> Result<Vec<Message>> {
        let id = thread_of_row(id);
        let item = self.item(id)?;
        let labels = Self::labels_of(&item, &self.roles()?);
        let raw = self.raw(id)?;
        let mut message = crate::mime::message(
            &raw,
            id,
            &Receiver::Imap(crate::microsoft::IMAP_HOST.into()),
            &self.keys(),
        )
        .context("Microsoft Graph returned an unreadable message")?;
        message.own_copy = labels
            .iter()
            .any(|label| matches!(label.as_str(), "SENT" | "DRAFT"));
        message.unread = !item.is_read && !message.own_copy;
        message.bin = Bin::of_labels(&labels);
        Ok(vec![message])
    }
    fn download(&self, message_id: &str, attachment_id: &str) -> Result<Vec<u8>> {
        let raw = self.raw(message_id)?;
        if attachment_id == ORIGINAL {
            return Ok(raw);
        }
        crate::mime::attachment(&raw, attachment_id, &self.keys())
            .context("That attachment is no longer in the message")
    }
    fn change(&self, id: &str, change: Change) -> Result<()> {
        match change {
            Change::Archive => self.move_to(id, "ARCHIVE"),
            Change::Unarchive => self.move_to(id, "INBOX"),
            Change::Untrash | Change::NotSpam => self.restore_bin(id),
            Change::Trash => self.move_to(id, "TRASH"),
            Change::Spam => self.move_to(id, "SPAM"),
            Change::MarkRead | Change::MarkUnread => self.modify(id, json!({"isRead": change == Change::MarkRead})),
            Change::Star | Change::Unstar => self.modify(id, json!({"flag": {"flagStatus": if change == Change::Star { "flagged" } else { "notFlagged" }}})),
        }
    }
    fn draft_for_thread(&self, thread_id: &str) -> Result<Draft> {
        self.draft(thread_id)
    }
    fn draft(&self, id: &str) -> Result<Draft> {
        let item = self.item(id)?;
        if !item.is_draft {
            return Err(DraftGone.into());
        }
        crate::mime::draft(&self.raw(id)?, id, id, id, &self.keys())
            .context("Microsoft Graph returned an unreadable draft")
    }
    fn save_draft(&self, id: Option<&str>, outgoing: &Outgoing) -> Result<SavedDraft> {
        if let Some(id) = id
            && !self.item(id)?.is_draft
        {
            return Err(DraftGone.into());
        }
        let bytes = self.outgoing(outgoing, true)?;
        let mime = super::STANDARD.encode(bytes);
        if mime.len() > MAX_REQUEST {
            bail!("This draft is too large for Microsoft Graph");
        }
        let created: Item =
            serde_json::from_slice(&self.request("POST", "me/messages", Payload::Mime(&mime))?)?;
        if !created.is_draft || created.id.is_empty() {
            bail!("Microsoft Graph did not return a saved draft");
        }
        if let Some(id) = id
            && let Err(error) = self.delete_draft(id)
            && !is_gone(&error)
        {
            // If the old draft demonstrably survived, try to undo the replacement.
            // If its deletion outcome is unknown, retain the new draft.
            if self.item(id).is_ok_and(|old| old.is_draft) && self.delete_draft(&created.id).is_ok()
            {
                return Err(error);
            }
        }
        Ok(SavedDraft {
            id: created.id.clone(),
            message_id: created.id.clone(),
            thread_id: created.id,
        })
    }
    fn send_draft(&self, id: &str, outgoing: &Outgoing) -> Result<()> {
        self.send_message(outgoing)?;
        crate::mail::delivered();
        let _ = self.delete_draft(id);
        Ok(())
    }
    fn keep_as_draft(&self, id: Option<&str>, outgoing: &Outgoing) -> Result<SavedDraft> {
        match self.save_draft(id, outgoing) {
            Err(error) if error.is::<DraftGone>() || is_gone(&error) => {
                self.save_draft(None, outgoing)
            }
            result => result,
        }
    }
    fn send_saved_draft(&self, id: &str) -> Result<()> {
        if !self.item(id).map_err(before_sending)?.is_draft {
            return Err(DraftGone.into());
        }
        let result = super::call(
            &SendAccess(&self.tokens),
            "POST",
            &format!("me/messages/{}/send", segment(id)),
            super::Body::SubmitDraft,
            None,
        );
        match result {
            Ok(super::Answer::Body(_)) => {
                crate::mail::delivered();
                self.writes.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Ok(super::Answer::Gone) => Err(DraftGone.into()),
            Ok(super::Answer::Refused(401, _)) => Err(SignedOut {
                account: self.account.clone(),
            }
            .into()),
            Ok(super::Answer::Refused(status, code)) => {
                Err(before_sending(super::refused(status, &code)))
            }
            Err(error) if error.is::<crate::push::NeedsSignIn>() => Err(SignedOut {
                account: self.account.clone(),
            }
            .into()),
            Err(error) => Err(error),
        }
    }
    fn delete_draft(&self, id: &str) -> Result<()> {
        if !self.item(id)?.is_draft {
            return Err(DraftGone.into());
        }
        self.delete_thread(id)
    }
    fn send_message(&self, outgoing: &Outgoing) -> Result<()> {
        outgoing.recipients().map_err(before_sending)?;
        self.send_raw(&self.outgoing(outgoing, false).map_err(before_sending)?)
    }
    fn delete_thread(&self, id: &str) -> Result<()> {
        let id = thread_of_row(id);
        self.request(
            "POST",
            &format!("me/messages/{}/permanentDelete", segment(id)),
            Payload::None,
        )?;
        let mut origins = self.bin_origins.lock().unwrap();
        if origins.folders.remove(id).is_some() {
            let _ = origins.save();
        }
        Ok(())
    }
    fn labels(&self) -> Result<Vec<Label>> {
        let roles = self.roles()?;
        let mut labels: Vec<_> = self
            .folders()?
            .into_iter()
            .filter(|(folder, _)| !roles.contains_key(&folder.id))
            .map(|(folder, name)| Label::new(folder.id, name))
            .collect();
        labels.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(labels)
    }
    fn folders_only(&self) -> bool {
        true
    }
    fn create_label(&self, name: &str) -> Result<Label> {
        let (parent, leaf) = self.folder_parent(name)?;
        let path = parent.map_or_else(
            || "me/mailFolders".to_string(),
            |id| format!("me/mailFolders/{}/childFolders", segment(&id)),
        );
        let folder: Folder = serde_json::from_slice(&self.request(
            "POST",
            &path,
            Payload::Json(json!({"displayName": leaf})),
        )?)?;
        Ok(Label::new(folder.id, name))
    }
    fn rename_label(&self, id: &str, name: &str) -> Result<()> {
        let (parent, leaf) = self.folder_parent(name)?;
        let folder: Folder = self.get(&format!("me/mailFolders/{}", segment(id)))?;
        let target_parent = match parent {
            Some(parent) => parent,
            None => {
                self.get::<FolderId>("me/mailFolders/msgfolderroot?$select=id")?
                    .id
            }
        };
        let mut id = id.to_string();
        if folder.parent_folder_id != target_parent {
            let moved: FolderId = serde_json::from_slice(&self.request(
                "POST",
                &format!("me/mailFolders/{}/move", segment(&id)),
                Payload::Json(json!({"destinationId": target_parent})),
            )?)?;
            id = moved.id;
        }
        if folder.display_name != leaf {
            self.request(
                "PATCH",
                &format!("me/mailFolders/{}", segment(&id)),
                Payload::Json(json!({"displayName": leaf})),
            )?;
        }
        Ok(())
    }
    fn delete_label(&self, id: &str) -> Result<()> {
        self.request(
            "DELETE",
            &format!("me/mailFolders/{}", segment(id)),
            Payload::None,
        )?;
        Ok(())
    }
    fn add_label(&self, id: &str, label_id: &str) -> Result<()> {
        self.relabel(id, &[label_id], &[])
    }
    fn remove_label(&self, id: &str, label_id: &str) -> Result<()> {
        self.relabel(id, &[], &[label_id])
    }
    fn relabel(&self, id: &str, add: &[&str], remove: &[&str]) -> Result<()> {
        let mut destination = None;
        let mut patch = serde_json::Map::new();
        let mut removed_folders = Vec::new();
        for (label, on) in add
            .iter()
            .map(|label| (*label, true))
            .chain(remove.iter().map(|label| (*label, false)))
        {
            match label {
                "UNREAD" => {
                    patch.insert("isRead".into(), json!(!on));
                }
                "STARRED" => {
                    patch.insert(
                        "flag".into(),
                        json!({"flagStatus": if on { "flagged" } else { "notFlagged" }}),
                    );
                }
                "IMPORTANT" => {
                    patch.insert(
                        "importance".into(),
                        json!(if on { "high" } else { "normal" }),
                    );
                }
                _ if on => {
                    if destination.replace(label).is_some() {
                        bail!("Microsoft Graph messages can only be in one folder");
                    }
                }
                _ => removed_folders.push(label),
            }
        }
        if !patch.is_empty() {
            self.modify(id, serde_json::Value::Object(patch))?;
        }
        if let Some(destination) = destination {
            return self.move_to(id, destination);
        }
        if !removed_folders.is_empty() {
            let item = self.item(id)?;
            let labels = Self::labels_of(&item, &self.roles()?);
            if removed_folders
                .iter()
                .any(|label| labels.iter().any(|current| current == label))
            {
                self.move_to(id, "ARCHIVE")?;
            }
        }
        Ok(())
    }
    fn counts(&self, label_ids: &[String]) -> HashMap<String, (u32, u32)> {
        let Ok(roles) = self.roles() else {
            return HashMap::new();
        };
        let Ok(folders) = self.folders() else {
            return HashMap::new();
        };
        let counts: HashMap<_, _> = folders
            .into_iter()
            .filter_map(|(folder, _)| {
                let id = roles.get(&folder.id).unwrap_or(&folder.id);
                label_ids.contains(id).then(|| {
                    (
                        id.clone(),
                        (folder.unread_item_count, folder.total_item_count),
                    )
                })
            })
            .collect();
        self.clock.counted(label_ids);
        counts
    }
    fn count_clock(&self) -> Option<&crate::listing::CountClock> {
        Some(&self.clock)
    }
    fn unread_elsewhere(&self) -> Result<u32> {
        let roles = self.roles()?;
        Ok(self
            .folders()?
            .into_iter()
            .filter(|(folder, _)| !roles.contains_key(&folder.id))
            .map(|(folder, _)| folder.unread_item_count)
            .sum())
    }
}

impl MailClient {
    fn send_raw(&self, raw: &[u8]) -> Result<()> {
        match super::send_mail(&SendAccess(&self.tokens), raw, None)? {
            Ok(()) => {
                crate::mail::delivered();
                self.writes.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(Unsent::NotAllowed) => Err(SignedOut {
                account: self.account.clone(),
            }
            .into()),
            Err(Unsent::TooLarge) => Err(before_sending(anyhow!(
                "This message is too large for Microsoft Graph"
            ))),
            Err(Unsent::Refused(error)) => Err(before_sending(error)),
        }
    }
}
