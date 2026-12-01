//! Telegram transport and commands. Never scans every saved credential for a single account.
use crate::{
    credential_text::normalize_credential_text,
    db::{AccountSummary, BotConfig, Db, MailAccount, NewAccount, User},
    mail::{MailMessage, MailRead, MailService},
};
use anyhow::{Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, OnceCell, Semaphore, mpsc, watch},
    task::JoinSet,
};

const ACCOUNT_PAGE: i64 = 15;
const MAIL_PAGE: usize = 10;
const MAX_IMPORT: usize = 2 * 1024 * 1024;
const MAX_LINES: usize = 10_000;
const DETAIL_CACHE_CAPACITY: usize = 4096;
const DETAIL_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_DETAIL_ID_BYTES: usize = 4096;
const GROUP_INFO_TTL: Duration = Duration::from_secs(60);
const HELP: &str = "Các lệnh:\n/them hoặc /addmail — nhập nhiều tài khoản hoặc file .txt\n/menu, /listmail — tài khoản theo trang\n/mail <số thứ tự> [số mail] — đọc hộp thư\n/code <số thứ tự> [số mail] — mã mới nhất\n/codes <số thứ tự> [số mail] — tất cả mã\n/maildetail <số thứ tự> <message ID> — xem mail\n/readall — đọc lần lượt tất cả tài khoản ở nền\n/delmail <số thứ tự> — xoá tài khoản\n/cancel — huỷ nhập/ghi chú hoặc dừng /readall\n/id, /features, /help\n\nSố thứ tự theo /menu. Có thể dùng email thay số thứ tự bằng cách chọn nút trong menu.";
const IMPORT_HELP: &str = "Gửi nhiều dòng hoặc file .txt (tối đa 2 MB):\nemail|password|refresh_token|client_id[|tenant_id]\n\nBot kiểm tra quyền đọc hộp thư trước khi lưu. Tài khoản đọc được mới được thêm; dòng trùng vẫn được giữ. Dòng gốc được lưu để xuất lại (bao gồm password nếu có). Gửi /cancel để dừng kiểm tra.";

#[derive(Clone)]
struct Api {
    client: reqwest::Client,
    api_base: Arc<str>,
    file_base: Arc<str>,
}
#[derive(Debug)]
struct TelegramRejected(i64);
impl std::fmt::Display for TelegramRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Telegram từ chối yêu cầu ({})", self.0)
    }
}
impl std::error::Error for TelegramRejected {}
impl Api {
    async fn call(&self, method: &str, body: Value) -> Result<Value> {
        for attempt in 0..2 {
            let response = self
                .client
                .post(format!("{}/{method}", self.api_base))
                .json(&body)
                .send()
                .await
                .map_err(|_| anyhow!("Không kết nối được Telegram"))?;
            let value: Value = response
                .json()
                .await
                .map_err(|_| anyhow!("Phản hồi Telegram không hợp lệ"))?;
            if value["ok"].as_bool() == Some(true) {
                return Ok(value["result"].clone());
            }
            let code = value["error_code"].as_i64().unwrap_or(0);
            if method == "editMessageText"
                && code == 400
                && value["description"]
                    .as_str()
                    .is_some_and(|text| text.contains("message is not modified"))
            {
                return Ok(json!({"message_id":body["message_id"]}));
            }
            if code == 429 && attempt == 0 {
                let delay = value["parameters"]["retry_after"].as_u64().unwrap_or(2);
                if delay <= 30 {
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                    continue;
                }
            }
            // Do not retain remote error text: it can echo request content or credentials.
            return Err(TelegramRejected(code).into());
        }
        bail!("Telegram đang giới hạn tốc độ")
    }
    async fn send(&self, chat: i64, text: &str, keyboard: Option<Value>) -> Result<()> {
        self.send_rich(chat, &RichText::plain(text), keyboard, None)
            .await
            .map(|_| ())
    }
    async fn update_status(&self, chat: i64, text: &RichText, message: &Mutex<Option<i64>>) {
        let mut id = message.lock().await;
        if let Ok(ids) = self.send_rich(chat, text, None, *id).await {
            *id = ids.first().copied().or(*id);
        }
    }
    async fn send_rich(
        &self,
        chat: i64,
        text: &RichText,
        keyboard: Option<Value>,
        edit: Option<i64>,
    ) -> Result<Vec<i64>> {
        let chunks = text.chunks(3500);
        let last = chunks.len().saturating_sub(1);
        let mut sent = Vec::new();
        for (index, chunk) in chunks.into_iter().enumerate() {
            let mut body = json!({"chat_id":chat,"text":chunk.text,"entities":chunk.entities,"link_preview_options":{"is_disabled":true}});
            if index == last
                && let Some(ref keys) = keyboard
            {
                body["reply_markup"] = keys.clone();
            }
            let result = if index == 0
                && let Some(message) = edit
            {
                body["message_id"] = json!(message);
                if body.get("reply_markup").is_none() {
                    // Editing the first chunk must not leave an old keyboard
                    // behind when the current keyboard belongs on the last one.
                    body["reply_markup"] = json!({"inline_keyboard":[]});
                }
                match self.call("editMessageText", body.clone()).await {
                    Ok(result) => result,
                    Err(error)
                        if error
                            .downcast_ref::<TelegramRejected>()
                            .is_some_and(|e| e.0 == 400) =>
                    {
                        body.as_object_mut().unwrap().remove("message_id");
                        let result = self.call("sendMessage", body).await?;
                        self.delete(chat, message).await;
                        result
                    }
                    Err(error) => return Err(error),
                }
            } else {
                self.call("sendMessage", body).await?
            };
            if let Some(id) = result["message_id"].as_i64() {
                sent.push(id);
            }
        }
        Ok(sent)
    }
    async fn delete(&self, chat: i64, message: i64) {
        if message <= 0 {
            return;
        }
        let _ = self
            .call(
                "deleteMessage",
                json!({"chat_id":chat,"message_id":message}),
            )
            .await;
    }
    async fn answer(&self, id: &str, text: &str) {
        let _ = self
            .call(
                "answerCallbackQuery",
                json!({"callback_query_id":id,"text":text,"show_alert":!text.is_empty()}),
            )
            .await;
    }
    async fn download(&self, doc: &Value) -> Result<String> {
        validate_document(doc)?;
        let file = self
            .call("getFile", json!({"file_id":doc["file_id"]}))
            .await?;
        let path = file["file_path"]
            .as_str()
            .ok_or_else(|| anyhow!("Telegram chưa cung cấp file"))?;
        if path.contains("..") || path.starts_with('/') || path.contains('?') {
            bail!("Đường dẫn file không hợp lệ");
        }
        let mut response = self
            .client
            .get(format!("{}/{path}", self.file_base))
            .send()
            .await
            .map_err(|_| anyhow!("Không tải được file"))?;
        if !response.status().is_success() {
            bail!("Không tải được file");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("Tải file bị gián đoạn"))?
        {
            if bytes.len() + chunk.len() > MAX_IMPORT {
                bail!("File vượt 2 MB.");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(decode_text(&bytes))
    }
}

/// Telegram entities give the same bold/code/link formatting as HTML without
/// letting mailbox content become markup, or splitting an HTML tag at a limit.
#[derive(Clone, Default)]
struct RichText {
    text: String,
    entities: Vec<Value>,
}
impl RichText {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            entities: Vec::new(),
        }
    }
    fn push(&mut self, text: &str) {
        self.text.push_str(text);
    }
    fn styled(&mut self, kind: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        self.entities.push(json!({"type":kind,"offset":self.text.encode_utf16().count(),"length":text.encode_utf16().count()}));
        self.text.push_str(text);
    }
    fn bold(&mut self, text: &str) {
        self.styled("bold", text);
    }
    fn code(&mut self, text: &str) {
        self.styled("code", text);
    }
    fn link(&mut self, text: &str, url: &str) {
        self.entities.push(json!({"type":"text_link","offset":self.text.encode_utf16().count(),"length":text.encode_utf16().count(),"url":url}));
        self.text.push_str(text);
    }
    fn append(&mut self, other: &Self) {
        let offset = self.text.encode_utf16().count();
        for entity in &other.entities {
            let mut entity = entity.clone();
            entity["offset"] = json!(offset + entity["offset"].as_u64().unwrap_or(0) as usize);
            self.entities.push(entity);
        }
        self.text.push_str(&other.text);
    }
    fn chunks(&self, max_utf16: usize) -> Vec<Self> {
        let chunks = split_text(&self.text, max_utf16);
        let mut start = 0;
        chunks
            .into_iter()
            .map(|text| {
                let end = start + text.encode_utf16().count();
                let entities = self
                    .entities
                    .iter()
                    .filter_map(|entity| {
                        let offset = entity["offset"].as_u64()? as usize;
                        let length = entity["length"].as_u64()? as usize;
                        let left = offset.max(start);
                        let right = (offset + length).min(end);
                        if left >= right {
                            return None;
                        }
                        let mut entity = entity.clone();
                        entity["offset"] = json!(left - start);
                        entity["length"] = json!(right - left);
                        Some(entity)
                    })
                    .collect();
                start = end;
                Self { text, entities }
            })
            .collect()
    }
}

/// Fast reads skip the loading message. Slow reads run concurrently with its
/// delivery; the result waits for its ID so it edits that message, never races it.
async fn with_delayed_progress<F, P, T>(work: F, progress: P, delay: Duration) -> (T, Option<i64>)
where
    F: std::future::Future<Output = T>,
    P: std::future::Future<Output = Option<i64>>,
{
    tokio::pin!(work);
    tokio::select! {
        biased;
        value=&mut work=>(value,None),
        _=tokio::time::sleep(delay)=>{
            let (value,id)=tokio::join!(&mut work,progress);
            (value,id)
        }
    }
}

fn bulk_io_slots() -> Arc<Semaphore> {
    crate::import_validation::shared_background_slots()
}
fn ordered_bulk_reads<I, F, Fut>(items: I, read: F) -> impl futures_util::Stream<Item = Fut::Output>
where
    I: IntoIterator,
    F: FnMut(I::Item) -> Fut,
    Fut: std::future::Future,
{
    futures_util::stream::iter(items).map(read).buffered(2)
}

struct BulkOutcome {
    account: MailAccount,
    result: Option<Result<MailRead>>,
    persistence_failed: bool,
}
async fn read_and_persist_on_cancel<F, P, T>(
    read: F,
    persist: P,
    cancelled: &mut watch::Receiver<bool>,
) -> (Option<T>, Result<()>)
where
    F: std::future::Future<Output = T>,
    P: std::future::Future<Output = Result<()>>,
{
    let result = if *cancelled.borrow() {
        None
    } else {
        tokio::select! {_ = cancelled.changed()=>None,value=read=>Some(value)}
    };
    // Token rotation can happen before mailbox I/O completes or is cancelled.
    let persisted = persist.await;
    (result, persisted)
}

#[derive(Clone)]
struct QueuedUpdate {
    body: Value,
    received_at: Instant,
}

#[derive(Clone)]
enum Form {
    Import,
    Note { account: i64, prompts: Vec<i64> },
}
struct FormEntry {
    form: Form,
    since: Instant,
}

enum ImportInput {
    Text(String),
    Document(Value),
}

struct ImportRow {
    line: usize,
    account: std::result::Result<NewAccount, &'static str>,
}

struct ParsedImport {
    rows: Vec<ImportRow>,
    blank_lines: usize,
}

#[derive(Clone, Default)]
struct ImportProgress {
    total: usize,
    blank_lines: usize,
    checked: usize,
    saved: usize,
    rejected: usize,
    errors: Vec<(usize, String)>,
    cancelled: bool,
}
impl ImportProgress {
    fn reject(&mut self, line: usize, reason: String) {
        self.rejected += 1;
        if self.errors.len() < 30 {
            self.errors.push((line, reason));
        }
    }
    fn text(&self, finished: bool) -> RichText {
        let mut text = RichText::default();
        text.bold(if !finished {
            "Đang kiểm tra tài khoản…"
        } else if self.cancelled {
            "Đã dừng kiểm tra tài khoản."
        } else {
            "Đã kiểm tra xong tài khoản."
        });
        text.push(&format!(
            "\nĐã kiểm tra: {}/{}\nĐã lưu: {}\nTừ chối/chưa lưu được: {}",
            self.checked, self.total, self.saved, self.rejected
        ));
        if finished {
            if self.blank_lines > 0 {
                text.push(&format!("\nBỏ qua dòng trống: {}", self.blank_lines));
            }
            if self.checked < self.total {
                text.push(&format!("\nChưa kiểm tra: {}", self.total - self.checked));
            }
            for (line, reason) in &self.errors {
                text.push(&format!("\nDòng {line}: {reason}"));
            }
            if self.rejected > self.errors.len() {
                text.push(&format!(
                    "\n… còn {} dòng bị từ chối/chưa lưu được; chỉ hiển thị 30 lỗi đầu.",
                    self.rejected - self.errors.len()
                ));
            }
        } else {
            text.push("\n/menu vẫn sử dụng được. /cancel để dừng.");
        }
        text
    }
}

fn copy_new_account(account: &NewAccount) -> NewAccount {
    NewAccount {
        email: account.email.clone(),
        refresh_token: account.refresh_token.clone(),
        client_id: account.client_id.clone(),
        tenant_id: account.tenant_id.clone(),
        raw_input: account.raw_input.clone(),
    }
}

enum ImportOutcome {
    Validated(usize, NewAccount),
    Rejected(usize, String),
    Cancelled,
}

// Only this batch owns the validation cache. Identical OAuth credentials share
// one probe; every successful source row keeps its own raw input and is appended.
async fn validated_import<V, VF, S, SF, P, PF>(
    parsed: ParsedImport,
    cancel: watch::Sender<bool>,
    validate: V,
    mut save: S,
    mut progress: P,
) -> ImportProgress
where
    V: Fn(NewAccount) -> VF + Clone,
    VF: std::future::Future<Output = std::result::Result<NewAccount, String>>,
    S: FnMut(NewAccount) -> SF,
    SF: std::future::Future<Output = std::result::Result<(), String>>,
    P: FnMut(ImportProgress) -> PF,
    PF: std::future::Future<Output = ()>,
{
    type Probe = Arc<OnceCell<std::result::Result<String, String>>>;
    let mut probes: HashMap<(String, String, String, String), Probe> = HashMap::new();
    let mut report = ImportProgress {
        total: parsed.rows.len(),
        blank_lines: parsed.blank_lines,
        ..ImportProgress::default()
    };
    let rows = parsed
        .rows
        .into_iter()
        .map(|row| {
            let probe = row.account.as_ref().ok().map(|account| {
                probes
                    .entry((
                        account.email.clone(),
                        account.refresh_token.clone(),
                        account.client_id.clone(),
                        account.tenant_id.clone(),
                    ))
                    .or_default()
                    .clone()
            });
            (row, probe)
        })
        .collect::<Vec<_>>();
    let work_cancel = cancel.clone();
    let mut reads = futures_util::stream::iter(rows)
        .map(move |(row, probe)| {
            let validate = validate.clone();
            let mut cancelled = work_cancel.subscribe();
            Box::pin(async move {
                if *cancelled.borrow() {
                    return ImportOutcome::Cancelled;
                }
                let mut account = match row.account {
                    Ok(account) => account,
                    Err(reason) => return ImportOutcome::Rejected(row.line, reason.into()),
                };
                let probe = probe.expect("valid input has a batch-local probe cell");
                let result = tokio::select! {
                    // A result already available when cancellation arrives is
                    // still saved; a pending/unvalidated account is never saved.
                    biased;
                    result = probe.get_or_init(|| async {
                        validate(copy_new_account(&account)).await.map(|valid| valid.refresh_token)
                    }) => result.clone(),
                    _ = cancelled.changed() => return ImportOutcome::Cancelled,
                };
                match result {
                    Ok(token) => {
                        account.refresh_token = token;
                        ImportOutcome::Validated(row.line, account)
                    }
                    Err(reason) => ImportOutcome::Rejected(row.line, reason),
                }
            })
        })
        .buffered(2);
    // Start the first probes while Telegram sends the initial progress message.
    let mut first = Some(tokio::join!(reads.next(), progress(report.clone())).0);
    let mut ticks = tokio::time::interval(Duration::from_secs(2));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticks.tick().await;
    loop {
        let outcome = if let Some(outcome) = first.take() {
            outcome
        } else {
            tokio::select! {
                outcome = reads.next() => outcome,
                _ = ticks.tick() => {
                    progress(report.clone()).await;
                    continue;
                }
            }
        };
        let Some(outcome) = outcome else { break };
        match outcome {
            ImportOutcome::Validated(line, account) => {
                report.checked += 1;
                match save(account).await {
                    Ok(()) => report.saved += 1,
                    Err(reason) => {
                        report.reject(line, reason);
                        cancel.send_replace(true);
                    }
                }
            }
            ImportOutcome::Rejected(line, reason) => {
                report.checked += 1;
                report.reject(line, reason);
            }
            ImportOutcome::Cancelled => {}
        }
        // Drain the stream after cancellation: completed validated outcomes may
        // already be buffered behind a slower row and must be saved in order.
    }
    report.cancelled = *cancel.borrow();
    report
}
#[derive(Clone)]
struct CachedDetail {
    owner: i64,
    account: i64,
    message_id: String,
    expires_at: Instant,
}
#[derive(Default)]
struct DetailCache {
    entries: HashMap<String, CachedDetail>,
    oldest: VecDeque<String>,
}
impl DetailCache {
    fn insert(
        &mut self,
        secret: &str,
        owner: i64,
        account: i64,
        message_id: &str,
        now: Instant,
    ) -> Option<String> {
        if message_id.is_empty() || message_id.len() > MAX_DETAIL_ID_BYTES {
            return None;
        }
        // A bounded ID cache keeps large Graph IDs out of Telegram's 64-byte callback field.
        // Keys identify immutable owner/account/message tuples, never page positions.
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
            .expect("HMAC accepts every key length");
        mac.update(b"telegram-detail-v1\0");
        mac.update(&owner.to_be_bytes());
        mac.update(&account.to_be_bytes());
        mac.update(message_id.as_bytes());
        let key = URL_SAFE_NO_PAD.encode(&mac.finalize().into_bytes()[..12]);
        while let Some(oldest) = self.oldest.front() {
            if self
                .entries
                .get(oldest)
                .is_some_and(|entry| entry.expires_at > now)
            {
                break;
            }
            let oldest = self.oldest.pop_front().expect("front was present");
            self.entries.remove(&oldest);
        }
        if let Some(entry) = self.entries.get(&key) {
            // A hash collision must never point at another mailbox/message.
            return (entry.owner == owner
                && entry.account == account
                && entry.message_id == message_id)
                .then_some(key);
        }
        while self.entries.len() >= DETAIL_CACHE_CAPACITY {
            let oldest = self.oldest.pop_front()?;
            self.entries.remove(&oldest);
        }
        self.oldest.push_back(key.clone());
        self.entries.insert(
            key.clone(),
            CachedDetail {
                owner,
                account,
                message_id: message_id.to_owned(),
                expires_at: now + DETAIL_CACHE_TTL,
            },
        );
        Some(key)
    }
    fn get(&self, key: &str, owner: i64, now: Instant) -> Option<CachedDetail> {
        self.entries
            .get(key)
            .filter(|entry| entry.owner == owner && entry.expires_at > now)
            .cloned()
    }
}

type BatchRegistry = Arc<Mutex<HashMap<(i64, i64), watch::Sender<bool>>>>;

#[derive(Clone)]
struct Runtime {
    bot: BotConfig,
    db: Db,
    mail: Arc<MailService>,
    api: Api,
    username: Arc<str>,
    base: Arc<str>,
    secret: Arc<str>,
    forms: Arc<Mutex<HashMap<(i64, i64), FormEntry>>>,
    batches: BatchRegistry,
    imports: BatchRegistry,
    details: Arc<Mutex<DetailCache>>,
    jobs: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>,
    interactive: Arc<Semaphore>,
    notifications: Arc<Semaphore>,
    cleanup: Arc<Semaphore>,
}
#[derive(Clone)]
struct Context {
    chat: i64,
    message: i64,
    telegram_id: i64,
    user: User,
    group: bool,
    callback: bool,
    received_at: Instant,
}

/// Run one bot. The supervisor can cancel this future when a bot is disabled.
pub async fn run(
    bot: BotConfig,
    db: Db,
    mail: Arc<MailService>,
    public_base_url: String,
    signing_secret: String,
) -> Result<()> {
    let api = Api {
        client: reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(45))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()?,
        api_base: format!("https://api.telegram.org/bot{}", bot.token).into(),
        file_base: format!("https://api.telegram.org/file/bot{}", bot.token).into(),
    };
    let me = api.call("getMe", json!({})).await?;
    tracing::info!(
        bot_id = bot.id,
        "Telegram authentication verified; starting polling"
    );
    let runtime = Runtime {
        bot,
        db,
        mail,
        api,
        username: me["username"].as_str().unwrap_or("").to_lowercase().into(),
        base: public_base_url.trim_end_matches('/').to_owned().into(),
        secret: signing_secret.into(),
        forms: Arc::new(Mutex::new(HashMap::new())),
        batches: Arc::new(Mutex::new(HashMap::new())),
        imports: Arc::new(Mutex::new(HashMap::new())),
        details: Arc::new(Mutex::new(DetailCache::default())),
        jobs: Arc::new(std::sync::Mutex::new(Vec::new())),
        interactive: Arc::new(Semaphore::new(16)),
        notifications: Arc::new(Semaphore::new(32)),
        cleanup: Arc::new(Semaphore::new(2048)),
    };
    let _cancel_jobs = JobGuard(runtime.jobs.clone());
    let mut actors: HashMap<i64, mpsc::Sender<QueuedUpdate>> = HashMap::new();
    let mut workers = JoinSet::new();
    let work_slots = Arc::new(Semaphore::new(32));
    let mut offset = 0_i64;
    let mut polling_verified = false;
    loop {
        while workers.try_join_next().is_some() {}
        actors.retain(|_, sender| !sender.is_closed());
        let updates = match runtime.api.call("getUpdates",json!({"offset":offset,"timeout":30,"limit":100,"allowed_updates":["message","callback_query"]})).await {
            Ok(value)=>value,Err(_)=>{ tracing::warn!(bot_id=runtime.bot.id,"Telegram polling failed; retrying"); tokio::time::sleep(Duration::from_secs(3)).await; continue; }
        };
        if !polling_verified {
            tracing::info!(bot_id = runtime.bot.id, "Telegram polling connected");
            polling_verified = true;
        }
        for update in updates.as_array().into_iter().flatten() {
            let id = update["update_id"].as_i64().unwrap_or(offset);
            let chat = update["message"]["chat"]["id"]
                .as_i64()
                .or_else(|| update["callback_query"]["message"]["chat"]["id"].as_i64());
            if let Some(chat) = chat {
                if !actors.contains_key(&chat) {
                    // Bounded active chat actors and queues; backpressure instead of unbounded tasks.
                    if actors.len() >= 1024 {
                        actors.retain(|_, sender| !sender.is_closed());
                        if actors.len() >= 1024 {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            break;
                        }
                    }
                    let (tx, mut rx) = mpsc::channel::<QueuedUpdate>(16);
                    actors.insert(chat, tx);
                    let rt = runtime.clone();
                    let gate = work_slots.clone();
                    workers.spawn(async move {
                        while let Ok(Some(update)) =
                            tokio::time::timeout(Duration::from_secs(120), rx.recv()).await
                        {
                            let Ok(_permit) = gate.acquire().await else {
                                break;
                            };
                            if rt.handle(update.body, update.received_at).await.is_err() {
                                tracing::warn!(
                                    bot_id = rt.bot.id,
                                    chat_id = chat,
                                    "Update failed (sensitive details omitted)"
                                );
                                let _ = rt
                                    .api
                                    .send(chat, "Không xử lý được yêu cầu. Vui lòng thử lại.", None)
                                    .await;
                            }
                        }
                    });
                }
                if let Some(sender) = actors.get(&chat) {
                    // A closed idle actor races rarely; retry this update on the next poll.
                    if sender
                        .send(QueuedUpdate {
                            body: update.clone(),
                            received_at: Instant::now(),
                        })
                        .await
                        .is_err()
                    {
                        actors.remove(&chat);
                        break;
                    }
                }
            }
            offset = id + 1;
        }
    }
}

struct JobGuard(Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>);
impl Drop for JobGuard {
    fn drop(&mut self) {
        if let Ok(jobs) = self.0.lock() {
            for job in jobs.iter() {
                job.abort();
            }
        }
    }
}

impl Runtime {
    fn spawn_job(&self, future: impl std::future::Future<Output = ()> + Send + 'static) {
        let task = tokio::spawn(future);
        if let Ok(mut jobs) = self.jobs.lock() {
            jobs.retain(|h| !h.is_finished());
            jobs.push(task.abort_handle());
        } else {
            task.abort();
        }
    }
    fn answer_in_background(&self, id: &str) {
        if let Ok(permit) = self.notifications.clone().try_acquire_owned() {
            let api = self.api.clone();
            let id = id.to_owned();
            self.spawn_job(async move {
                let _permit = permit;
                api.answer(&id, "").await;
            });
        }
    }
    fn delete_later(&self, chat: i64, message: i64, delay: Duration) {
        if let Ok(permit) = self.cleanup.clone().try_acquire_owned() {
            let api = self.api.clone();
            self.spawn_job(async move {
                let _permit = permit;
                tokio::time::sleep(delay).await;
                api.delete(chat, message).await;
            });
        }
    }
    async fn reply(&self, ctx: &Context, text: &RichText, keys: Option<Value>) -> Result<()> {
        self.api
            .send_rich(ctx.chat, text, keys, ctx.callback.then_some(ctx.message))
            .await
            .map(|_| ())
    }
    async fn info(&self, ctx: &Context, text: &RichText) -> Result<()> {
        let sent = self.api.send_rich(ctx.chat, text, None, None).await?;
        if ctx.group {
            for id in sent {
                self.delete_later(ctx.chat, id, GROUP_INFO_TTL);
            }
        }
        Ok(())
    }
    async fn handle(&self, update: Value, received_at: Instant) -> Result<()> {
        let cleanup = command_cleanup_target(&update, &self.username);
        let result = self.handle_inner(update, received_at).await;
        if let Some((chat, message)) = cleanup {
            self.delete_later(chat, message, Duration::ZERO);
        }
        result
    }
    async fn handle_inner(&self, update: Value, received_at: Instant) -> Result<()> {
        let callback = update.get("callback_query");
        let message = callback
            .and_then(|c| c.get("message"))
            .or_else(|| update.get("message"))
            .ok_or_else(|| anyhow!("Missing message"))?;
        let from = callback
            .and_then(|c| c.get("from"))
            .or_else(|| message.get("from"))
            .ok_or_else(|| anyhow!("Missing sender"))?;
        if from["is_bot"].as_bool() == Some(true) {
            return Ok(());
        }
        let telegram_id = from["id"]
            .as_i64()
            .ok_or_else(|| anyhow!("Missing sender ID"))?;
        let chat = message["chat"]["id"]
            .as_i64()
            .ok_or_else(|| anyhow!("Missing chat"))?;
        let user = self
            .db
            .ensure_user(
                telegram_id,
                from["username"].as_str(),
                from["first_name"].as_str(),
            )
            .await?;
        let ctx = Context {
            chat,
            message: message["message_id"].as_i64().unwrap_or(0),
            telegram_id,
            user,
            group: message["chat"]["type"].as_str() != Some("private"),
            callback: callback.is_some(),
            received_at,
        };
        if ctx.user.is_banned {
            if let Some(c) = callback {
                self.api
                    .answer(c["id"].as_str().unwrap_or(""), "Bạn đã bị chặn.")
                    .await;
            } else if !ctx.group {
                self.api.send(chat, "Bạn đã bị chặn.", None).await?;
            }
            return Ok(());
        }
        if let Some(callback) = callback {
            let id = callback["id"].as_str().unwrap_or("");
            if !self.permitted(&ctx).await? {
                self.api
                    .answer(id, "Bạn không có quyền dùng chức năng này.")
                    .await;
                return Ok(());
            }
            let data = callback["data"].as_str().unwrap_or("");
            let parts: Vec<&str> = data.split(':').collect();
            if parts.len() < 3
                || parts[0] != "rm"
                || parts[2].parse::<i64>().ok() != Some(ctx.user.id)
            {
                self.api
                    .answer(id, "Mở /menu của bạn để dùng nút mới.")
                    .await;
                return Ok(());
            }
            self.answer_in_background(id);
            return self.callback(ctx, &parts).await;
        }
        let raw_text = message_text(message);
        let text = raw_text.trim();
        let (command, args) = parse_command(text, &self.username);
        if text.starts_with('/') && command.is_none() {
            return Ok(());
        }
        if let Some(cmd) = command {
            if cmd == "xoa" {
                let note = {
                    let forms = self.forms.lock().await;
                    forms.get(&(chat, telegram_id)).map(|f| f.form.clone())
                };
                if let Some(Form::Note { account, prompts }) = note {
                    if self.permitted(&ctx).await? {
                        self.forms.lock().await.remove(&(chat, telegram_id));
                        self.cleanup_note(&ctx, &prompts).await;
                        self.db.set_note(ctx.user.id, account, "").await?;
                        self.account_menu_with_prefix(&ctx, account, "Đã xoá ghi chú.\n")
                            .await?;
                    }
                    return Ok(());
                }
            }
            match cmd.as_str() {
                "start" => {
                    let mut text = RichText::plain("Xin chào ");
                    text.bold(from["first_name"].as_str().unwrap_or("bạn"));
                    text.push("!\n\n");
                    text.bold("X-Bot");
                    text.push(" — các tính năng hiện có:\n  • ");
                    text.bold("readmail");
                    text.push(" — Đọc mail Hotmail/Outlook\n\nGõ /help để xem danh sách lệnh.\nGõ /features để xem quyền truy cập của bạn.");
                    self.info(&ctx, &text).await?;
                    return Ok(());
                }
                "help" => {
                    let mut text = RichText::default();
                    text.bold("Danh sách lệnh\n\n");
                    text.push(HELP);
                    self.info(&ctx, &text).await?;
                    return Ok(());
                }
                "id" => {
                    let mut text = RichText::default();
                    text.bold("Thông tin của bạn\n\n");
                    text.push("Telegram ID: ");
                    text.code(&telegram_id.to_string());
                    text.push(&format!(
                        "\nUsername: @{}\nTên: {}",
                        from["username"].as_str().unwrap_or("N/A"),
                        from["first_name"].as_str().unwrap_or("N/A")
                    ));
                    self.info(&ctx, &text).await?;
                    return Ok(());
                }
                "features" => {
                    let features: Vec<(String, bool, bool)> = sqlx::query_as(
                        "SELECT f.name, f.enabled, COALESCE(p.allowed, TRUE) FROM features f LEFT JOIN user_permissions p ON p.feature_id=f.name AND p.user_id=$1 ORDER BY f.name",
                    )
                    .bind(ctx.user.id)
                    .fetch_all(&self.db.pool)
                    .await?;
                    let text = format_features(&features, self.bot.readmail_enabled);
                    self.info(&ctx, &text).await?;
                    return Ok(());
                }
                "cancel" => {
                    let form = self.forms.lock().await.remove(&(chat, telegram_id));
                    let mut stopped = false;
                    if let Some(cancel) = self.batches.lock().await.get(&(chat, telegram_id)) {
                        let _ = cancel.send(true);
                        stopped = true;
                    }
                    if let Some(cancel) = self.imports.lock().await.get(&(chat, telegram_id)) {
                        cancel.send_replace(true);
                        stopped = true;
                    }
                    if let Some(FormEntry {
                        form: Form::Note { account, prompts },
                        ..
                    }) = form
                    {
                        for prompt in prompts {
                            self.delete_later(chat, prompt, Duration::ZERO);
                        }
                        if self.permitted(&ctx).await? {
                            self.account_menu(&ctx, account).await?;
                        }
                    } else {
                        self.api
                            .send(
                                chat,
                                if stopped {
                                    "Đã yêu cầu dừng công việc đang chạy."
                                } else {
                                    "Đã hủy thêm tài khoản."
                                },
                                None,
                            )
                            .await?;
                    }
                    return Ok(());
                }
                _ => {}
            }
            if !self.permitted(&ctx).await? {
                if !ctx.group {
                    self.api
                        .send(chat, "Bạn không có quyền dùng chức năng này.", None)
                        .await?;
                }
                return Ok(());
            }
            self.clear_form(&ctx).await;
            let args = if matches!(cmd.as_str(), "them" | "addmail") {
                import_command_input(raw_text)
            } else {
                args
            };
            let result = if matches!(cmd.as_str(), "them" | "addmail")
                && message.get("document").is_some()
            {
                self.start_import(ctx.clone(), import_input(message)).await
            } else {
                self.command(ctx.clone(), &cmd, &args).await
            };
            return result;
        }
        if !self.permitted(&ctx).await? {
            return Ok(());
        }
        let form = {
            let mut forms = self.forms.lock().await;
            forms.retain(|_, v| v.since.elapsed() < Duration::from_secs(1800));
            forms.get(&(chat, telegram_id)).map(|v| v.form.clone())
        };
        match form {
            Some(Form::Import) => {
                if message.get("document").is_none()
                    && normalize_credential_text(raw_text).contains('|')
                {
                    self.delete_later(chat, ctx.message, Duration::ZERO);
                }
                self.start_import(ctx.clone(), import_input(message))
                    .await?;
            }
            Some(Form::Note {
                account: id,
                prompts,
            }) => {
                self.forms.lock().await.remove(&(chat, telegram_id));
                self.cleanup_note(&ctx, &prompts).await;
                if !text.is_empty() {
                    let note = if text == "/xoa" { "" } else { text };
                    self.db
                        .set_note(
                            ctx.user.id,
                            id,
                            &note.chars().take(2000).collect::<String>(),
                        )
                        .await?;
                }
                let prefix = if text.is_empty() {
                    ""
                } else if text == "/xoa" {
                    "Đã xoá ghi chú.\n"
                } else {
                    "Đã lưu ghi chú.\n"
                };
                self.account_menu_with_prefix(&ctx, id, prefix).await?;
            }
            None => {}
        }
        Ok(())
    }
    async fn permitted(&self, ctx: &Context) -> Result<bool> {
        Ok(self.bot.readmail_enabled && self.db.allowed(ctx.user.id, "readmail").await?)
    }
    async fn set_form(&self, ctx: &Context, form: Form) {
        self.clear_form(ctx).await;
        let mut forms = self.forms.lock().await;
        forms.retain(|_, v| v.since.elapsed() < Duration::from_secs(1800));
        forms.insert(
            (ctx.chat, ctx.telegram_id),
            FormEntry {
                form,
                since: Instant::now(),
            },
        );
    }
    async fn clear_form(&self, ctx: &Context) {
        if let Some(FormEntry {
            form: Form::Note { prompts, .. },
            ..
        }) = self.forms.lock().await.remove(&(ctx.chat, ctx.telegram_id))
        {
            for prompt in prompts {
                self.delete_later(ctx.chat, prompt, Duration::ZERO);
            }
        }
    }
    async fn cleanup_note(&self, ctx: &Context, prompts: &[i64]) {
        // All chunks of a legacy long prompt belong to the same note request.
        for message in prompts.iter().copied().chain(std::iter::once(ctx.message)) {
            self.api.delete(ctx.chat, message).await;
        }
    }
    async fn command(&self, ctx: Context, command: &str, args: &str) -> Result<()> {
        match command {
            "them" | "addmail" => {
                if self.import_running(&ctx).await? {
                    return Ok(());
                }
                self.set_form(&ctx, Form::Import).await;
                if args.trim().is_empty() {
                    self.api
                        .send_rich(ctx.chat, &import_help(), None, None)
                        .await?;
                } else {
                    self.start_import(ctx, ImportInput::Text(args.to_owned()))
                        .await?;
                }
            }
            "menu" | "listmail" => {
                let page = args.parse::<i64>().unwrap_or(1).max(1);
                self.menu_view(
                    &ctx,
                    (page - 1).saturating_mul(ACCOUNT_PAGE),
                    "",
                    command == "listmail",
                )
                .await?;
            }
            "readall" => self.start_bulk(ctx).await?,
            "mail" | "code" | "codes" | "maildetail" | "delmail" => {
                let parts: Vec<&str> = args.split_whitespace().collect();
                let index = match parts.first() {
                    Some(n) => n.parse::<i64>().ok().filter(|n| *n > 0),
                    None => None,
                };
                let Some(index) = index else {
                    self.api
                        .send(ctx.chat, "Số thứ tự không hợp lệ. Ví dụ /mail 1 5", None)
                        .await?;
                    return Ok(());
                };
                let Some(account) = self.db.account_by_index(ctx.user.id, index).await? else {
                    self.api
                        .send(
                            ctx.chat,
                            "Không tìm thấy tài khoản. Dùng /menu hoặc /them.",
                            None,
                        )
                        .await?;
                    return Ok(());
                };
                if command == "delmail" {
                    self.db.delete_account(ctx.user.id, account.id).await?;
                    self.api
                        .send(
                            ctx.chat,
                            &format!("Đã xóa tài khoản: {}", account.email),
                            None,
                        )
                        .await?;
                } else if command == "maildetail" {
                    if let Some(id) = parts.get(1) {
                        self.start_mail(ctx, account, MailAction::Detail((*id).to_owned()))
                            .await?;
                    } else {
                        self.api
                            .send(ctx.chat, "Dùng /maildetail <số thứ tự> <message ID>", None)
                            .await?;
                    }
                } else {
                    let limit = parts
                        .get(1)
                        .and_then(|n| n.parse::<usize>().ok())
                        .unwrap_or(5)
                        .clamp(1, 50);
                    let action = match command {
                        "code" => MailAction::Codes(limit, false),
                        "codes" => MailAction::Codes(limit, true),
                        _ => MailAction::List(limit, 0),
                    };
                    self.start_mail(ctx, account, action).await?;
                }
            }
            _ => {
                self.api
                    .send(ctx.chat, "Lệnh không hợp lệ. Xem /help.", None)
                    .await?;
            }
        }
        Ok(())
    }
    async fn menu(&self, ctx: &Context, offset: i64) -> Result<()> {
        self.menu_with_prefix(ctx, offset, "").await
    }
    async fn menu_with_prefix(&self, ctx: &Context, offset: i64, prefix: &str) -> Result<()> {
        self.menu_view(ctx, offset, prefix, false).await
    }
    async fn menu_view(
        &self,
        ctx: &Context,
        offset: i64,
        prefix: &str,
        show_tenant: bool,
    ) -> Result<()> {
        let total = self.db.count_accounts(ctx.user.id).await?;
        let offset = offset
            .max(0)
            .min(total.saturating_sub(1).max(0) / ACCOUNT_PAGE * ACCOUNT_PAGE);
        let accounts = self
            .db
            .accounts_page(ctx.user.id, offset, ACCOUNT_PAGE)
            .await?;
        let (text, keys) = account_page(&accounts, total, offset, ctx.user.id, prefix, show_tenant);
        self.reply(ctx, &text, Some(keys)).await
    }
    async fn import_running(&self, ctx: &Context) -> Result<bool> {
        let running = self
            .imports
            .lock()
            .await
            .contains_key(&(ctx.chat, ctx.telegram_id));
        if running {
            self.api
                .send(
                    ctx.chat,
                    "Đang kiểm tra lượt nhập trước. Dùng /cancel để dừng trước khi nhập lượt mới.",
                    None,
                )
                .await?;
        }
        Ok(running)
    }
    async fn start_import(&self, ctx: Context, input: ImportInput) -> Result<()> {
        static IMPORT_JOBS: OnceLock<Arc<Semaphore>> = OnceLock::new();
        let key = (ctx.chat, ctx.telegram_id);
        let mut imports = self.imports.lock().await;
        if imports.contains_key(&key) {
            drop(imports);
            self.import_running(&ctx).await?;
            return Ok(());
        }
        if let ImportInput::Document(doc) = &input
            && let Err(error) = validate_document(doc)
        {
            drop(imports);
            self.set_form(&ctx, Form::Import).await;
            self.api.send(ctx.chat, &error.to_string(), None).await?;
            return Ok(());
        }
        let permit = match IMPORT_JOBS
            .get_or_init(|| Arc::new(Semaphore::new(4)))
            .clone()
            .try_acquire_owned()
        {
            Ok(permit) => permit,
            Err(_) => {
                drop(imports);
                self.api
                    .send(
                        ctx.chat,
                        "Đã có bốn lượt nhập đang kiểm tra. Hãy thử lại sau.",
                        None,
                    )
                    .await?;
                return Ok(());
            }
        };
        let (cancel, _) = watch::channel(false);
        imports.insert(key, cancel.clone());
        drop(imports);
        // Keep the input state until a file has actually downloaded and parsed;
        // failed downloads can be retried without asking for /them again.
        self.set_form(&ctx, Form::Import).await;
        let rt = self.clone();
        self.spawn_job(async move {
            let _permit = permit;
            let result = rt.run_import(&ctx, input, cancel).await;
            rt.imports.lock().await.remove(&key);
            if let Err(error) = result {
                // run_import only exposes our fixed input/download errors here.
                let _ = rt.api.send(ctx.chat, &error.to_string(), None).await;
            }
        });
        Ok(())
    }
    async fn run_import(
        &self,
        ctx: &Context,
        input: ImportInput,
        cancel: watch::Sender<bool>,
    ) -> Result<()> {
        let mut cancelled = cancel.subscribe();
        let message_id = Arc::new(Mutex::new(None));
        let is_document = matches!(&input, ImportInput::Document(_));
        let input = match input {
            ImportInput::Text(text) => text,
            ImportInput::Document(doc) => {
                validate_document(&doc)?;
                self.api
                    .update_status(
                        ctx.chat,
                        &RichText::plain("Đang tải file để kiểm tra tài khoản… /cancel để dừng."),
                        &message_id,
                    )
                    .await;
                if *cancelled.borrow() {
                    self.api
                        .update_status(
                            ctx.chat,
                            &RichText::plain("Đã dừng nhập file. Chưa thêm tài khoản nào."),
                            &message_id,
                        )
                        .await;
                    return Ok(());
                }
                let downloaded = tokio::select! {
                    result = self.api.download(&doc) => Some(result),
                    _ = cancelled.changed() => None,
                };
                match downloaded {
                    Some(Ok(text)) => {
                        self.api.delete(ctx.chat, ctx.message).await;
                        text
                    }
                    result => {
                        self.api.update_status(ctx.chat, &RichText::plain(if result.is_none() {
                            "Đã dừng nhập file. Chưa thêm tài khoản nào."
                        } else {
                            "Không tải được file. Gửi lại file, dán nội dung hoặc /cancel để huỷ."
                        }), &message_id).await;
                        return Ok(());
                    }
                }
            }
        };
        let parsed = match parse_import(&input) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.api
                    .update_status(ctx.chat, &RichText::plain(error.to_string()), &message_id)
                    .await;
                return Ok(());
            }
        };
        if parsed.rows.is_empty() {
            self.api.update_status(ctx.chat, &RichText::plain("Không có dòng tài khoản để kiểm tra. Gửi lại nội dung hoặc /cancel để huỷ."), &message_id).await;
            return Ok(());
        }
        if is_document || normalize_credential_text(&input).contains('|') {
            let mut forms = self.forms.lock().await;
            if forms
                .get(&(ctx.chat, ctx.telegram_id))
                .is_some_and(|entry| matches!(entry.form, Form::Import))
            {
                forms.remove(&(ctx.chat, ctx.telegram_id));
            }
        }
        let report = validated_import(
            parsed,
            cancel,
            |account| {
                let mail = self.mail.clone();
                async move {
                    mail.validate_account(&account)
                        .await
                        .map_err(|error| error.to_string())
                }
            },
            |account| async move {
                let allowed = self.permitted(ctx).await.map_err(|_| {
                    "Không kiểm tra được quyền truy cập; chưa lưu. Hãy thử lại.".to_owned()
                })?;
                if !allowed {
                    return Err(
                        "Quyền thêm tài khoản đã bị thu hồi; đã dừng và chưa lưu dòng này."
                            .to_owned(),
                    );
                }
                self.db
                    .append_accounts(ctx.user.id, &[account])
                    .await
                    .map_err(|_| {
                        "Đã xác minh nhưng chưa lưu được vào database; hãy thử lại.".to_owned()
                    })?;
                Ok(())
            },
            |progress| {
                let message_id = message_id.clone();
                async move {
                    self.api
                        .update_status(ctx.chat, &progress.text(false), &message_id)
                        .await;
                }
            },
        )
        .await;
        let _ = self
            .api
            .send_rich(ctx.chat, &report.text(true), None, *message_id.lock().await)
            .await;
        if report.saved > 0 && self.permitted(ctx).await.unwrap_or(false) {
            let _ = self.menu(ctx, 0).await;
        }
        Ok(())
    }
    async fn account_menu(&self, ctx: &Context, id: i64) -> Result<()> {
        self.account_menu_with_prefix(ctx, id, "").await
    }
    async fn account_menu_with_prefix(&self, ctx: &Context, id: i64, prefix: &str) -> Result<()> {
        let Some(account) = self.db.account(ctx.user.id, id).await? else {
            return self
                .reply(ctx, &RichText::plain("Tài khoản không tồn tại."), None)
                .await;
        };
        let mut text = RichText::plain(prefix);
        text.bold(&account.email);
        text.push("\n");
        if !account.note.trim().is_empty() {
            text.push(&format!("Ghi chú: {}\n", short(&account.note, 2000)));
        }
        text.push("Chọn chức năng:");
        self.reply(ctx, &text, Some(account_keyboard(ctx.user.id, id)))
            .await
    }
    async fn confirm_delete(&self, ctx: &Context, account: &MailAccount) -> Result<()> {
        let mut text = RichText::plain("Xoá tài khoản ");
        text.bold(&account.email);
        text.push("?");
        self.reply(
            ctx,
            &text,
            Some(keyboard(vec![vec![
                button("Xoá", &cb("delok", ctx.user.id, Some(account.id), None)),
                button("Huỷ", &cb("acc", ctx.user.id, Some(account.id), None)),
            ]])),
        )
        .await
    }
    async fn callback(&self, ctx: Context, parts: &[&str]) -> Result<()> {
        let action = parts[1];
        let id = parts.get(3).and_then(|s| s.parse::<i64>().ok());
        match action {
            "detail" => {
                let cached = self.details.lock().await.get(
                    parts.get(3).copied().unwrap_or(""),
                    ctx.user.id,
                    Instant::now(),
                );
                let Some(cached) = cached else {
                    return self
                        .reply(
                            &ctx,
                            &RichText::plain(
                                "Nút xem mail đã hết hạn. Bấm Đọc lại để tải các nút mới.",
                            ),
                            None,
                        )
                        .await;
                };
                let Some(account) = self.db.account(ctx.user.id, cached.account).await? else {
                    return self
                        .reply(
                            &ctx,
                            &RichText::plain("Tài khoản không tồn tại hoặc không thuộc bạn."),
                            None,
                        )
                        .await;
                };
                return self
                    .start_mail(ctx, account, MailAction::Detail(cached.message_id))
                    .await;
            }
            "menu" => return self.menu(&ctx, id.unwrap_or(0)).await,
            "list" => return self.menu_view(&ctx, id.unwrap_or(0), "", true).await,
            "add" => {
                if self.import_running(&ctx).await? {
                    return Ok(());
                }
                self.api.delete(ctx.chat, ctx.message).await;
                self.set_form(&ctx, Form::Import).await;
                self.api
                    .send_rich(ctx.chat, &import_help(), None, None)
                    .await?;
                return Ok(());
            }
            "delall" => {
                let count = self.db.count_accounts(ctx.user.id).await?;
                let mut text = RichText::plain("Xoá ");
                text.bold(&format!("toàn bộ {count}"));
                text.push(" tài khoản mail? Hành động này không thể hoàn tác.");
                return self
                    .reply(
                        &ctx,
                        &text,
                        Some(keyboard(vec![vec![
                            button("Xoá tất cả", &cb("delallok", ctx.user.id, None, None)),
                            button("Huỷ", &cb("menu", ctx.user.id, None, None)),
                        ]])),
                    )
                    .await;
            }
            "delallok" => {
                let n = self.db.delete_all_accounts(ctx.user.id).await?;
                return self
                    .menu_with_prefix(&ctx, 0, &format!("Đã xoá {n} tài khoản.\n\n"))
                    .await;
            }
            _ => {}
        }
        let Some(id) = id else { return Ok(()) };
        let Some(account) = self.db.account(ctx.user.id, id).await? else {
            return self
                .reply(
                    &ctx,
                    &RichText::plain("Tài khoản không tồn tại hoặc không thuộc bạn."),
                    None,
                )
                .await;
        };
        match action {
            "acc" => self.account_menu(&ctx, id).await?,
            "read" => {
                self.start_mail(ctx, account, MailAction::List(MAIL_PAGE, 0))
                    .await?
            }
            "more" => {
                if let Some(offset) = parts
                    .get(4)
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|offset| offset.checked_add(1).is_some())
                {
                    self.start_mail(ctx, account, MailAction::List(MAIL_PAGE, offset))
                        .await?;
                } else {
                    self.reply(
                        &ctx,
                        &RichText::plain("Vị trí thư không hợp lệ. Hãy đọc lại hộp thư."),
                        Some(back_keyboard(ctx.user.id, account.id)),
                    )
                    .await?;
                }
            }
            "code" => {
                self.start_mail(ctx, account, MailAction::Codes(5, false))
                    .await?
            }
            "codes" => {
                self.start_mail(ctx, account, MailAction::Codes(5, true))
                    .await?
            }
            "note" => {
                self.api.delete(ctx.chat, ctx.message).await;
                let mut text = RichText::plain("Gửi ghi chú cho ");
                text.bold(&account.email);
                text.push(".\n");
                if !account.note.is_empty() {
                    text.push(&format!("Ghi chú hiện tại: {}\n", account.note));
                }
                text.push("Gửi nội dung mới, /xoa để xoá ghi chú, hoặc /cancel để hủy.");
                let ids = self.api.send_rich(ctx.chat, &text, None, None).await?;
                self.set_form(
                    &ctx,
                    Form::Note {
                        account: id,
                        prompts: ids,
                    },
                )
                .await;
            }
            "del" => self.confirm_delete(&ctx, &account).await?,
            "delok" => {
                self.db.delete_account(ctx.user.id, id).await?;
                self.menu_with_prefix(&ctx, 0, &format!("Đã xóa {}.\n\n", account.email))
                    .await?;
            }
            "export" => {
                let reply = format_export(&ctx, &account);
                self.api.delete(ctx.chat, ctx.message).await;
                self.api
                    .send_rich(
                        reply.chat,
                        &reply.text,
                        Some(back_keyboard(ctx.user.id, account.id)),
                        None,
                    )
                    .await?;
            }
            _ => {}
        }
        Ok(())
    }
    async fn start_mail(
        &self,
        ctx: Context,
        account: MailAccount,
        action: MailAction,
    ) -> Result<()> {
        let permit = match self.interactive.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                self.api
                    .send(
                        ctx.chat,
                        "Bot đang xử lý nhiều hộp thư; vui lòng thử lại sau vài giây.",
                        None,
                    )
                    .await?;
                return Ok(());
            }
        };
        let rt = self.clone();
        self.spawn_job(async move {
            let _permit = permit;
            let operation = action.label();
            let result = rt.fetch_and_send(&ctx, &account, action).await;
            let success = matches!(result, Ok(true));
            if result.is_err() {
                let text = RichText::plain("Không thể hoàn tất yêu cầu đọc thư. Vui lòng thử lại.");
                let _ = rt
                    .deliver_mail(
                        &ctx,
                        &text,
                        Some(back_keyboard(ctx.user.id, account.id)),
                        None,
                        ctx.callback,
                    )
                    .await;
            }
            tracing::info!(
                account_id = account.id,
                operation,
                elapsed_ms = ctx.received_at.elapsed().as_millis() as u64,
                success,
                stage = "end_to_end",
                "Telegram mail request completed"
            );
        });
        Ok(())
    }
    async fn persist_rotation(&self, ctx: &Context, account: &MailAccount) -> Result<()> {
        if let Some(token) = self
            .mail
            .rotated_refresh_token(&account.credentials())
            .await
        {
            self.db
                .update_refresh_token(ctx.user.id, account.id, &account.refresh_token, &token)
                .await?;
        }
        Ok(())
    }
    async fn deliver_mail(
        &self,
        ctx: &Context,
        text: &RichText,
        keys: Option<Value>,
        loading: Option<i64>,
        delete_old: bool,
    ) -> Result<()> {
        let send = self.api.send_rich(ctx.chat, text, keys, loading);
        let result = if delete_old {
            // Replaces v1's delete-then-send without serializing another Telegram RTT.
            let (_, result) = tokio::join!(self.api.delete(ctx.chat, ctx.message), send);
            result.map(|_| ())
        } else {
            send.await.map(|_| ())
        };
        if result.is_err()
            && let Some(message) = loading
        {
            // Do not leave an obsolete "loading" message after delivery fails.
            self.api.delete(ctx.chat, message).await;
        }
        result
    }
    async fn fetch_and_send(
        &self,
        ctx: &Context,
        account: &MailAccount,
        action: MailAction,
    ) -> Result<bool> {
        if !self.permitted(ctx).await? {
            self.reply(
                ctx,
                &RichText::plain("Bạn không còn quyền dùng chức năng này."),
                None,
            )
            .await?;
            return Ok(false);
        }
        let Some(account) = self.db.account(ctx.user.id, account.id).await? else {
            self.reply(
                ctx,
                &RichText::plain("Tài khoản không tồn tại hoặc không thuộc bạn."),
                None,
            )
            .await?;
            return Ok(false);
        };
        let credentials = account.credentials();
        let operation = action.label();
        let fetch = async {
            let started = Instant::now();
            let result = match &action {
                MailAction::Detail(id) => self.mail.detail(&credentials, id).await,
                MailAction::List(limit, offset) if ctx.callback => {
                    self.mail.read_page(&credentials, limit + 1, *offset).await
                }
                MailAction::List(limit, _) => self.mail.read(&credentials, *limit).await,
                MailAction::Codes(limit, _) => self.mail.read_codes(&credentials, *limit).await,
            };
            self.persist_rotation(ctx, &account).await?;
            tracing::info!(
                account_id = account.id,
                operation,
                elapsed_ms = started.elapsed().as_millis() as u64,
                success = result.is_ok(),
                stage = "mail_io",
                "Telegram mailbox fetch completed"
            );
            result
        };
        let (result, loading) = if ctx.callback {
            (fetch.await, None)
        } else {
            let progress = async {
                self.api
                    .send_rich(
                        ctx.chat,
                        &RichText::plain(if matches!(action, MailAction::Codes(_, _)) {
                            "Đang tìm mã xác nhận…"
                        } else {
                            "Đang đọc mail…"
                        }),
                        None,
                        None,
                    )
                    .await
                    .ok()
                    .and_then(|ids| ids.first().copied())
            };
            with_delayed_progress(fetch, progress, Duration::from_millis(300)).await
        };
        let delete_old = ctx.callback && !matches!(action, MailAction::Detail(_));
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                let mut text = RichText::default();
                text.bold(&account.email);
                text.push("\n");
                text.push(crate::mail::safe_mail_error(&error).unwrap_or(
                    "Không đọc được hộp thư. Kiểm tra token, quyền truy cập hoặc thử lại sau.",
                ));
                self.deliver_mail(
                    ctx,
                    &text,
                    ctx.callback.then(|| back_keyboard(ctx.user.id, account.id)),
                    loading,
                    delete_old,
                )
                .await?;
                return Ok(false);
            }
        };
        let (text, keys) = match action {
            MailAction::Codes(_, all) => (
                format_codes(&account.email, &result.messages, all),
                ctx.callback.then(|| back_keyboard(ctx.user.id, account.id)),
            ),
            MailAction::Detail(_) => {
                if let Some(message) = result.messages.first() {
                    let (text, links) = format_detail(message);
                    (
                        text,
                        Some(detail_keyboard(ctx.user.id, account.id, &links, ctx.group)),
                    )
                } else {
                    (
                        RichText::plain("Không tìm thấy mail."),
                        ctx.callback.then(|| back_keyboard(ctx.user.id, account.id)),
                    )
                }
            }
            MailAction::List(limit, offset) => {
                let page = &result.messages[..result.messages.len().min(limit)];
                let start = offset
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("Vị trí thư không hợp lệ"))?;
                let text = format_mail_list(&account.email, page, start);
                let mut rows = Vec::new();
                if ctx.callback {
                    for (i, message) in page.iter().enumerate() {
                        let Some(number) = start.checked_add(i) else {
                            break;
                        };
                        let label = format!("#{number} {}", short(&message.subject, 28));
                        if !self.base.is_empty() {
                            let token = crate::web::make_mail_token(
                                &self.secret,
                                ctx.user.id,
                                account.id,
                                &message.id,
                            );
                            let url = format!("{}/mail/view/?t={token}", self.base);
                            rows.push(vec![link_button(&label, &url, ctx.group)]);
                        } else {
                            let key = self.details.lock().await.insert(
                                &self.secret,
                                ctx.user.id,
                                account.id,
                                &message.id,
                                Instant::now(),
                            );
                            if let Some(key) = key {
                                rows.push(vec![button(
                                    &label,
                                    &format!("rm:detail:{}:{key}", ctx.user.id),
                                )]);
                            }
                        }
                    }
                    if result.messages.len() > limit
                        && let Some(next) = offset.checked_add(limit)
                    {
                        rows.push(vec![button(
                            "Xem thêm",
                            &cb("more", ctx.user.id, Some(account.id), Some(next)),
                        )]);
                    }
                    rows.push(vec![
                        button("Đọc lại", &cb("read", ctx.user.id, Some(account.id), None)),
                        button("Quay lại", &cb("acc", ctx.user.id, Some(account.id), None)),
                    ]);
                }
                (text, ctx.callback.then(|| keyboard(rows)))
            }
        };
        self.deliver_mail(ctx, &text, keys, loading, delete_old)
            .await?;
        Ok(true)
    }
    async fn bulk_account(
        &self,
        ctx: &Context,
        account: MailAccount,
        mut cancelled: watch::Receiver<bool>,
    ) -> BulkOutcome {
        let started = Instant::now();
        if *cancelled.borrow() {
            return BulkOutcome {
                account,
                result: None,
                persistence_failed: false,
            };
        }
        let gate = bulk_io_slots();
        let permit = tokio::select! {
            _=cancelled.changed()=>None,
            permit=gate.acquire_owned()=>permit.ok(),
        };
        let Some(_permit) = permit else {
            return BulkOutcome {
                account,
                result: None,
                persistence_failed: false,
            };
        };
        if *cancelled.borrow() || !self.permitted(ctx).await.unwrap_or(false) {
            return BulkOutcome {
                account,
                result: None,
                persistence_failed: false,
            };
        }
        let credentials = account.credentials();
        let (result, persisted) = read_and_persist_on_cancel(
            self.mail.read(&credentials, 1),
            self.persist_rotation(ctx, &account),
            &mut cancelled,
        )
        .await;
        tracing::info!(
            account_id = account.id,
            operation = "readall",
            elapsed_ms = started.elapsed().as_millis() as u64,
            success = result.as_ref().is_some_and(|r| r.is_ok()) && persisted.is_ok(),
            stage = "bulk_mail_io",
            "Telegram bulk mailbox fetch completed"
        );
        BulkOutcome {
            account,
            result,
            persistence_failed: persisted.is_err(),
        }
    }
    async fn start_bulk(&self, ctx: Context) -> Result<()> {
        static BULK_JOBS: OnceLock<Arc<Semaphore>> = OnceLock::new();
        let total = self.db.count_accounts(ctx.user.id).await?;
        if total == 0 {
            self.api
                .send(
                    ctx.chat,
                    "Bạn chưa có tài khoản mail nào. Dùng /them để thêm.",
                    None,
                )
                .await?;
            return Ok(());
        }
        let key = (ctx.chat, ctx.telegram_id);
        let mut batches = self.batches.lock().await;
        if batches.contains_key(&key) {
            drop(batches);
            self.api
                .send(ctx.chat, "/readall đang chạy. Dùng /cancel để dừng.", None)
                .await?;
            return Ok(());
        }
        let permit = match BULK_JOBS
            .get_or_init(|| Arc::new(Semaphore::new(2)))
            .clone()
            .try_acquire_owned()
        {
            Ok(p) => p,
            Err(_) => {
                drop(batches);
                self.api
                    .send(
                        ctx.chat,
                        "Đã có hai lượt /readall đang chạy; hãy thử lại sau.",
                        None,
                    )
                    .await?;
                return Ok(());
            }
        };
        let (cancel, cancelled) = watch::channel(false);
        batches.insert(key, cancel.clone());
        drop(batches);
        let rt = self.clone();
        self.spawn_job(async move {
            let _permit = permit;
            let mut after = 0;
            let mut done = 0;
            let mut edit = None;
            let mut text = RichText::default();
            let mut last_flush = Instant::now();
            let mut delivery_failed = false;
            let mut database_failed = false;
            'pages: loop {
                if *cancelled.borrow() {
                    break;
                }
                let accounts = match rt.db.accounts_after(ctx.user.id, after, 20).await {
                    Ok(a) => a,
                    Err(_) => {
                        database_failed = true;
                        break;
                    }
                };
                if accounts.is_empty() {
                    break;
                }
                // Two in-flight reads per scan, but only two bulk mailbox reads
                // globally. buffered() preserves the original account order.
                let mut reads = ordered_bulk_reads(accounts, |account| {
                    rt.bulk_account(&ctx, account, cancelled.clone())
                });
                let mut first_on_page = true;
                loop {
                    let outcome = if done == 0 && first_on_page {
                        let progress = async {
                            rt.api
                                .send_rich(
                                    ctx.chat,
                                    &RichText::plain(format!(
                                        "Đang đọc mail từ {total} tài khoản… /cancel để dừng."
                                    )),
                                    None,
                                    None,
                                )
                                .await
                                .ok()
                                .and_then(|ids| ids.first().copied())
                        };
                        let (outcome, loading) = with_delayed_progress(
                            reads.next(),
                            progress,
                            Duration::from_millis(300),
                        )
                        .await;
                        edit = loading;
                        outcome
                    } else {
                        reads.next().await
                    };
                    first_on_page = false;
                    let Some(outcome) = outcome else { break };
                    if outcome.persistence_failed {
                        let _ = cancel.send(true);
                    }
                    let Some(result) = outcome.result else {
                        let _ = cancel.send(true);
                        continue;
                    };
                    after = outcome.account.id;
                    done += 1;
                    if delivery_failed || outcome.persistence_failed {
                        continue;
                    }
                    match result {
                        Ok(result) => text.append(&format_mail_list(
                            &outcome.account.email,
                            &result.messages,
                            1,
                        )),
                        Err(error) => {
                            text.bold(&outcome.account.email);
                            text.push("\n");
                            text.push(crate::mail::safe_mail_error(&error).unwrap_or(
                                "Không đọc được: kiểm tra token/quyền truy cập hoặc thử lại sau.",
                            ));
                            text.push("\n\n");
                        }
                    }
                    if done == 1
                        || text.text.encode_utf16().count() > 2200
                        || last_flush.elapsed() >= Duration::from_secs(3)
                    {
                        if rt
                            .api
                            .send_rich(ctx.chat, &text, None, edit.take())
                            .await
                            .is_err()
                        {
                            delivery_failed = true;
                            let _ = cancel.send(true);
                        }
                        text = RichText::default();
                        last_flush = Instant::now();
                    }
                    // Do not break/drop the stream on /cancel or a send failure:
                    // every already-started future must finish its token CAS.
                    // Remaining unstarted records see the flag and do no I/O.
                }
                if !delivery_failed && !text.text.is_empty() {
                    if rt
                        .api
                        .send_rich(ctx.chat, &text, None, edit.take())
                        .await
                        .is_err()
                    {
                        delivery_failed = true;
                        let _ = cancel.send(true);
                    }
                    text = RichText::default();
                }
                if *cancelled.borrow() || delivery_failed {
                    break 'pages;
                }
            }
            rt.batches.lock().await.remove(&key);
            if !delivery_failed {
                let _ = rt
                    .api
                    .send_rich(
                        ctx.chat,
                        &RichText::plain(format!(
                            "Đã xử lý {done}/{total} tài khoản{}.",
                            if database_failed {
                                "; đã dừng do lỗi truy vấn database, hãy thử lại"
                            } else if *cancelled.borrow() {
                                "; đã dừng"
                            } else {
                                ""
                            }
                        )),
                        None,
                        edit,
                    )
                    .await;
            }
        });
        Ok(())
    }
}

#[derive(Clone)]
enum MailAction {
    List(usize, usize),
    Codes(usize, bool),
    Detail(String),
}
impl MailAction {
    fn label(&self) -> &'static str {
        match self {
            Self::List(_, _) => "list",
            Self::Codes(_, false) => "code",
            Self::Codes(_, true) => "codes",
            Self::Detail(_) => "detail",
        }
    }
}
struct ExportReply {
    chat: i64,
    text: RichText,
}
fn format_export(ctx: &Context, account: &MailAccount) -> ExportReply {
    let raw = if account.raw_input.is_empty() {
        format!(
            "{}||{}|{}|{}",
            account.email, account.refresh_token, account.client_id, account.tenant_id
        )
    } else {
        account.raw_input.clone()
    };
    let mut text = RichText::default();
    text.bold("Xuất tài khoản\n");
    text.push(&format!("{}\n\n", account.email));
    text.code(&raw);
    if !account.note.is_empty() {
        text.push(&format!("\n\nGhi chú:\n{}", account.note));
    }
    ExportReply {
        chat: ctx.chat,
        text,
    }
}
fn format_features(features: &[(String, bool, bool)], readmail_enabled: bool) -> RichText {
    if features.is_empty() {
        return RichText::plain("Chưa có tính năng nào được cài đặt.");
    }
    let mut text = RichText::default();
    text.bold("Quyền truy cập của bạn\n\n");
    for (name, globally_enabled, allowed) in features {
        let status = if !globally_enabled {
            "Tắt (toàn cục)"
        } else if name == "readmail" && !readmail_enabled {
            "Tắt cho bot này"
        } else if *allowed {
            "Được phép"
        } else {
            "Bị chặn"
        };
        text.push("  • ");
        text.bold(name);
        text.push(&format!(": {status}\n"));
    }
    text
}

fn format_mail_list(email: &str, messages: &[MailMessage], start: usize) -> RichText {
    let mut text = RichText::default();
    text.bold(email);
    text.push("\n\n");
    if messages.is_empty() {
        text.push("Không có mail nào.");
    }
    for (i, message) in messages.iter().enumerate() {
        let Some(number) = start.checked_add(i) else {
            break;
        };
        text.bold(&format!("{number}. "));
        text.push(&message.subject);
        text.push(&format!(
            "\n   {} <{}>\n   {}\n",
            message.from_name,
            message.from_address,
            short(&message.date, 19)
        ));
        if !message.snippet.is_empty() {
            text.push(&format!("   {}\n", short(&message.snippet, 100)));
        }
        if let Some(code) = &message.code {
            text.push("   ");
            text.bold("Code: ");
            text.code(&code.value);
            text.push("\n");
        }
        text.push("\n");
    }
    text
}
fn format_codes(email: &str, messages: &[MailMessage], all: bool) -> RichText {
    let mut text = RichText::default();
    text.bold(email);
    text.push("\n");
    let codes: Vec<_> = messages
        .iter()
        .filter_map(|message| message.code.as_ref().map(|code| (message, code)))
        .collect();
    if codes.is_empty() {
        text.push("Không tìm thấy mã xác nhận.");
        return text;
    }
    if all {
        text.push(&format!("{} mã tìm thấy:\n\n", codes.len()));
    }
    for (i, (message, code)) in codes.into_iter().enumerate() {
        if all {
            text.bold(&format!("{}. ", i + 1));
        } else {
            text.push("Mã: ");
        }
        text.code(&code.value);
        text.push("\n");
        if !all && !code.context.is_empty() {
            text.push(&format!("Ngữ cảnh: {}\n", short(&code.context, 80)));
        }
        text.push(&format!(
            "Từ email: {}\nNgười gửi: {}\n\n",
            short(&message.subject, 80),
            message.from_address
        ));
        if !all {
            break;
        }
    }
    text
}
fn format_detail(message: &MailMessage) -> (RichText, Vec<(String, String)>) {
    let mut text = RichText::default();
    text.bold(&message.subject);
    text.push(&format!(
        "\n{} <{}>\n{}\n",
        message.from_name,
        message.from_address,
        short(&message.date, 19)
    ));
    if let Some(code) = &message.code {
        text.push("\n");
        text.bold("Code: ");
        text.code(&code.value);
        text.push("\n");
    }
    text.push("\n──────────────────────────────\n");
    let body = if message.content_type.eq_ignore_ascii_case("html") {
        crate::mail::html_to_readable_text(&message.body)
    } else {
        message.body.clone()
    };
    let body = short(&body, 10000);
    static URLS: OnceLock<regex::Regex> = OnceLock::new();
    let pattern =
        URLS.get_or_init(|| regex::Regex::new(r#"https?://[^\s<>"']+"#).expect("URL regex"));
    let mut end = 0;
    let mut links = Vec::new();
    for found in pattern.find_iter(&body) {
        let raw = found.as_str().trim_end_matches([')', ']', ',', '.', ';']);
        let Ok(url) = url::Url::parse(raw) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            continue;
        }
        let label = url.host_str().unwrap().to_owned();
        text.push(&body[end..found.start()]);
        text.link(&label, raw);
        end = found.start() + raw.len();
        if links.len() < 8
            && !links
                .iter()
                .any(|(old_label, old_url)| old_label == &label || old_url == raw)
        {
            links.push((label, raw.to_owned()));
        }
    }
    text.push(&body[end..]);
    if body.is_empty() {
        text.push("(Không có nội dung)");
    }
    (text, links)
}
fn link_button(label: &str, url: &str, group: bool) -> Value {
    if !group && url.starts_with("https://") {
        json!({"text":label,"web_app":{"url":url}})
    } else {
        json!({"text":label,"url":url})
    }
}
fn detail_keyboard(owner: i64, account: i64, links: &[(String, String)], group: bool) -> Value {
    let mut rows: Vec<Vec<Value>> = links
        .iter()
        .take(8)
        .map(|(label, url)| vec![link_button(&short(label, 32), url, group)])
        .collect();
    rows.push(vec![button(
        "Quay lại",
        &cb("acc", owner, Some(account), None),
    )]);
    keyboard(rows)
}

fn cb(action: &str, owner: i64, account: Option<i64>, offset: Option<usize>) -> String {
    let mut out = format!("rm:{action}:{owner}");
    if let Some(id) = account {
        out.push_str(&format!(":{id}"));
    }
    if let Some(offset) = offset {
        out.push_str(&format!(":{offset}"));
    }
    out
}
fn button(label: &str, callback: &str) -> Value {
    json!({"text":label,"callback_data":callback})
}
fn keyboard(rows: Vec<Vec<Value>>) -> Value {
    json!({"inline_keyboard":rows})
}
fn back_keyboard(owner: i64, id: i64) -> Value {
    keyboard(vec![vec![button(
        "Quay lại",
        &cb("acc", owner, Some(id), None),
    )]])
}
fn account_keyboard(owner: i64, id: i64) -> Value {
    keyboard(vec![
        vec![
            button("Đọc mail", &cb("read", owner, Some(id), None)),
            button("Lấy code", &cb("code", owner, Some(id), None)),
        ],
        vec![
            button("Tất cả code", &cb("codes", owner, Some(id), None)),
            button("Xuất TK", &cb("export", owner, Some(id), None)),
        ],
        vec![
            button("Ghi chú", &cb("note", owner, Some(id), None)),
            button("Xóa", &cb("del", owner, Some(id), None)),
        ],
        vec![button("Danh sách mail", &cb("menu", owner, None, None))],
    ])
}
fn import_help() -> RichText {
    let example = "email|password|refresh_token|client_id[|tenant_id]";
    let mut text = RichText::default();
    text.bold("Thêm tài khoản mail\n\n");
    if let Some((before, after)) = IMPORT_HELP.split_once(example) {
        text.push(before);
        text.code(example);
        text.push(after);
    } else {
        text.push(IMPORT_HELP);
    }
    text
}
fn account_page(
    accounts: &[AccountSummary],
    total: i64,
    offset: i64,
    owner: i64,
    prefix: &str,
    show_tenant: bool,
) -> (RichText, Value) {
    let mut text = RichText::plain(prefix);
    text.bold(if show_tenant {
        "Danh sách tài khoản mail:\n"
    } else {
        "Chọn tài khoản mail:\n"
    });
    text.push(&format!(
        "Tài khoản mail: {total}\nTrang {}/{}\n",
        offset / ACCOUNT_PAGE + 1,
        total.saturating_sub(1).max(0) / ACCOUNT_PAGE + 1
    ));
    let mut rows = Vec::new();
    for (index, account) in accounts.iter().enumerate() {
        let Some(number) = offset
            .checked_add(index as i64)
            .and_then(|n| n.checked_add(1))
        else {
            break;
        };
        let email = if show_tenant {
            account.email.clone()
        } else {
            short(&account.email, 55)
        };
        text.push(&format!("{number}. {email}"));
        if show_tenant {
            text.push(&format!(" (tenant: {})", account.tenant_id));
        }
        if !account.note.is_empty() {
            text.push(&format!(" — {}", short(&account.note, 65)));
        }
        text.push("\n");
        let mut label = format!("{number}. {}", short(&account.email, 55));
        if !account.note.is_empty() {
            label.push_str(&format!(" ({})", short(&account.note, 18)));
        }
        rows.push(vec![button(
            &label,
            &cb("acc", owner, Some(account.id), None),
        )]);
    }
    if accounts.is_empty() {
        text.push("Chưa có tài khoản. Dùng /them để nhập.\n");
    }
    let action = if show_tenant { "list" } else { "menu" };
    let mut navigation = Vec::new();
    if offset > 0 {
        navigation.push(button(
            "← Trước",
            &cb(
                action,
                owner,
                Some(offset.saturating_sub(ACCOUNT_PAGE).max(0)),
                None,
            ),
        ));
    }
    if let Some(next) = offset.checked_add(ACCOUNT_PAGE)
        && next < total
    {
        navigation.push(button("Sau →", &cb(action, owner, Some(next), None)));
    }
    if !navigation.is_empty() {
        rows.push(navigation);
    }
    rows.push(vec![button("Thêm mail", &cb("add", owner, None, None))]);
    if total > 0 {
        rows.push(vec![button(
            "Xoá tất cả tài khoản",
            &cb("delall", owner, None, None),
        )]);
    }
    (text, keyboard(rows))
}
fn validate_document(doc: &Value) -> Result<()> {
    let name = doc["file_name"].as_str().unwrap_or("").to_ascii_lowercase();
    let mime = doc["mime_type"].as_str().unwrap_or("").to_ascii_lowercase();
    if !name.ends_with(".txt") && !mime.starts_with("text/") {
        bail!("Chỉ nhận file .txt hoặc tài liệu văn bản. Gửi lại file, hoặc /cancel để huỷ.");
    }
    if doc["file_size"].as_u64().unwrap_or(0) > MAX_IMPORT as u64 {
        bail!("File vượt 2 MB. Tách nhỏ rồi gửi lại.");
    }
    Ok(())
}
fn command_cleanup_target(update: &Value, username: &str) -> Option<(i64, i64)> {
    let message = update.get("message")?;
    if message["from"]["is_bot"].as_bool() == Some(true) {
        return None;
    }
    // A caption command can contain a file that has not downloaded yet. That
    // file is cleaned only after a successful download, preserving retry flow.
    let text = message.get("text")?.as_str()?.trim_start();
    parse_command(text, username).0?;
    Some((
        message["chat"]["id"].as_i64()?,
        message["message_id"].as_i64()?,
    ))
}
fn short(value: &str, max: usize) -> String {
    let mut chars = value.chars();
    let prefix: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}
fn parse_command(text: &str, username: &str) -> (Option<String>, String) {
    let Some(rest) = text.strip_prefix('/') else {
        return (None, String::new());
    };
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let token = &rest[..end];
    let mut parts = token.splitn(2, '@');
    let command = parts.next().unwrap_or("").to_lowercase();
    if let Some(target) = parts.next()
        && !target.eq_ignore_ascii_case(username)
    {
        return (None, String::new());
    }
    (Some(command), rest[end..].trim().to_owned())
}
fn message_text(message: &Value) -> &str {
    // Telegram entities describe formatting; their offsets must not be used to
    // remove literal characters from the actual email/password/token text.
    message
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| message.get("caption").and_then(Value::as_str))
        .unwrap_or("")
}
fn import_input(message: &Value) -> ImportInput {
    if let Some(document) = message.get("document") {
        ImportInput::Document(document.clone())
    } else {
        ImportInput::Text(message_text(message).to_owned())
    }
}
fn import_command_input(text: &str) -> String {
    let start = text
        .find(|c: char| !c.is_whitespace())
        .unwrap_or(text.len());
    let end = text[start..]
        .find(char::is_whitespace)
        .map_or(text.len(), |n| start + n);
    // Remove only the command token, preserving every original line break.
    format!("{}{}", &text[..start], &text[end..])
}
fn split_text(value: &str, max_utf16: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut chunk = String::new();
    let mut size = 0;
    for ch in value.chars() {
        let width = ch.len_utf16();
        if size + width > max_utf16 && !chunk.is_empty() {
            out.push(std::mem::take(&mut chunk));
            size = 0;
        }
        chunk.push(ch);
        size += width;
    }
    if !chunk.is_empty() {
        out.push(chunk);
    }
    if out.is_empty() {
        out.push(" ".into());
    }
    out
}
fn decode_text(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        let little = bytes[0] == 0xff;
        let values: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| {
                if little {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        return String::from_utf16_lossy(&values);
    }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    String::from_utf8(bytes.to_vec())
        .unwrap_or_else(|_| bytes.iter().map(|b| char::from(*b)).collect())
}
fn parse_import(text: &str) -> Result<ParsedImport> {
    if text.len() > MAX_IMPORT {
        bail!("Nội dung vượt 2 MB.");
    }
    let mut rows = Vec::new();
    let mut blank_lines = 0;
    for (index, original) in text.lines().enumerate() {
        let normalized = normalize_credential_text(original);
        let line = normalized.trim();
        if line.is_empty() {
            blank_lines += 1;
            continue;
        }
        if rows.len() >= MAX_LINES {
            bail!("Tối đa {MAX_LINES} dòng mỗi lần nhập.");
        }
        let parts: Vec<&str> = line.split('|').map(str::trim).collect();
        let error = if parts.len() < 4 {
            Some("Sai định dạng; cần email|password|refresh_token|client_id.")
        } else if !valid_email(parts[0]) {
            Some("Địa chỉ email không hợp lệ.")
        } else if parts[2].is_empty() {
            Some("Thiếu refresh token.")
        } else if parts[3].is_empty() || parts[3].len() > 255 {
            Some("Client ID trống hoặc quá dài.")
        } else {
            None
        };
        if let Some(error) = error {
            rows.push(ImportRow {
                line: index + 1,
                account: Err(error),
            });
            continue;
        }
        let tenant = parts
            .get(4)
            .copied()
            .filter(|s| valid_tenant(s))
            .unwrap_or("consumers");
        rows.push(ImportRow {
            line: index + 1,
            account: Ok(NewAccount {
                email: parts[0].to_owned(),
                refresh_token: parts[2].to_owned(),
                client_id: parts[3].to_owned(),
                tenant_id: tenant.to_owned(),
                raw_input: line.to_owned(),
            }),
        });
    }
    Ok(ParsedImport { rows, blank_lines })
}
fn valid_email(value: &str) -> bool {
    value.len() <= 320
        && !value.chars().any(char::is_whitespace)
        && value.split_once('@').is_some_and(|(a, b)| {
            !a.is_empty()
                && b.contains('.')
                && !b.starts_with('.')
                && !b.ends_with('.')
                && !b.contains('@')
        })
}
fn valid_tenant(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    matches!(value.as_str(), "consumers" | "common" | "organizations")
        || (value.len() == 36
            && value.bytes().enumerate().all(|(i, c)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    c == b'-'
                } else {
                    c.is_ascii_hexdigit()
                }
            }))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockTelegram {
        api: Api,
        requests: Arc<Mutex<Vec<(String, Value)>>>,
        server: tokio::task::JoinHandle<()>,
    }
    impl Drop for MockTelegram {
        fn drop(&mut self) {
            self.server.abort();
        }
    }
    async fn mock_telegram(edit_error: Option<i64>, file_fails: bool) -> MockTelegram {
        use axum::{
            Json, Router,
            extract::Path,
            routing::{get, post},
        };
        use std::sync::atomic::{AtomicI64, Ordering};
        let requests = Arc::new(Mutex::new(Vec::new()));
        let calls = requests.clone();
        let ids = Arc::new(AtomicI64::new(100));
        let download_calls = requests.clone();
        let app = Router::new().route("/{method}", post(move |Path(method): Path<String>, Json(body): Json<Value>| {
            let calls = calls.clone();
            let ids = ids.clone();
            async move {
                calls.lock().await.push((method.clone(), body.clone()));
                if method == "editMessageText" && let Some(error) = edit_error {
                    return Json(json!({"ok":false,"error_code":error,"parameters":{"retry_after":31},"description":"synthetic rejection"}));
                }
                let result = match method.as_str() {
                    "getFile" => json!({"file_path":"fixture.txt"}),
                    "sendMessage" => json!({"message_id":ids.fetch_add(1, Ordering::SeqCst)}),
                    "editMessageText" => json!({"message_id":body["message_id"]}),
                    _ => json!(true),
                };
                Json(json!({"ok":true,"result":result}))
            }
        })).route("/file/fixture.txt", get(move || {
            let calls = download_calls.clone();
            async move {
                calls.lock().await.push(("download".into(), Value::Null));
                (if file_fails { axum::http::StatusCode::BAD_GATEWAY } else { axum::http::StatusCode::OK }, "invalid|not-a-credential")
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        MockTelegram {
            api: Api {
                client: reqwest::Client::new(),
                api_base: format!("http://{address}").into(),
                file_base: format!("http://{address}/file").into(),
            },
            requests,
            server,
        }
    }
    fn test_runtime(api: Api) -> Runtime {
        Runtime {
            api,
            bot: BotConfig {
                id: 1,
                name: "fixture".into(),
                token: "fixture".into(),
                readmail_enabled: true,
            },
            db: Db {
                pool: sqlx::postgres::PgPoolOptions::new()
                    .connect_lazy("postgresql://fixture@127.0.0.1:1/test")
                    .unwrap(),
            },
            mail: Arc::new(MailService::new(crate::mail::MailOptions::default()).unwrap()),
            username: "ourbot".into(),
            base: "".into(),
            secret: "fixture".into(),
            forms: Arc::new(Mutex::new(HashMap::new())),
            batches: Arc::new(Mutex::new(HashMap::new())),
            imports: Arc::new(Mutex::new(HashMap::new())),
            details: Arc::new(Mutex::new(DetailCache::default())),
            jobs: Arc::new(std::sync::Mutex::new(Vec::new())),
            interactive: Arc::new(Semaphore::new(16)),
            notifications: Arc::new(Semaphore::new(32)),
            cleanup: Arc::new(Semaphore::new(2048)),
        }
    }
    fn test_context(group: bool) -> Context {
        Context {
            chat: if group { -1007 } else { 7 },
            message: 77,
            telegram_id: 7,
            user: User {
                id: 3,
                telegram_id: 7,
                is_banned: false,
                is_admin: false,
            },
            group,
            callback: false,
            received_at: Instant::now(),
        }
    }
    async fn wait_for_requests(mock: &MockTelegram, method: &str, count: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if mock
                    .requests
                    .lock()
                    .await
                    .iter()
                    .filter(|(name, _)| name == method)
                    .count()
                    >= count
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn group_info_chunks_delete_after_sixty_seconds_private_results_remain() {
        let mock = mock_telegram(None, false).await;
        let runtime = test_runtime(mock.api.clone());
        let _jobs = JobGuard(runtime.jobs.clone());
        runtime
            .info(&test_context(true), &RichText::plain("a".repeat(3600)))
            .await
            .unwrap();
        tokio::time::pause();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(59)).await;
        tokio::task::yield_now().await;
        assert!(
            mock.requests
                .lock()
                .await
                .iter()
                .all(|(method, _)| method != "deleteMessage")
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::time::resume();
        wait_for_requests(&mock, "deleteMessage", 2).await;
        let deleted = mock
            .requests
            .lock()
            .await
            .iter()
            .filter(|(method, _)| method == "deleteMessage")
            .map(|(_, body)| {
                (
                    body["chat_id"].as_i64().unwrap(),
                    body["message_id"].as_i64().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        assert!(deleted.contains(&(-1007, 100)) && deleted.contains(&(-1007, 101)));
        runtime
            .info(
                &test_context(false),
                &RichText::plain("private information"),
            )
            .await
            .unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::time::resume();
        tokio::task::yield_now().await;
        assert_eq!(
            mock.requests
                .lock()
                .await
                .iter()
                .filter(|(method, _)| method == "deleteMessage")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn command_cleanup_survives_handler_error_and_note_cleanup_deletes_all_prompt_ids() {
        let mock = mock_telegram(None, false).await;
        let runtime = test_runtime(mock.api.clone());
        let _jobs = JobGuard(runtime.jobs.clone());
        runtime.db.pool.close().await;
        let update = json!({"message":{"message_id":77,"chat":{"id":-1007,"type":"supergroup"},"from":{"id":7,"is_bot":false},"text":"/them private|credential"}});
        assert!(runtime.handle(update, Instant::now()).await.is_err());
        wait_for_requests(&mock, "deleteMessage", 1).await;
        assert_eq!(
            mock.requests.lock().await[0],
            (
                "deleteMessage".into(),
                json!({"chat_id":-1007,"message_id":77})
            )
        );
        runtime.cleanup_note(&test_context(true), &[201, 202]).await;
        runtime
            .api
            .send(-1007, "Không lưu được ghi chú.", None)
            .await
            .unwrap();
        let requests = mock.requests.lock().await;
        assert_eq!(requests[1].1["message_id"], 201);
        assert_eq!(requests[2].1["message_id"], 202);
        assert_eq!(requests[3].1["message_id"], 77);
        assert_eq!(requests[4].0, "sendMessage");
        let other = json!({"message":{"message_id":9,"chat":{"id":-1007},"text":"/menu@OtherBot"}});
        assert!(command_cleanup_target(&other, "ourbot").is_none());
    }

    #[tokio::test]
    async fn listmail_pages_split_and_keep_owner_bound_keyboard_only_on_last_chunk() {
        let mock = mock_telegram(None, false).await;
        let accounts = (0..15)
            .map(|n| AccountSummary {
                id: n + 1,
                email: format!("{}@example.test", "a".repeat(250)),
                note: "🦀".repeat(65),
                tenant_id: "tenant-".repeat(30),
            })
            .collect::<Vec<_>>();
        let (text, keys) = account_page(&accounts, 10000, 0, 3, "", true);
        assert!(text.text.contains("tenant:") && text.text.contains("Trang 1/667"));
        assert_eq!(keys["inline_keyboard"][0][0]["callback_data"], "rm:acc:3:1");
        assert_eq!(
            keys["inline_keyboard"][15][0]["callback_data"],
            "rm:list:3:15"
        );
        mock.api
            .send_rich(-1007, &text, Some(keys.clone()), Some(88))
            .await
            .unwrap();
        let requests = mock.requests.lock().await;
        assert!(requests.len() > 1);
        assert_eq!(requests[0].0, "editMessageText");
        assert_eq!(requests[0].1["reply_markup"], json!({"inline_keyboard":[]}));
        assert_eq!(requests.last().unwrap().1["reply_markup"], keys);
        assert_eq!(
            requests
                .iter()
                .map(|(_, body)| body["text"].as_str().unwrap())
                .collect::<String>(),
            text.text
        );
        assert!(
            requests
                .iter()
                .all(|(_, body)| body["text"].as_str().unwrap().encode_utf16().count() <= 3500)
        );
        let (last, last_keys) = account_page(&accounts[..10], 10000, 9990, 3, "", true);
        assert!(last.text.contains("Trang 667/667"));
        assert_eq!(
            last_keys["inline_keyboard"][10].as_array().unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn invalid_and_failed_documents_keep_retry_state_success_deletes_after_download() {
        for file_fails in [true, false] {
            let mock = mock_telegram(None, file_fails).await;
            let runtime = test_runtime(mock.api.clone());
            let ctx = test_context(true);
            runtime
                .start_import(
                    ctx.clone(),
                    ImportInput::Document(json!({"file_name":"image.png","mime_type":"image/png"})),
                )
                .await
                .unwrap();
            assert!(matches!(
                runtime
                    .forms
                    .lock()
                    .await
                    .get(&(ctx.chat, ctx.telegram_id))
                    .unwrap()
                    .form,
                Form::Import
            ));
            assert!(
                mock.requests
                    .lock()
                    .await
                    .iter()
                    .all(|(method, _)| method != "getFile" && method != "deleteMessage")
            );
            mock.requests.lock().await.clear();
            let (cancel, _) = watch::channel(false);
            runtime.run_import(&ctx,ImportInput::Document(json!({"file_id":"fixture","file_name":"accounts.data","mime_type":"text/plain","file_size":25})),cancel).await.unwrap();
            let requests = mock.requests.lock().await;
            let download = requests
                .iter()
                .position(|(method, _)| method == "download")
                .unwrap();
            if file_fails {
                assert!(requests.iter().all(|(method, _)| method != "deleteMessage"));
                assert!(matches!(
                    runtime
                        .forms
                        .lock()
                        .await
                        .get(&(ctx.chat, ctx.telegram_id))
                        .unwrap()
                        .form,
                    Form::Import
                ));
                assert!(
                    requests.last().unwrap().1["text"]
                        .as_str()
                        .unwrap()
                        .contains("Gửi lại file")
                );
            } else {
                let deleted = requests
                    .iter()
                    .position(|(method, body)| {
                        method == "deleteMessage" && body["message_id"] == 77
                    })
                    .unwrap();
                assert!(download < deleted);
                let checking = requests
                    .iter()
                    .position(|(method, body)| {
                        method == "editMessageText"
                            && body["text"]
                                .as_str()
                                .unwrap_or("")
                                .starts_with("Đang kiểm tra")
                    })
                    .unwrap();
                assert!(deleted < checking);
                assert!(
                    !runtime
                        .forms
                        .lock()
                        .await
                        .contains_key(&(ctx.chat, ctx.telegram_id))
                );
                assert!(
                    requests.last().unwrap().1["text"]
                        .as_str()
                        .unwrap()
                        .contains("Đã kiểm tra xong")
                );
            }
            assert_eq!(
                requests
                    .iter()
                    .filter(|(method, _)| method == "sendMessage")
                    .count(),
                1,
                "download/progress/result reuse one message"
            );
        }
    }

    #[tokio::test]
    async fn telegram_edit_retry_does_not_duplicate_rate_limited_results() {
        let limited = mock_telegram(Some(429), false).await;
        assert!(
            limited
                .api
                .send_rich(7, &RichText::plain("result"), None, Some(88))
                .await
                .is_err()
        );
        assert_eq!(limited.requests.lock().await.len(), 1);
        let missing = mock_telegram(Some(400), false).await;
        missing
            .api
            .send_rich(7, &RichText::plain("result"), None, Some(88))
            .await
            .unwrap();
        let requests = missing.requests.lock().await;
        assert_eq!(
            requests
                .iter()
                .map(|(method, _)| method.as_str())
                .collect::<Vec<_>>(),
            vec!["editMessageText", "sendMessage", "deleteMessage"]
        );
        assert_eq!(requests[2].1, json!({"chat_id":7,"message_id":88}));
    }

    #[test]
    fn styled_unicode_credentials_normalize_for_inline_fsm_and_utf16_file_inputs() {
        let styled = "𝐔𝐬𝐞𝐫＠Ｅｘａｍｐｌｅ．ｔｅｓｔ｜p!*$｜𝑨𝒃𝑪𝒅𝒉ﬃ!*$+/=_-012｜Ｃｌｉｅｎｔ｜ｃｏｎｓｕｍｅｒｓ";
        let utf16 = [
            vec![0xff, 0xfe],
            styled
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        ]
        .concat();
        let fsm_message = json!({"text": styled});
        let ImportInput::Text(fsm) = import_input(&fsm_message) else {
            panic!("expected text")
        };
        for (input, line) in [
            (fsm, 1),
            (import_command_input(&format!("/them\n{styled}")), 2),
            (decode_text(&utf16), 1),
        ] {
            let parsed = parse_import(&input).unwrap();
            assert_eq!(parsed.rows.len(), 1);
            assert_eq!(parsed.rows[0].line, line);
            let account = parsed.rows[0].account.as_ref().unwrap();
            assert_eq!(account.email, "User@Example.test");
            assert_eq!(account.refresh_token, "AbCdhffi!*$+/=_-012");
            assert_eq!(account.client_id, "Client");
            assert_eq!(account.tenant_id, "consumers");
            assert_eq!(
                account.raw_input,
                "User@Example.test|p!*$|AbCdhffi!*$+/=_-012|Client|consumers"
            );
        }
    }

    #[test]
    fn telegram_rich_entities_and_literal_punctuation_do_not_rewrite_credentials() {
        let plain = "User@Example.test|P!*$_|AbCd!*$|Client";
        let plain_parsed = parse_import(plain).unwrap();
        let plain_account = plain_parsed.rows[0].account.as_ref().unwrap();
        for native_style in ["bold", "italic"] {
            let message = json!({
                "text": plain,
                "entities": [
                    {"type":native_style,"offset":0,"length":17},
                    {"type":native_style,"offset":24,"length":7}
                ]
            });
            let ImportInput::Text(input) = import_input(&message) else {
                panic!("expected text")
            };
            assert_eq!(input.as_bytes(), plain.as_bytes());
            let parsed = parse_import(&input).unwrap();
            let account = parsed.rows[0].account.as_ref().unwrap();
            assert_eq!(account.email.as_bytes(), plain_account.email.as_bytes());
            assert_eq!(
                account.refresh_token.as_bytes(),
                plain_account.refresh_token.as_bytes()
            );
            assert_eq!(
                account.client_id.as_bytes(),
                plain_account.client_id.as_bytes()
            );
            assert_eq!(
                account.raw_input.as_bytes(),
                plain_account.raw_input.as_bytes()
            );
        }
        // Literal punctuation is a separate case from Telegram's native styles.
        let value = "User@Example.test|P!*$_|**AbCd!*$**|Client";
        let message = json!({
            "text": value,
            "entities": [
                {"type":"bold","offset":0,"length":4},
                {"type":"italic","offset":24,"length":10}
            ]
        });
        assert_eq!(message_text(&message), value);
        let ImportInput::Text(input) = import_input(&message) else {
            panic!("expected text")
        };
        let parsed = parse_import(&input).unwrap();
        let account = parsed.rows[0].account.as_ref().unwrap();
        assert_eq!(account.email, "User@Example.test");
        assert_eq!(account.refresh_token, "**AbCd!*$**");
        assert_eq!(account.raw_input, value);
        let decorated = parse_import("User@Example.test|p|A\u{20dd}!*$|Client").unwrap();
        assert_eq!(
            decorated.rows[0].account.as_ref().unwrap().refresh_token,
            "A\u{20dd}!*$"
        );
    }

    #[test]
    fn txt_caption_import_commands_keep_document_and_telegram_formatting_metadata_separate() {
        for command in ["/them", "/addmail@OurBot"] {
            let message = json!({
                "caption": command,
                "caption_entities": [{"type":"bold","offset":0,"length":command.len()}],
                "document": {"file_id":"synthetic-file", "file_name":"accounts.txt", "file_size":200}
            });
            let (parsed, _) = parse_command(message_text(&message), "ourbot");
            assert!(matches!(parsed.as_deref(), Some("them" | "addmail")));
            let ImportInput::Document(document) = import_input(&message) else {
                panic!("expected document")
            };
            assert_eq!(document["file_id"], "synthetic-file");
            assert_eq!(document["file_name"], "accounts.txt");
        }
    }

    #[test]
    fn import_line_numbers_preserve_inline_command_and_blank_input_lines() {
        let input = "/them\n\nbad|private-value\nfirst@example.test|pw|token|client\n\nsecond@example.test|pw|token2|client";
        let parsed = parse_import(&import_command_input(input)).unwrap();
        assert_eq!(
            parsed.rows.iter().map(|row| row.line).collect::<Vec<_>>(),
            vec![3, 4, 6]
        );
        assert_eq!(parsed.blank_lines, 3);
        assert_eq!(
            parse_import(&import_command_input(
                "/addmail first@example.test|pw|token|client"
            ))
            .unwrap()
            .rows[0]
                .line,
            1
        );
        assert!(parsed.rows[0].account.is_err());
    }

    #[tokio::test]
    async fn validated_import_saves_only_successes_in_order_with_rotation_and_duplicate_rows() {
        let parsed = parse_import("\nfirst@example.test|pw-one|token|client\nfirst@example.test|pw-two|token|client\nbad|private-value\n\nblocked@example.test|pw|token-b|client\nlast@example.test|pw|token-c|client").unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let saved = Arc::new(Mutex::new(Vec::new()));
        let snapshots = Arc::new(Mutex::new(Vec::new()));
        let (cancel, _) = watch::channel(false);
        let report = validated_import(
            parsed,
            cancel,
            {
                let calls = calls.clone();
                move |mut account: NewAccount| {
                    let calls = calls.clone();
                    async move {
                        calls.lock().await.push(account.email.clone());
                        if account.email.starts_with("first") {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        if account.email.starts_with("blocked") {
                            return Err(
                                crate::import_validation::AccountValidationError::Permissions
                                    .to_string(),
                            );
                        }
                        account.refresh_token = "rotated-token".into();
                        Ok(account)
                    }
                }
            },
            {
                let saved = saved.clone();
                move |account| {
                    let saved = saved.clone();
                    async move {
                        saved.lock().await.push(account);
                        Ok(())
                    }
                }
            },
            {
                let snapshots = snapshots.clone();
                move |progress| {
                    let snapshots = snapshots.clone();
                    async move {
                        snapshots.lock().await.push(progress);
                    }
                }
            },
        )
        .await;
        assert_eq!(
            (report.total, report.checked, report.saved, report.rejected),
            (5, 5, 3, 2)
        );
        assert!(!report.cancelled);
        assert_eq!(
            calls.lock().await.len(),
            3,
            "duplicate credentials must share one probe"
        );
        let saved = saved.lock().await;
        assert_eq!(
            saved.iter().map(|a| a.email.as_str()).collect::<Vec<_>>(),
            vec![
                "first@example.test",
                "first@example.test",
                "last@example.test"
            ]
        );
        assert!(saved.iter().all(|a| a.refresh_token == "rotated-token"));
        assert!(saved[0].raw_input.contains("pw-one|token"));
        assert!(saved[1].raw_input.contains("pw-two|token"));
        assert_eq!(
            report
                .errors
                .iter()
                .map(|(line, _)| *line)
                .collect::<Vec<_>>(),
            vec![4, 6]
        );
        let message = report.text(true).text;
        assert!(message.contains("Dòng 6: Tài khoản chưa có quyền"));
        for secret in [
            "private-value",
            "pw-one",
            "rotated-token",
            "first@example.test",
        ] {
            assert!(!message.contains(secret));
        }
        assert_eq!(
            snapshots.lock().await.len(),
            1,
            "quick imports do not flood Telegram progress"
        );
    }

    #[tokio::test]
    async fn import_cancel_drains_validated_buffer_and_never_starts_remaining_probes() {
        let parsed = parse_import("slow@example.test|pw|slow|client\nready@example.test|pw|ready|client\nnever@example.test|pw|never|client").unwrap();
        let ready = Arc::new(tokio::sync::Notify::new());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let saved = Arc::new(Mutex::new(Vec::new()));
        let (cancel, _) = watch::channel(false);
        let cancel_task = tokio::spawn({
            let ready = ready.clone();
            let cancel = cancel.clone();
            async move {
                ready.notified().await;
                cancel.send_replace(true);
            }
        });
        let report = validated_import(
            parsed,
            cancel,
            {
                let ready = ready.clone();
                let calls = calls.clone();
                move |mut account: NewAccount| {
                    let ready = ready.clone();
                    let calls = calls.clone();
                    async move {
                        calls.lock().await.push(account.email.clone());
                        if account.email.starts_with("slow") {
                            std::future::pending::<()>().await;
                        }
                        account.refresh_token = "rotated-before-cancel".into();
                        ready.notify_one();
                        Ok(account)
                    }
                }
            },
            {
                let saved = saved.clone();
                move |account| {
                    let saved = saved.clone();
                    async move {
                        saved.lock().await.push(account);
                        Ok(())
                    }
                }
            },
            |_| async {},
        )
        .await;
        cancel_task.await.unwrap();
        assert_eq!((report.checked, report.saved, report.rejected), (1, 1, 0));
        assert!(report.cancelled);
        assert_eq!(calls.lock().await.len(), 2);
        let saved = saved.lock().await;
        assert_eq!(saved[0].email, "ready@example.test");
        assert_eq!(saved[0].refresh_token, "rotated-before-cancel");
    }

    #[tokio::test]
    async fn import_cancel_before_worker_subscribes_prevents_all_probes_and_saves() {
        let parsed = parse_import("never@example.test|pw|token|client").unwrap();
        let (cancel, receiver) = watch::channel(false);
        drop(receiver);
        cancel.send_replace(true);
        let report = validated_import(
            parsed,
            cancel,
            |_| async {
                panic!("cancelled batch must not probe");
                #[allow(unreachable_code)]
                Ok(NewAccount {
                    email: String::new(),
                    refresh_token: String::new(),
                    client_id: String::new(),
                    tenant_id: String::new(),
                    raw_input: String::new(),
                })
            },
            |_| async {
                panic!("cancelled batch must not save");
                #[allow(unreachable_code)]
                Ok(())
            },
            |_| async {},
        )
        .await;
        assert!(report.cancelled);
        assert_eq!((report.checked, report.saved, report.rejected), (0, 0, 0));
    }

    #[tokio::test]
    async fn import_save_permission_failure_stops_new_probes_without_claiming_saved_rows() {
        let parsed = parse_import("one@example.test|pw|a|client\ntwo@example.test|pw|b|client\nnever@example.test|pw|c|client").unwrap();
        let calls = Arc::new(Mutex::new(0));
        let (cancel, _) = watch::channel(false);
        let report = validated_import(
            parsed,
            cancel,
            {
                let calls = calls.clone();
                move |account| {
                    let calls = calls.clone();
                    async move {
                        *calls.lock().await += 1;
                        Ok(account)
                    }
                }
            },
            |_| async { Err("Quyền thêm tài khoản đã bị thu hồi; chưa lưu.".into()) },
            |_| async {},
        )
        .await;
        assert!(report.cancelled);
        assert_eq!(report.saved, 0);
        assert!(report.rejected > 0);
        assert!(*calls.lock().await <= 2);
    }

    #[test]
    fn feature_list_includes_generic_features_and_distinct_statuses() {
        let features = vec![
            ("disabled".into(), false, true),
            ("generic".into(), true, true),
            ("readmail".into(), true, true),
            ("restricted".into(), true, false),
        ];
        let text = format_features(&features, false);
        assert!(text.text.contains("disabled: Tắt (toàn cục)"));
        assert!(text.text.contains("generic: Được phép"));
        assert!(text.text.contains("readmail: Tắt cho bot này"));
        assert!(text.text.contains("restricted: Bị chặn"));
        assert!(
            format_features(&features, true)
                .text
                .contains("readmail: Được phép")
        );
        assert_eq!(
            format_features(&[], true).text,
            "Chưa có tính năng nào được cài đặt."
        );
    }
    #[tokio::test]
    async fn bulk_scans_overlap_two_reads_globally_and_preserve_account_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _background_test = crate::import_validation::background_test_guard().await;
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Semaphore::new(0));
        let mut tasks = Vec::new();
        for base in [0, 10] {
            let (active, maximum, started, release) = (
                active.clone(),
                maximum.clone(),
                started.clone(),
                release.clone(),
            );
            tasks.push(tokio::spawn(async move {
                ordered_bulk_reads([base, base + 1, base + 2], move |id| {
                    let (active, maximum, started, release) = (
                        active.clone(),
                        maximum.clone(),
                        started.clone(),
                        release.clone(),
                    );
                    async move {
                        let _slot = bulk_io_slots().acquire_owned().await.unwrap();
                        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                        maximum.fetch_max(current, Ordering::SeqCst);
                        started.fetch_add(1, Ordering::SeqCst);
                        release.acquire().await.unwrap().forget();
                        active.fetch_sub(1, Ordering::SeqCst);
                        id
                    }
                })
                .collect::<Vec<_>>()
                .await
            }));
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while started.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(started.load(Ordering::SeqCst), 2);
        assert_eq!(maximum.load(Ordering::SeqCst), 2);
        release.add_permits(6);
        assert_eq!(tasks.remove(0).await.unwrap(), vec![0, 1, 2]);
        assert_eq!(tasks.remove(0).await.unwrap(), vec![10, 11, 12]);
        assert_eq!(maximum.load(Ordering::SeqCst), 2);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }
    #[test]
    fn explicit_export_preserves_v1_group_destination_and_copyable_original_line() {
        let account = MailAccount {
            id: 9,
            user_id: 7,
            email: "fixture@example.test".into(),
            refresh_token: "fixture-refresh".into(),
            client_id: "fixture-client".into(),
            tenant_id: "consumers".into(),
            raw_input: "fixture@example.test|fixture-password|fixture-refresh|fixture-client"
                .into(),
            note: "Ghi chú thử nghiệm".into(),
        };
        for (chat, group) in [(-100123, true), (123, false)] {
            let ctx = Context {
                chat,
                message: 10,
                telegram_id: 123,
                user: User {
                    id: 7,
                    telegram_id: 123,
                    is_banned: false,
                    is_admin: false,
                },
                group,
                callback: true,
                received_at: Instant::now(),
            };
            let reply = format_export(&ctx, &account);
            assert_eq!(reply.chat, chat);
            assert!(reply.text.text.contains(&account.raw_input));
            assert!(reply.text.entities.iter().any(|e| e["type"] == "code"));
            assert!(reply.text.text.contains(&account.note));
        }
    }
    #[tokio::test]
    async fn cancelled_mail_read_still_persists_rotation_before_worker_finishes() {
        let (cancel, mut cancelled) = watch::channel(false);
        let entered = Arc::new(tokio::sync::Notify::new());
        let signal = entered.clone();
        let persisted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saved = persisted.clone();
        let task = tokio::spawn(async move {
            read_and_persist_on_cancel(
                async {
                    signal.notify_one();
                    std::future::pending::<()>().await
                },
                async {
                    saved.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
                &mut cancelled,
            )
            .await
        });
        entered.notified().await;
        cancel.send(true).unwrap();
        let (result, status) = task.await.unwrap();
        assert!(result.is_none());
        assert!(status.is_ok());
        assert!(persisted.load(std::sync::atomic::Ordering::SeqCst));
    }
    #[test]
    fn formatted_chunks_preserve_utf16_code_entities_and_untrusted_text() {
        let mut text = RichText::plain("🦀 <b>untrusted</b> ");
        text.code(&"00🦀12".repeat(900));
        text.bold("\nNguồn <script> vẫn là văn bản");
        let chunks = text.chunks(3500);
        assert_eq!(
            chunks.iter().map(|c| c.text.as_str()).collect::<String>(),
            text.text
        );
        for chunk in &chunks {
            let units: Vec<u16> = chunk.text.encode_utf16().collect();
            assert!(units.len() <= 3500);
            for entity in &chunk.entities {
                let start = entity["offset"].as_u64().unwrap() as usize;
                let end = start + entity["length"].as_u64().unwrap() as usize;
                assert!(end <= units.len());
                assert!(String::from_utf16(&units[start..end]).is_ok());
            }
        }
        assert_eq!(chunks[0].entities[0]["type"], "code");
    }
    #[test]
    fn v1_codes_include_copyable_value_context_and_sender() {
        let message = MailMessage {
            id: "test".into(),
            subject: "Verify email".into(),
            from_name: "Example".into(),
            from_address: "verify@example.test".into(),
            date: "2026-01-01".into(),
            snippet: String::new(),
            body: String::new(),
            content_type: "text".into(),
            code: Some(crate::mail::Code {
                value: "001234".into(),
                context: "Mã xác nhận của bạn".into(),
            }),
        };
        let text = format_codes("me@example.test", &[message], false);
        assert!(text.text.contains("001234"));
        assert!(text.text.contains("Ngữ cảnh: Mã xác nhận"));
        assert!(text.text.contains("verify@example.test"));
        let code = text.entities.iter().find(|e| e["type"] == "code").unwrap();
        let units: Vec<_> = text.text.encode_utf16().collect();
        let start = code["offset"].as_u64().unwrap() as usize;
        let length = code["length"].as_u64().unwrap() as usize;
        assert_eq!(
            String::from_utf16(&units[start..start + length]).unwrap(),
            "001234"
        );
    }
    #[test]
    fn detail_links_use_private_webview_and_group_url_with_back_button() {
        let links = vec![(
            "example.test".into(),
            "https://example.test/verify?key=abc".into(),
        )];
        let private = detail_keyboard(1, 2, &links, false);
        let group = detail_keyboard(1, 2, &links, true);
        assert!(
            private["inline_keyboard"][0][0]["web_app"]["url"]
                .as_str()
                .unwrap()
                .starts_with("https://")
        );
        assert_eq!(
            group["inline_keyboard"][0][0]["url"],
            "https://example.test/verify?key=abc"
        );
        assert_eq!(
            group["inline_keyboard"][1][0]["callback_data"],
            "rm:acc:1:2"
        );
    }
    #[test]
    fn importer_matches_v1_bidi_and_reseller_fields() {
        let parsed = parse_import(
            "\u{202e}A@example.com|password|\u{2064}token|client|reseller@example.com|extra",
        )
        .unwrap();
        assert_eq!(parsed.rows.len(), 1);
        let account = parsed.rows[0].account.as_ref().unwrap();
        assert_eq!(account.email, "A@example.com");
        assert_eq!(account.refresh_token, "token");
        assert_eq!(account.tenant_id, "consumers");
    }
    #[tokio::test]
    async fn fast_mail_skips_loading_request_completely() {
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let progress_called = called.clone();
        let (result, id) = with_delayed_progress(
            async { 42 },
            async move {
                progress_called.store(true, std::sync::atomic::Ordering::SeqCst);
                Some(5)
            },
            Duration::from_millis(300),
        )
        .await;
        assert_eq!(result, 42);
        assert_eq!(id, None);
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
    }
    #[tokio::test]
    async fn delayed_loading_overlaps_fetch_then_edits_in_order_on_local_telegram_mock() {
        use axum::{Json, Router, extract::Path, routing::post};
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let progress_started = Arc::new(tokio::sync::Notify::new());
        let handler_events = events.clone();
        let handler_started = progress_started.clone();
        let app = Router::new().route(
            "/{method}",
            post(move |Path(method): Path<String>, Json(body): Json<Value>| {
                let events = handler_events.clone();
                let started = handler_started.clone();
                async move {
                    if method == "sendMessage" {
                        events.lock().await.push("loading_started".into());
                        started.notify_one();
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        events.lock().await.push("loading_delivered".into());
                        Json(json!({"ok":true,"result":{"message_id":51}}))
                    } else {
                        assert_eq!(method, "editMessageText");
                        assert_eq!(body["message_id"], 51);
                        assert_eq!(body["text"], "Kết quả");
                        events.lock().await.push("result_edited".into());
                        Json(json!({"ok":true,"result":{"message_id":51}}))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = Api {
            client: reqwest::Client::new(),
            api_base: format!("http://{address}").into(),
            file_base: format!("http://{address}/file").into(),
        };
        let read_events = events.clone();
        let progress = async {
            api.send_rich(1, &RichText::plain("Đang đọc mail…"), None, None)
                .await
                .unwrap()
                .first()
                .copied()
        };
        let work = async {
            progress_started.notified().await;
            read_events.lock().await.push("fetch_completed".into());
            42
        };
        let (result, id) = tokio::time::timeout(
            Duration::from_secs(2),
            with_delayed_progress(work, progress, Duration::from_millis(5)),
        )
        .await
        .unwrap();
        assert_eq!(result, 42);
        assert_eq!(id, Some(51));
        api.send_rich(1, &RichText::plain("Kết quả"), None, id)
            .await
            .unwrap();
        assert_eq!(
            *events.lock().await,
            vec![
                "loading_started",
                "fetch_completed",
                "loading_delivered",
                "result_edited"
            ]
        );
        server.abort();
    }

    #[test]
    fn detail_keys_fit_callbacks_and_isolate_owners_and_messages() {
        let now = Instant::now();
        let mut cache = DetailCache::default();
        let key = cache
            .insert("secret", i64::MAX, 9, "long-message-id", now)
            .unwrap();
        assert!(format!("rm:detail:{}:{key}", i64::MAX).len() <= 64);
        assert_eq!(
            cache.get(&key, i64::MAX, now).unwrap().message_id,
            "long-message-id"
        );
        assert!(cache.get(&key, 8, now).is_none());
        assert_ne!(
            key,
            cache
                .insert("secret", i64::MAX, 9, "other-message-id", now)
                .unwrap()
        );
        assert_ne!(
            key,
            cache
                .insert("secret", i64::MAX, 10, "long-message-id", now)
                .unwrap()
        );
        assert!(
            cache
                .insert("secret", 1, 1, &"x".repeat(MAX_DETAIL_ID_BYTES + 1), now)
                .is_none()
        );
    }
    #[test]
    fn detail_cache_expires_and_evicts_without_growing_on_duplicate_insert() {
        let now = Instant::now();
        let mut cache = DetailCache::default();
        let first = cache.insert("secret", 1, 1, "first", now).unwrap();
        for _ in 0..10 {
            assert_eq!(first, cache.insert("secret", 1, 1, "first", now).unwrap());
        }
        assert_eq!(cache.oldest.len(), 1);
        assert!(cache.get(&first, 1, now + DETAIL_CACHE_TTL).is_none());
        for i in 0..DETAIL_CACHE_CAPACITY {
            cache
                .insert("secret", 1, 1, &format!("message-{i}"), now)
                .unwrap();
        }
        assert_eq!(cache.entries.len(), DETAIL_CACHE_CAPACITY);
        assert_eq!(cache.oldest.len(), DETAIL_CACHE_CAPACITY);
        assert!(cache.get(&first, 1, now).is_none());
        cache
            .insert("secret", 1, 1, "fresh", now + DETAIL_CACHE_TTL)
            .unwrap();
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.oldest.len(), 1);
    }
    #[tokio::test]
    async fn stopping_bot_cancels_its_background_jobs() {
        let task = tokio::spawn(std::future::pending::<()>());
        let jobs = Arc::new(std::sync::Mutex::new(vec![task.abort_handle()]));
        {
            let _guard = JobGuard(jobs);
        }
        assert!(task.await.unwrap_err().is_cancelled());
    }
    #[test]
    fn unrecognized_tenant_falls_back_without_echoing_credentials() {
        let parsed = parse_import("a@example.com|pw|secret|client|not-a-tenant").unwrap();
        assert_eq!(
            parsed.rows[0].account.as_ref().unwrap().tenant_id,
            "consumers"
        );
    }
    #[test]
    fn command_mentions_are_not_misrouted() {
        assert_eq!(
            parse_command("/mail@OurBot 3 5", "ourbot"),
            (Some("mail".into()), "3 5".into())
        );
        assert_eq!(parse_command("/mail@OtherBot 3", "ourbot").0, None);
    }
    #[test]
    fn unicode_chunks_obey_telegram_utf16_limit() {
        let value = "a🦀Tiếng Việt\n".repeat(1000);
        let chunks = split_text(&value, 3500);
        assert!(chunks.iter().all(|v| v.encode_utf16().count() <= 3500));
        assert_eq!(chunks.concat(), value);
    }
    #[test]
    fn parse_import_handles_unicode_bom_and_never_echoes_secrets() {
        let text = "\u{feff} Ａ＠example.com|password|refresh_secret|client\nbroken|supersecret\n";
        let parsed = parse_import(text).unwrap();
        assert_eq!(parsed.rows.len(), 2);
        let account = parsed.rows[0].account.as_ref().unwrap();
        assert_eq!(account.email, "A@example.com");
        assert_eq!(account.refresh_token, "refresh_secret");
        assert!(
            !parsed.rows[1]
                .account
                .as_ref()
                .err()
                .unwrap()
                .contains("supersecret")
        );
    }
    #[test]
    fn new_callbacks_fit_telegram_limit_and_bind_owner() {
        let data = cb("more", i64::MAX, Some(i64::MAX), Some(1000));
        assert!(data.len() <= 64);
        assert!(data.contains(&i64::MAX.to_string()));
    }
    #[test]
    fn utf16_file_import() {
        let bytes: Vec<u8> = [
            vec![0xff, 0xfe],
            "tài khoản"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect(),
        ]
        .concat();
        assert_eq!(decode_text(&bytes), "tài khoản");
    }
    #[test]
    fn import_rejects_excess_input_before_processing() {
        assert!(parse_import(&"x".repeat(MAX_IMPORT + 1)).is_err());
    }
}
