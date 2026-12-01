//! Bounded asynchronous Microsoft Graph / IMAP mailbox access.
//!
//! Cache locks are per account, not global. No background mailbox scanning and no
//! IMAP SEARCH ALL: only the requested window is fetched in one protocol command.
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::{
        Arc, LazyLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    db::NewAccount,
    import_validation::{AccountValidationError, ValidationRegistry, shared_background_slots},
};
use anyhow::{Context, Result, anyhow, bail};
use async_imap::imap_proto::{BodyStructure, ContentEncoding, MessageSection, SectionPath};
use futures_util::TryStreamExt;
use mailparse::MailHeaderMap;
use regex::Regex;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    net::TcpStream,
    sync::{Mutex, Semaphore},
    time::timeout,
};

const GRAPH_SCOPE: &str = "https://graph.microsoft.com/Mail.Read offline_access";
const OUTLOOK_SCOPE: &str = "https://outlook.office.com/Mail.Read offline_access";
const IMAP_SCOPE: &str = "https://outlook.office.com/IMAP.AccessAsUser.All offline_access";
const MAX_PAGE: usize = 51;
const PREVIEW_BYTES: usize = 131_072;
const DETAIL_BYTES: usize = 2_097_152;
const MIME_HEADER_BYTES: usize = 65_536;
const MAX_HTTP_BYTES: usize = 4_194_304;
const IMAP_IDLE_CAPACITY: usize = 32;
const IMAP_IDLE_TTL: Duration = Duration::from_secs(90);
static NEXT_CREDENTIAL_GENERATION: AtomicU64 = AtomicU64::new(1);

type ImapStream = tokio_rustls::client::TlsStream<TcpStream>;
type ImapSession = async_imap::Session<tokio_rustls::client::TlsStream<TcpStream>>;

/// Deliberately not Debug: credentials must never appear in diagnostics.
#[derive(Clone)]
pub struct MailCredentials {
    pub account_id: i64,
    pub email: String,
    pub refresh_token: String,
    pub client_id: String,
    pub tenant_id: String,
    /// Only used when explicitly configured; never inferred from old raw_input.
    pub password: Option<String>,
    pub imap_host: Option<String>,
    pub imap_port: u16,
}

#[derive(Clone, Debug)]
pub struct MailOptions {
    pub request_timeout_secs: u64,
    pub operation_timeout_secs: u64,
    pub max_concurrent: usize,
    pub token_concurrency: usize,
    pub cache_capacity: usize,
}
impl Default for MailOptions {
    fn default() -> Self {
        Self {
            request_timeout_secs: 12,
            operation_timeout_secs: 40,
            max_concurrent: 32,
            token_concurrency: 8,
            cache_capacity: 2048,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Code {
    pub value: String,
    pub context: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MailMessage {
    pub id: String,
    pub subject: String,
    pub from_name: String,
    pub from_address: String,
    pub date: String,
    pub snippet: String,
    pub body: String,
    pub content_type: String,
    pub code: Option<Code>,
}

/// The caller must persist rotated_refresh_token with a compare-and-swap against
/// the credential used for this request. Its Debug output excludes the token.
pub struct MailRead {
    pub messages: Vec<MailMessage>,
    pub rotated_refresh_token: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
    Graph,
    Outlook,
    Imap,
}
#[derive(Clone)]
struct CachedToken {
    access: String,
    expires: Instant,
}
struct AccountState {
    generation: u64,
    source_refresh: String,
    current_refresh: String,
    baseline: Option<CachedToken>,
    baseline_provider: Option<Provider>,
    graph: Option<CachedToken>,
    outlook: Option<CachedToken>,
    imap: Option<CachedToken>,
    preferred: Provider,
    blocked_until: Option<Instant>,
    last_used: Instant,
}
impl AccountState {
    fn new(refresh: &str) -> Self {
        Self {
            generation: NEXT_CREDENTIAL_GENERATION.fetch_add(1, Ordering::Relaxed),
            source_refresh: refresh.into(),
            current_refresh: refresh.into(),
            baseline: None,
            baseline_provider: None,
            graph: None,
            outlook: None,
            imap: None,
            preferred: Provider::Graph,
            blocked_until: None,
            last_used: Instant::now(),
        }
    }
    fn sync_credentials(&mut self, refresh: &str) {
        // A persisted rotation keeps the existing cached access tokens. A user
        // replacing credentials invalidates them immediately.
        if refresh != self.source_refresh && refresh != self.current_refresh {
            *self = Self::new(refresh);
        } else if refresh == self.current_refresh {
            self.source_refresh = refresh.into();
        }
        self.last_used = Instant::now();
    }
}

struct Inner {
    http: Client,
    token_base: String,
    graph_base: String,
    outlook_base: String,
    options: MailOptions,
    work: Semaphore,
    tokens: Semaphore,
    limits: Mutex<(usize, usize)>,
    states: Mutex<HashMap<u64, Arc<Mutex<AccountState>>>>,
    rotations: Mutex<HashMap<u64, (String, String)>>,
    imap_pool: Arc<ImapPool<ImapStream>>,
    validations: ValidationRegistry<AccountState>,
}
#[derive(Clone)]
pub struct MailService {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct RemoteError {
    operation: &'static str,
    status: StatusCode,
    code: String,
    oauth_code: Option<u64>,
    retry_after: Option<u64>,
}
impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} HTTP {} ({})",
            self.operation,
            self.status.as_u16(),
            self.code
        )?;
        if let Some(code) = self.oauth_code {
            write!(f, "; AADSTS{code}")?;
        }
        if let Some(seconds) = self.retry_after {
            write!(f, "; thử lại sau {seconds}s")?;
        }
        Ok(())
    }
}
impl std::error::Error for RemoteError {}

#[derive(Debug)]
struct MailNetworkError {
    timed_out: bool,
}
impl From<reqwest::Error> for MailNetworkError {
    fn from(error: reqwest::Error) -> Self {
        Self {
            timed_out: error.is_timeout(),
        }
    }
}
impl std::fmt::Display for MailNetworkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.timed_out {
            "Máy chủ mail quá thời gian phản hồi"
        } else {
            "Không kết nối được máy chủ mail"
        })
    }
}
impl std::error::Error for MailNetworkError {}

#[derive(Debug)]
struct ImapAuthenticationDenied;
impl std::fmt::Display for ImapAuthenticationDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IMAP từ chối đăng nhập; kiểm tra quyền truy cập hộp thư")
    }
}
impl std::error::Error for ImapAuthenticationDenied {}

#[derive(Clone, Copy, Debug)]
enum MailContentError {
    TooLarge,
    Incomplete,
}
impl MailContentError {
    fn safe_message(self) -> &'static str {
        match self {
            Self::TooLarge => {
                "Nội dung thư vượt giới hạn hiển thị; hãy mở thư trong ứng dụng mail."
            }
            Self::Incomplete => "Máy chủ trả nội dung thư bị thiếu; vui lòng tải lại.",
        }
    }
}
impl std::fmt::Display for MailContentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.safe_message())
    }
}
impl std::error::Error for MailContentError {}

/// Only fixed, typed presentation failures are safe to show to users. Never
/// expose arbitrary provider/HTTP/MIME error text through this helper.
pub fn safe_mail_error(error: &anyhow::Error) -> Option<&'static str> {
    error
        .downcast_ref::<MailContentError>()
        .map(|error| error.safe_message())
}

fn validation_error(error: anyhow::Error) -> AccountValidationError {
    use AccountValidationError::*;
    if let Some(remote) = error.downcast_ref::<RemoteError>() {
        if remote.status == StatusCode::TOO_MANY_REQUESTS || remote.retry_after.is_some() {
            return Throttled;
        }
        if remote.status.is_server_error() {
            return Network;
        }
        if remote.operation == "OAuth" {
            if remote.oauth_code == Some(65001)
                || matches!(
                    remote.code.as_str(),
                    "invalid_scope" | "consent_required" | "invalid_resource" | "access_denied"
                )
            {
                return Permissions;
            }
            if matches!(
                remote.code.as_str(),
                "invalid_grant" | "invalid_client" | "unauthorized_client"
            ) {
                return Credentials;
            }
        }
        return if matches!(remote.status.as_u16(), 401 | 403) {
            Permissions
        } else {
            Unknown
        };
    }
    if error.downcast_ref::<ImapReadTimeout>().is_some() {
        return Timeout;
    }
    if let Some(network) = error.downcast_ref::<MailNetworkError>() {
        return if network.timed_out { Timeout } else { Network };
    }
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        return if io.kind() == std::io::ErrorKind::TimedOut {
            Timeout
        } else {
            Network
        };
    }
    if error.downcast_ref::<ImapAuthenticationDenied>().is_some() {
        return Permissions;
    }
    if let Some(imap) = error.downcast_ref::<async_imap::error::Error>() {
        return match imap {
            async_imap::error::Error::Io(io) if io.kind() == std::io::ErrorKind::TimedOut => {
                Timeout
            }
            async_imap::error::Error::Io(_) | async_imap::error::Error::ConnectionLost => Network,
            async_imap::error::Error::No(_) | async_imap::error::Error::Bad(_) => Permissions,
            _ => Unknown,
        };
    }
    Unknown
}

impl MailService {
    pub fn new(options: MailOptions) -> Result<Self> {
        if options.max_concurrent == 0
            || options.token_concurrency == 0
            || options.cache_capacity == 0
            || options.request_timeout_secs == 0
            || options.operation_timeout_secs == 0
        {
            bail!("MailOptions phải lớn hơn 0");
        }
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(options.request_timeout_secs))
            .pool_max_idle_per_host(options.max_concurrent)
            .pool_idle_timeout(Duration::from_secs(90))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("mail-telegram-rust/1.0")
            .build()?;
        Ok(Self {
            inner: Arc::new(Inner {
                http,
                token_base: "https://login.microsoftonline.com".into(),
                graph_base: "https://graph.microsoft.com/v1.0/me/".into(),
                outlook_base: "https://outlook.office.com/api/v2.0/me/".into(),
                work: Semaphore::new(options.max_concurrent),
                tokens: Semaphore::new(options.token_concurrency),
                limits: Mutex::new((options.max_concurrent, options.token_concurrency)),
                options,
                states: Mutex::new(HashMap::new()),
                rotations: Mutex::new(HashMap::new()),
                imap_pool: ImapPool::new(IMAP_IDLE_CAPACITY, IMAP_IDLE_TTL),
                validations: ValidationRegistry::new(),
            }),
        })
    }

    /// Debug-build fixture hook. Production binaries have no endpoint override.
    #[cfg(debug_assertions)]
    pub fn with_test_endpoints(
        options: MailOptions,
        token_base: &str,
        graph_base: &str,
        outlook_base: &str,
    ) -> Result<Self> {
        for endpoint in [token_base, graph_base, outlook_base] {
            let url = reqwest::Url::parse(endpoint)?;
            anyhow::ensure!(
                url.scheme() == "http"
                    && matches!(url.host(),
                Some(url::Host::Ipv4(ip)) if ip.is_loopback())
                    || url.scheme() == "http"
                        && matches!(url.host(),
                Some(url::Host::Ipv6(ip)) if ip.is_loopback()),
                "Test endpoints must use loopback HTTP"
            );
        }
        let mut service = Self::new(options)?;
        let inner = Arc::get_mut(&mut service.inner).expect("new service");
        inner.token_base = token_base.trim_end_matches('/').into();
        inner.graph_base = graph_base.into();
        inner.outlook_base = outlook_base.into();
        Ok(service)
    }

    /// Verify actual mailbox access before storing an imported account. Empty
    /// mailboxes are valid. The original input is preserved for user exports.
    pub async fn validate_account(
        &self,
        item: &NewAccount,
    ) -> std::result::Result<NewAccount, AccountValidationError> {
        let normalized = crate::credential_text::normalize_new_account(item);
        let item = &normalized;
        if !item.email.contains('@')
            || item.email.len() > 320
            || item.refresh_token.trim().is_empty()
            || item.client_id.trim().is_empty()
            || item.client_id.len() > 255
            || item.tenant_id.len() > 255
        {
            return Err(AccountValidationError::Credentials);
        }
        let entry = self
            .inner
            .validations
            .entry(validation_key(item, &item.refresh_token), || {
                AccountState::new(&item.refresh_token)
            })?;
        timeout(
            Duration::from_secs(self.inner.options.operation_timeout_secs),
            async {
                // Duplicate credentials wait here before consuming background slots.
                // State survives cancellation so an already rotated token is retained.
                let mut state = entry.state.lock().await;
                let background = shared_background_slots();
                let _background = background
                    .acquire()
                    .await
                    .map_err(|_| AccountValidationError::Unknown)?;
                let _work = self
                    .inner
                    .work
                    .acquire()
                    .await
                    .map_err(|_| AccountValidationError::Unknown)?;
                let account = MailCredentials {
                    account_id: entry.id,
                    email: item.email.trim().to_lowercase(),
                    refresh_token: state.current_refresh.clone(),
                    client_id: item.client_id.clone(),
                    tenant_id: item.tenant_id.clone(),
                    password: None,
                    imap_host: None,
                    imap_port: 993,
                };
                let request = MailRequest {
                    limit: 1,
                    offset: 0,
                    id: None,
                    full_body: false,
                    check_only: true,
                };
                let result = self.read_operation(&account, &mut state, request).await;
                self.inner
                    .validations
                    .alias(validation_key(item, &state.current_refresh), &entry);
                result.map_err(validation_error)?;
                Ok(NewAccount {
                    email: item.email.clone(),
                    refresh_token: state.current_refresh.clone(),
                    client_id: item.client_id.clone(),
                    tenant_id: item.tenant_id.clone(),
                    raw_input: item.raw_input.clone(),
                })
            },
        )
        .await
        .map_err(|_| AccountValidationError::Timeout)?
    }

    /// Resize admission without discarding token caches or authenticated sessions.
    /// Reductions wait for occupied permits; existing reads are never cancelled.
    pub async fn reconfigure_limits(&self, workers: usize, tokens: usize) -> Result<()> {
        let workers = workers.clamp(4, 100);
        let tokens = tokens.clamp(1, 50);
        let mut limits = self.inner.limits.lock().await;
        if workers > limits.0 {
            self.inner.work.add_permits(workers - limits.0);
        } else if workers < limits.0 {
            self.inner
                .work
                .acquire_many((limits.0 - workers) as u32)
                .await?
                .forget();
        }
        // Commit each stage before the next await so cancellation is consistent.
        limits.0 = workers;
        if tokens > limits.1 {
            self.inner.tokens.add_permits(tokens - limits.1);
        } else if tokens < limits.1 {
            self.inner
                .tokens
                .acquire_many((limits.1 - tokens) as u32)
                .await?
                .forget();
        }
        limits.1 = tokens;
        Ok(())
    }

    pub async fn read(&self, account: &MailCredentials, limit: usize) -> Result<MailRead> {
        self.read_page(account, limit, 0).await
    }

    pub async fn read_page(
        &self,
        account: &MailCredentials,
        limit: usize,
        offset: usize,
    ) -> Result<MailRead> {
        if limit == 0 || limit > MAX_PAGE {
            bail!("Mỗi trang cần 1–51 thư");
        }
        self.operation(account, limit, offset, None, false).await
    }

    /// Scan message bodies instead of the short bodyPreview when requesting OTPs.
    /// IMAP results retain summaries after scanning; use detail for a full body.
    pub async fn read_codes(&self, account: &MailCredentials, limit: usize) -> Result<MailRead> {
        if limit == 0 || limit > 50 {
            bail!("Cần chọn 1–50 thư để tìm mã");
        }
        self.operation(account, limit, 0, None, true).await
    }

    pub async fn detail(&self, account: &MailCredentials, id: &str) -> Result<MailRead> {
        if id.is_empty() || id.len() > 2048 {
            bail!("ID thư không hợp lệ");
        }
        self.operation(account, 1, 0, Some(id), true).await
    }

    /// Optional cleanup after account deletion; in-flight reads keep their own Arc.
    pub async fn invalidate(&self, account: &MailCredentials) {
        self.inner
            .imap_pool
            .invalidate(credential_key(account))
            .await;
        self.inner
            .states
            .lock()
            .await
            .remove(&credential_key(account));
        self.inner
            .rotations
            .lock()
            .await
            .remove(&credential_key(account));
    }

    /// Fetch the latest rotation even if mailbox access failed or timed out.
    /// Callers should persist this with compare-and-swap after every operation.
    pub async fn rotated_refresh_token(&self, account: &MailCredentials) -> Option<String> {
        // This lock is never held across network IO, unlike the per-account lock.
        let rotations = self.inner.rotations.lock().await;
        let (source, current) = rotations.get(&credential_key(account))?;
        (source == &account.refresh_token && current != &account.refresh_token)
            .then(|| current.clone())
    }

    async fn operation(
        &self,
        account: &MailCredentials,
        limit: usize,
        offset: usize,
        id: Option<&str>,
        full_body: bool,
    ) -> Result<MailRead> {
        let started = Instant::now();
        let result = timeout(
            Duration::from_secs(self.inner.options.operation_timeout_secs),
            async {
                let state_ref = self.state(account).await?;
                // Acquire the per-account lock BEFORE the global work permit. Repeated
                // clicks on one mailbox cannot exhaust every available IO slot.
                let mut state = state_ref.lock().await;
                let previous_generation = state.generation;
                state.sync_credentials(&account.refresh_token);
                if state.generation != previous_generation {
                    self.inner
                        .imap_pool
                        .invalidate(credential_key(account))
                        .await;
                }
                if let Some(until) = state.blocked_until.filter(|until| *until > Instant::now()) {
                    bail!(
                        "Tài khoản này cần chờ {} giây trước khi thử lại",
                        until.saturating_duration_since(Instant::now()).as_secs() + 1
                    );
                }
                let _permit = self.inner.work.acquire().await?;
                let request = MailRequest {
                    limit,
                    offset,
                    id,
                    full_body,
                    check_only: false,
                };
                let result = self.read_operation(account, &mut state, request).await;
                match result {
                    Ok(messages) => Ok(MailRead {
                        messages,
                        rotated_refresh_token: (state.current_refresh != account.refresh_token)
                            .then(|| state.current_refresh.clone()),
                    }),
                    Err(error) => {
                        // Scope failures and network failures affect this mailbox only.
                        let delay = error
                            .downcast_ref::<RemoteError>()
                            .and_then(|remote| remote.retry_after)
                            .unwrap_or(3)
                            .clamp(1, 86_400);
                        state.blocked_until = Some(Instant::now() + Duration::from_secs(delay));
                        Err(error)
                    }
                }
            },
        )
        .await
        .map_err(|_| anyhow!("Đọc mail quá thời gian cho phép; hãy thử lại"))
        .and_then(|result| result);
        tracing::info!(
            account_id = account.account_id,
            elapsed_ms = started.elapsed().as_millis() as u64,
            success = result.is_ok(),
            "mail operation finished"
        );
        result
    }

    async fn state(&self, account: &MailCredentials) -> Result<Arc<Mutex<AccountState>>> {
        let key = credential_key(account);
        let mut states = self.inner.states.lock().await;
        if let Some(state) = states.get(&key) {
            return Ok(state.clone());
        }
        // Evict only idle entries so single-flight remains true during concurrent
        // operations. Active entries are bounded by caller admission/work limits.
        if states.len() >= self.inner.options.cache_capacity {
            let oldest = states
                .iter()
                .filter(|(_, state)| Arc::strong_count(state) == 1)
                .filter_map(|(key, state)| state.try_lock().ok().map(|s| (*key, s.last_used)))
                .min_by_key(|(_, instant)| *instant)
                .map(|(key, _)| key);
            if let Some(oldest) = oldest {
                states.remove(&oldest);
                self.inner.rotations.lock().await.remove(&oldest);
                self.inner.imap_pool.invalidate(oldest).await;
            } else {
                bail!("Có quá nhiều yêu cầu đọc mail đang xử lý; hãy thử lại sau");
            }
        }
        let state = Arc::new(Mutex::new(AccountState::new(&account.refresh_token)));
        states.insert(key, state.clone());
        Ok(state)
    }

    async fn read_operation(
        &self,
        account: &MailCredentials,
        state: &mut AccountState,
        request: MailRequest<'_>,
    ) -> Result<Vec<MailMessage>> {
        if account.refresh_token.is_empty() && account.password.is_some() {
            return self.imap(account, state, request).await;
        }
        self.ensure_baseline(account, state).await?;
        if request.id.is_some_and(|id| id.starts_with("imap:")) {
            return self.imap(account, state, request).await;
        }
        let preferred = if request.id.is_some_and(|id| id.starts_with("outlook:")) {
            Provider::Outlook
        } else if request.id.is_some() {
            Provider::Graph
        } else {
            state.preferred
        };
        let mut providers = vec![preferred];
        for provider in [Provider::Graph, Provider::Outlook, Provider::Imap] {
            if !providers.contains(&provider)
                && (request.id.is_none() || provider != Provider::Imap)
            {
                providers.push(provider);
            }
        }
        let mut last_error = None;
        for provider in providers {
            let result = match provider {
                Provider::Graph | Provider::Outlook => {
                    self.rest(account, state, request, provider).await
                }
                Provider::Imap => self.imap(account, state, request).await,
            };
            match result {
                Ok(messages) => {
                    state.preferred = provider;
                    return Ok(messages);
                }
                Err(error) if should_fallback(&error) => {
                    last_error = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("Không đọc được hộp thư")))
    }

    /// Preserve the original Python grant: a refresh without `scope` inherits the
    /// account's existing consent. Requesting Graph scope first rejects some valid
    /// Outlook/IMAP-only accounts before their usable access token is obtained.
    async fn ensure_baseline(
        &self,
        account: &MailCredentials,
        state: &mut AccountState,
    ) -> Result<()> {
        if state
            .baseline
            .as_ref()
            .is_some_and(|token| token.expires > Instant::now())
        {
            return Ok(());
        }
        let (token, hint) = self.exchange(account, state, None).await?;
        state.baseline_provider = hint;
        state.baseline = Some(token);
        if let Some(provider) = hint {
            state.preferred = provider;
        }
        Ok(())
    }

    async fn exchange(
        &self,
        account: &MailCredentials,
        state: &mut AccountState,
        scope: Option<&str>,
    ) -> Result<(CachedToken, Option<Provider>)> {
        if state.current_refresh.is_empty() || account.client_id.is_empty() {
            bail!("Thiếu refresh_token hoặc client_id");
        }
        let _permit = self.inner.tokens.acquire().await?;
        let tenant = valid_tenant(&account.tenant_id);
        let url = format!("{}/{tenant}/oauth2/v2.0/token", self.inner.token_base);
        let mut form = vec![
            ("client_id", account.client_id.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", state.current_refresh.as_str()),
        ];
        if let Some(scope) = scope {
            form.push(("scope", scope));
        }
        let response = self
            .inner
            .http
            .post(url)
            .form(&form)
            .send()
            .await
            .map_err(MailNetworkError::from)?;
        let value = read_json(response, "OAuth").await?;
        let access = value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .context("OAuth không trả về access_token")?
            .to_owned();
        if let Some(rotated) = value
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            state.current_refresh = rotated.to_owned();
            // Temporary imports own their state directly and never enter the
            // persisted-account maps. A cancellation cannot leak a temporary key.
            if account.account_id >= 0 {
                self.inner.rotations.lock().await.insert(
                    credential_key(account),
                    (account.refresh_token.clone(), rotated.to_owned()),
                );
            }
        }
        let hint = scope_provider(value.get("scope").and_then(Value::as_str).unwrap_or(""));
        let expires = value
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(3600);
        Ok((
            CachedToken {
                access,
                expires: Instant::now() + Duration::from_secs(expires.saturating_sub(60)),
            },
            hint,
        ))
    }

    async fn scoped_token(
        &self,
        account: &MailCredentials,
        state: &mut AccountState,
        provider: Provider,
    ) -> Result<String> {
        let scope = match provider {
            Provider::Graph => GRAPH_SCOPE,
            Provider::Outlook => OUTLOOK_SCOPE,
            Provider::Imap => IMAP_SCOPE,
        };
        let (token, _) = self.exchange(account, state, Some(scope)).await?;
        let access = token.access.clone();
        match provider {
            Provider::Graph => state.graph = Some(token),
            Provider::Outlook => state.outlook = Some(token),
            Provider::Imap => state.imap = Some(token),
        }
        Ok(access)
    }

    async fn token(
        &self,
        account: &MailCredentials,
        state: &mut AccountState,
        provider: Provider,
    ) -> Result<String> {
        let cached = match provider {
            Provider::Graph => &state.graph,
            Provider::Outlook => &state.outlook,
            Provider::Imap => &state.imap,
        };
        if let Some(token) = cached
            .as_ref()
            .filter(|token| token.expires > Instant::now())
        {
            return Ok(token.access.clone());
        }
        self.ensure_baseline(account, state).await?;
        let baseline = state
            .baseline
            .as_ref()
            .context("Thiếu token mặc định")?
            .clone();
        let hint = state.baseline_provider;
        // Outlook REST and IMAP historically share the outlook audience. An
        // opaque/no-scope token must also be tried before demanding new consent.
        let inherited = hint.is_none()
            || hint == Some(provider)
            || (provider == Provider::Imap && hint == Some(Provider::Outlook));
        if !inherited {
            match self.scoped_token(account, state, provider).await {
                Ok(access) => return Ok(access),
                // A failed *additional scope* must not discard the valid inherited
                // grant. This is distinct from a failed baseline refresh, which stops.
                Err(error) if is_scope_rejection(&error) => {}
                Err(error) => return Err(error),
            }
        }
        let access = baseline.access.clone();
        match provider {
            Provider::Graph => state.graph = Some(baseline),
            Provider::Outlook => state.outlook = Some(baseline),
            Provider::Imap => state.imap = Some(baseline),
        }
        Ok(access)
    }

    async fn rest(
        &self,
        account: &MailCredentials,
        state: &mut AccountState,
        request: MailRequest<'_>,
        provider: Provider,
    ) -> Result<Vec<MailMessage>> {
        let is_graph = provider == Provider::Graph;
        let operation = if is_graph { "Graph" } else { "Outlook" };
        let base = if is_graph {
            &self.inner.graph_base
        } else {
            &self.inner.outlook_base
        };
        let mut token = self.token(account, state, provider).await?;
        // An inherited token can have a different audience; try the appropriate
        // explicit scope once, then move on without unbounded retries.
        for attempt in 0..2 {
            let mut url = reqwest::Url::parse(base)?;
            {
                let mut path = url
                    .path_segments_mut()
                    .map_err(|_| anyhow!("Mail URL không hợp lệ"))?;
                path.pop_if_empty().push("messages");
                if let Some(id) = request.id {
                    path.push(id.strip_prefix("outlook:").unwrap_or(id));
                }
            }
            let fields = if request.check_only {
                if is_graph { "id" } else { "Id" }
            } else if is_graph {
                "id,subject,from,bodyPreview,receivedDateTime"
            } else {
                "Id,Subject,From,BodyPreview,DateTimeReceived"
            };
            let fields = if request.id.is_some() || request.full_body {
                format!("{fields},{}", if is_graph { "body" } else { "Body" })
            } else {
                fields.to_owned()
            };
            let mut call = self
                .inner
                .http
                .get(url)
                .bearer_auth(&token)
                .header(
                    "Prefer",
                    if request.id.is_some() {
                        "outlook.body-content-type=\"html\""
                    } else {
                        "outlook.body-content-type=\"text\""
                    },
                )
                .query(&[("$select", fields)]);
            if request.id.is_none() {
                call = call.query(&[
                    (
                        "$orderby",
                        if is_graph {
                            "receivedDateTime desc".into()
                        } else {
                            "DateTimeReceived desc".into()
                        },
                    ),
                    ("$top", request.limit.to_string()),
                    ("$skip", request.offset.to_string()),
                ]);
            }
            let response = call.send().await.map_err(MailNetworkError::from)?;
            if matches!(response.status().as_u16(), 401 | 403) && attempt == 0 {
                let original = read_json(response, operation)
                    .await
                    .expect_err("401/403 is an error");
                match self.scoped_token(account, state, provider).await {
                    Ok(access) => {
                        token = access;
                        continue;
                    }
                    Err(error) if is_scope_rejection(&error) => {
                        return Err(original.context(format!("Đổi scope {operation}: {error}")));
                    }
                    Err(error) => return Err(error),
                }
            }
            let value = read_json(response, operation).await?;
            let format = |message: &Value| {
                if is_graph {
                    graph_message(message)
                } else {
                    outlook_message(message)
                }
            };
            return if request.id.is_some() {
                Ok(vec![format(&value)])
            } else {
                let values = value
                    .get("value")
                    .and_then(Value::as_array)
                    .context("Máy chủ trả dữ liệu thư không hợp lệ")?;
                Ok(values.iter().take(request.limit).map(format).collect())
            };
        }
        bail!("Không thể xác thực {operation}")
    }

    async fn imap(
        &self,
        account: &MailCredentials,
        state: &mut AccountState,
        request: MailRequest<'_>,
    ) -> Result<Vec<MailMessage>> {
        let token = if account.refresh_token.is_empty() && account.password.is_some() {
            None
        } else {
            Some(self.token(account, state, Provider::Imap).await?)
        };
        let request_timeout = Duration::from_secs(self.inner.options.request_timeout_secs);
        if request.check_only {
            // Imports neither fetch mail bodies nor populate the live IMAP pool.
            return timeout(request_timeout, async {
                let mut session = open_imap(account, token.as_deref()).await?;
                validate_imap_session(&mut session).await?;
                Ok(Vec::new())
            })
            .await
            .map_err(|_| ImapReadTimeout)?;
        }
        let (result, phases) = pooled_imap_read(
            &self.inner.imap_pool,
            credential_key(account),
            state.generation,
            request,
            request_timeout,
            || open_imap(account, token.as_deref()),
        )
        .await?;
        tracing::info!(
            account_id = account.account_id,
            reused = phases.reused,
            reconnected = phases.reconnected,
            connect_ms = phases.connect_ms,
            fetch_ms = phases.fetch_ms,
            "imap phases"
        );
        state.preferred = Provider::Imap;
        Ok(result)
    }
}

fn validation_key(item: &NewAccount, refresh: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for field in [
        item.email.trim().to_lowercase().as_str(),
        item.client_id.as_str(),
        valid_tenant(&item.tenant_id).as_str(),
        refresh,
    ] {
        digest.update((field.len() as u64).to_le_bytes());
        digest.update(field.as_bytes());
    }
    digest.finalize().into()
}

trait ImapIo:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send + 'static
{
}
impl<T> ImapIo for T where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send + 'static
{
}

struct IdleImap<T: ImapIo> {
    session: async_imap::Session<T>,
    generation: u64,
    revoked: Arc<AtomicBool>,
    last_used: Instant,
}
struct ImapPoolState<T: ImapIo> {
    idle: HashMap<u64, IdleImap<T>>,
    // Weak tickets allow invalidation to revoke a checked-out socket without
    // retaining an unbounded account registry or waiting for its network lock.
    tickets: HashMap<u64, (u64, Weak<AtomicBool>)>,
}
struct ImapPool<T: ImapIo> {
    state: Mutex<ImapPoolState<T>>,
    capacity: usize,
    ttl: Duration,
    reaper_started: AtomicBool,
}
impl<T: ImapIo> ImapPool<T> {
    fn new(capacity: usize, ttl: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ImapPoolState {
                idle: HashMap::new(),
                tickets: HashMap::new(),
            }),
            capacity,
            ttl,
            reaper_started: AtomicBool::new(false),
        })
    }
    fn prune(&self, state: &mut ImapPoolState<T>, now: Instant) {
        state.idle.retain(|_, entry| {
            now.saturating_duration_since(entry.last_used) < self.ttl
                && !entry.revoked.load(Ordering::Acquire)
        });
        state.tickets.retain(|_, (_, weak)| weak.strong_count() > 0);
    }
    fn start_reaper(self: &Arc<Self>) {
        if self.reaper_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        let interval = self
            .ttl
            .min(Duration::from_secs(5))
            .max(Duration::from_millis(1));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(pool) = weak.upgrade() else {
                    break;
                };
                let mut state = pool.state.lock().await;
                pool.prune(&mut state, Instant::now());
                // Drop both the state guard and strong Arc before the next wait.
                // This task must not keep a stopped MailService or sockets alive.
            }
        });
    }
    async fn checkout(
        self: &Arc<Self>,
        key: u64,
        generation: u64,
    ) -> (Option<async_imap::Session<T>>, Arc<AtomicBool>) {
        self.start_reaper();
        let mut state = self.state.lock().await;
        self.prune(&mut state, Instant::now());
        let existing = state.tickets.get(&key).and_then(|(old_generation, weak)| {
            weak.upgrade().map(|ticket| (*old_generation, ticket))
        });
        let ticket = match existing {
            Some((old_generation, ticket))
                if old_generation == generation && !ticket.load(Ordering::Acquire) =>
            {
                ticket
            }
            Some((_, ticket)) => {
                ticket.store(true, Ordering::Release);
                Arc::new(AtomicBool::new(false))
            }
            None => Arc::new(AtomicBool::new(false)),
        };
        state
            .tickets
            .insert(key, (generation, Arc::downgrade(&ticket)));
        let session = state
            .idle
            .remove(&key)
            .filter(|entry| {
                entry.generation == generation
                    && Arc::ptr_eq(&entry.revoked, &ticket)
                    && !entry.revoked.load(Ordering::Acquire)
            })
            .map(|entry| entry.session);
        (session, ticket)
    }
    async fn checkin(
        &self,
        key: u64,
        generation: u64,
        ticket: Arc<AtomicBool>,
        session: async_imap::Session<T>,
    ) {
        let mut state = self.state.lock().await;
        self.prune(&mut state, Instant::now());
        let current = state
            .tickets
            .get(&key)
            .is_some_and(|(current_generation, weak)| {
                *current_generation == generation
                    && weak
                        .upgrade()
                        .is_some_and(|current| Arc::ptr_eq(&current, &ticket))
            });
        if !current || ticket.load(Ordering::Acquire) || self.capacity == 0 {
            return;
        }
        state.idle.remove(&key);
        if state.idle.len() >= self.capacity
            && let Some(oldest) = state
                .idle
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| *key)
        {
            state.idle.remove(&oldest);
        }
        state.idle.insert(
            key,
            IdleImap {
                session,
                generation,
                revoked: ticket,
                last_used: Instant::now(),
            },
        );
        self.prune(&mut state, Instant::now());
    }
    async fn invalidate(&self, key: u64) {
        let mut state = self.state.lock().await;
        if let Some((_, weak)) = state.tickets.remove(&key)
            && let Some(ticket) = weak.upgrade()
        {
            ticket.store(true, Ordering::Release);
        }
        state.idle.remove(&key);
    }
}

#[derive(Default)]
struct ImapPhases {
    reused: bool,
    reconnected: bool,
    connect_ms: u64,
    fetch_ms: u64,
}
#[derive(Debug)]
struct ImapReadTimeout;
impl std::fmt::Display for ImapReadTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IMAP quá thời gian cho phép")
    }
}
impl std::error::Error for ImapReadTimeout {}
fn stale_imap_connection(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ImapReadTimeout>().is_some()
        || error
            .downcast_ref::<async_imap::error::Error>()
            .is_some_and(|error| {
                matches!(
                    error,
                    async_imap::error::Error::Io(_) | async_imap::error::Error::ConnectionLost
                )
            })
}

async fn pooled_imap_read<T, F, Fut>(
    pool: &Arc<ImapPool<T>>,
    key: u64,
    generation: u64,
    request: MailRequest<'_>,
    attempt_timeout: Duration,
    mut connect: F,
) -> Result<(Vec<MailMessage>, ImapPhases)>
where
    T: ImapIo,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<async_imap::Session<T>>>,
{
    if let Some(id) = request.id {
        parse_imap_id(id)?;
    }
    let (mut cached, ticket) = pool.checkout(key, generation).await;
    let mut phases = ImapPhases {
        reused: cached.is_some(),
        ..ImapPhases::default()
    };
    for attempt in 0..2 {
        let attempt_started = Instant::now();
        let session = cached.take();
        // The socket is owned by this future while checked out. Dropping this
        // future on /cancel or timeout closes it instead of pooling a dirty stream.
        let result = timeout(attempt_timeout, async {
            let connect_started = Instant::now();
            let mut session = match session {
                Some(session) => session,
                None => connect().await?,
            };
            let connect_ms = connect_started.elapsed().as_millis() as u64;
            let fetch_started = Instant::now();
            let fetched = fetch_imap_session(
                &mut session,
                request.limit,
                request.offset,
                request.id,
                request.full_body,
            )
            .await?;
            Ok::<_, anyhow::Error>((
                session,
                fetched,
                connect_ms,
                fetch_started.elapsed().as_millis() as u64,
            ))
        })
        .await
        .map_err(|_| anyhow::Error::new(ImapReadTimeout))
        .and_then(|result| result);
        match result {
            Ok((session, fetched, connect_ms, fetch_ms)) => {
                phases.connect_ms += connect_ms;
                phases.fetch_ms += fetch_ms;
                if fetched.reusable {
                    pool.checkin(key, generation, ticket, session).await;
                }
                return Ok((fetched.messages, phases));
            }
            Err(error) if attempt == 0 && phases.reused && stale_imap_connection(&error) => {
                phases.fetch_ms += attempt_started.elapsed().as_millis() as u64;
                phases.reconnected = true;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("one fresh reconnect attempt always returns")
}

#[derive(Clone, Copy)]
struct MailRequest<'a> {
    limit: usize,
    offset: usize,
    id: Option<&'a str>,
    full_body: bool,
    check_only: bool,
}

fn scope_provider(scope: &str) -> Option<Provider> {
    let scope = scope.to_ascii_lowercase();
    if scope.contains("imap.accessasuser.all") {
        return Some(Provider::Imap);
    }
    if scope.contains("mail.read") {
        return Some(if scope.contains("outlook") {
            Provider::Outlook
        } else {
            Provider::Graph
        });
    }
    None
}
fn is_scope_rejection(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RemoteError>().is_some_and(|remote| {
        remote.operation == "OAuth"
            && matches!(remote.status.as_u16(), 400 | 401)
            && remote.retry_after.is_none()
            && matches!(
                remote.code.as_str(),
                "invalid_grant"
                    | "invalid_scope"
                    | "consent_required"
                    | "invalid_resource"
                    | "unauthorized_client"
            )
    })
}
fn outlook_message(value: &Value) -> MailMessage {
    let normalized = serde_json::json!({
        "id":value["Id"], "subject":value["Subject"], "bodyPreview":value["BodyPreview"],
        "receivedDateTime":value.get("DateTimeReceived").or_else(||value.get("ReceivedDateTime")),
        "from":{"emailAddress":{"name":value["From"]["EmailAddress"]["Name"],"address":value["From"]["EmailAddress"]["Address"]}},
        "body":{"content":value["Body"]["Content"],"contentType":value["Body"]["ContentType"]}
    });
    let mut message = graph_message(&normalized);
    message.id = format!("outlook:{}", message.id);
    message
}

async fn validate_imap_session<T: ImapIo>(session: &mut async_imap::Session<T>) -> Result<()> {
    session.examine("INBOX").await?;
    Ok(())
}

struct ImapFetch {
    messages: Vec<MailMessage>,
    reusable: bool,
}

fn partial_body_complete(received: usize, requested: usize, advertised: Option<u32>) -> bool {
    // RFC3501 6.4.5: a shorter partial literal reaches end-of-content. Outlook
    // can advertise a stale RFC822.SIZE (observed67510 vs19325 actual octets).
    received < requested || advertised.is_some_and(|size| size as usize == received)
}

async fn fetch_imap_session<T>(
    session: &mut async_imap::Session<T>,
    limit: usize,
    offset: usize,
    id: Option<&str>,
    full_body: bool,
) -> Result<ImapFetch>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let mailbox = session
        .examine("INBOX")
        .await
        .context("Không mở được INBOX")?;
    let validity = mailbox
        .uid_validity
        .context("Máy chủ IMAP không trả UIDVALIDITY")?;
    let mut reusable = true;
    let result = if let Some(id) = id {
        let (id_validity, uid) = parse_imap_id(id)?;
        if id_validity != validity {
            bail!("Hộp thư đã thay đổi; vui lòng tải lại danh sách thư");
        }
        let query = format!("(UID RFC822.SIZE BODY.PEEK[]<0.{DETAIL_BYTES}>)");
        let mut raw = None;
        let mut complete = false;
        {
            let stream = session.uid_fetch(uid.to_string(), &query).await?;
            futures_util::pin_mut!(stream);
            while let Some(fetch) = stream.try_next().await? {
                if fetch.uid != Some(uid) {
                    continue;
                }
                if let Some(bytes) = fetch.body() {
                    complete = partial_body_complete(bytes.len(), DETAIL_BYTES, fetch.size);
                    tracing::debug!(target: "mail_transfer_metrics", stage = "detail_prefix",
                        received_bytes = bytes.len(), advertised_bytes = fetch.size.unwrap_or(0),
                        requested_bytes = DETAIL_BYTES, complete, "mail transfer metrics");
                    raw = Some(bytes.to_vec());
                }
            }
        }
        let raw = raw.context("Thư không còn trong hộp thư")?;
        vec![if complete {
            let message = mime_message(&raw, validity, uid)?;
            anyhow::ensure!(
                message.body.len() <= DETAIL_BYTES,
                MailContentError::TooLarge
            );
            message
        } else {
            // A large attachment may precede the entire visible body. Fetch text
            // sections separately rather than displaying a valid-looking prefix.
            drop(raw);
            fetch_imap_display_parts(session, validity, uid).await?
        }]
    } else if let Some((first, last)) = sequence_window(mailbox.exists, limit, offset) {
        let query = format!("(UID RFC822.SIZE BODY.PEEK[]<0.{PREVIEW_BYTES}>)");
        let mut ordered = Vec::new();
        let mut incomplete = Vec::new();
        let summarize = |mut message: MailMessage| {
            // Full text has already supplied the snippet and OTP. List/code
            // responses must not retain up to fifty large MIME bodies.
            message.body = message.snippet.clone();
            message.content_type = "text".into();
            message
        };
        {
            let stream = session.fetch(format!("{first}:{last}"), &query).await?;
            futures_util::pin_mut!(stream);
            while let Some(fetch) = stream.try_next().await? {
                // Ignore unsolicited FETCH updates for messages outside this page.
                if fetch.message < first || fetch.message > last {
                    continue;
                }
                if let (Some(uid), Some(raw)) = (fetch.uid, fetch.body()) {
                    let message = mime_message(raw, validity, uid)?;
                    let truncated = !partial_body_complete(raw.len(), PREVIEW_BYTES, fetch.size);
                    if truncated && (full_body || message.body.trim().is_empty()) {
                        incomplete.push((fetch.message, uid, message));
                    } else {
                        ordered.push((fetch.message, summarize(message)));
                    }
                }
            }
        }
        // Finish the tagged list response before issuing any additional UID
        // commands. No attachment payload is selected for these fallbacks.
        for (sequence, uid, original) in incomplete {
            let message = if full_body {
                fetch_imap_display_parts(session, validity, uid).await?
            } else if reusable {
                match fetch_imap_display_parts(session, validity, uid).await {
                    Ok(message) => message,
                    Err(_) => {
                        // Header/list data was already read successfully. A
                        // failed optional snippet must not hide the whole page.
                        // Drop the socket rather than assume its stream is clean.
                        reusable = false;
                        original
                    }
                }
            } else {
                original
            };
            ordered.push((sequence, summarize(message)));
        }
        ordered.sort_unstable_by_key(|item| std::cmp::Reverse(item.0));
        ordered
            .into_iter()
            .take(limit)
            .map(|(_, message)| message)
            .collect()
    } else {
        Vec::new()
    };
    Ok(ImapFetch {
        messages: result,
        reusable,
    })
}

struct DisplayPart {
    path: Vec<u32>,
    html: bool,
    octets: usize,
    fallback_mime: Vec<u8>,
}
fn display_parts(
    node: &BodyStructure<'_>,
    path: &[u32],
    parts: &mut Vec<DisplayPart>,
) -> Result<()> {
    anyhow::ensure!(
        path.len() <= 32 && parts.len() <= 32,
        MailContentError::TooLarge
    );
    let common = match node {
        BodyStructure::Basic { common, .. }
        | BodyStructure::Text { common, .. }
        | BodyStructure::Message { common, .. }
        | BodyStructure::Multipart { common, .. } => common,
    };
    if common
        .disposition
        .as_ref()
        .is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"))
    {
        return Ok(());
    }
    match node {
        BodyStructure::Multipart { bodies, .. } => {
            for (index, body) in bodies.iter().enumerate() {
                let mut child = path.to_vec();
                child.push(u32::try_from(index + 1)?);
                display_parts(body, &child, parts)?;
            }
        }
        BodyStructure::Message { body, .. } => {
            let mut child = path.to_vec();
            if !matches!(**body, BodyStructure::Multipart { .. }) {
                child.push(1);
            }
            display_parts(body, &child, parts)?;
        }
        BodyStructure::Text { other, .. }
            if common.ty.subtype.eq_ignore_ascii_case("html")
                || common.ty.subtype.eq_ignore_ascii_case("plain") =>
        {
            let charset = common
                .ty
                .params
                .as_ref()
                .and_then(|params| {
                    params
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case("charset"))
                })
                .map(|(_, value)| value.as_ref())
                .unwrap_or("utf-8");
            anyhow::ensure!(
                !charset.is_empty()
                    && charset
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.')),
                MailContentError::Incomplete
            );
            let encoding = match &other.transfer_encoding {
                ContentEncoding::SevenBit => "7bit",
                ContentEncoding::EightBit => "8bit",
                ContentEncoding::Binary => "binary",
                ContentEncoding::Base64 => "base64",
                ContentEncoding::QuotedPrintable => "quoted-printable",
                ContentEncoding::Other(_) => return Err(MailContentError::Incomplete.into()),
            };
            let html = common.ty.subtype.eq_ignore_ascii_case("html");
            parts.push(DisplayPart {
                path: if path.is_empty() {
                    vec![1]
                } else {
                    path.to_vec()
                },
                html,
                octets: other.octets as usize,
                fallback_mime: format!("Content-Type: text/{}; charset={charset}\r\nContent-Transfer-Encoding: {encoding}\r\n\r\n", if html {"html"} else {"plain"}).into_bytes(),
            });
        }
        _ => {}
    }
    Ok(())
}

async fn fetch_imap_display_parts<T>(
    session: &mut async_imap::Session<T>,
    validity: u32,
    uid: u32,
) -> Result<MailMessage>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    tracing::debug!(target: "mail_transfer_metrics", stage = "body_structure_start", "mail transfer metrics");
    let mut parts = Vec::new();
    let mut header = None;
    let mut found_structure = false;
    {
        let query = format!(
            "(UID BODYSTRUCTURE BODY.PEEK[HEADER]<0.{}>)",
            MIME_HEADER_BYTES + 1
        );
        let stream = session.uid_fetch(uid.to_string(), &query).await?;
        futures_util::pin_mut!(stream);
        while let Some(fetch) = stream.try_next().await? {
            if fetch.uid != Some(uid) {
                continue;
            }
            if let Some(value) = fetch.header() {
                header = Some(value.to_vec());
            }
            if let Some(body) = fetch.bodystructure() {
                found_structure = true;
                display_parts(body, &[], &mut parts)?;
            }
        }
    }
    anyhow::ensure!(found_structure, MailContentError::Incomplete);
    anyhow::ensure!(parts.len() <= 32, MailContentError::TooLarge);
    let header = header.context(MailContentError::Incomplete)?;
    tracing::debug!(target: "mail_transfer_metrics", stage = "body_structure_ready",
        part_count = parts.len(), header_bytes = header.len(), "mail transfer metrics");
    anyhow::ensure!(
        header.len() <= MIME_HEADER_BYTES,
        MailContentError::TooLarge
    );
    let encoded_bytes = parts
        .iter()
        .try_fold(0usize, |sum, part| sum.checked_add(part.octets))
        .context(MailContentError::TooLarge)?;
    anyhow::ensure!(encoded_bytes <= MAX_HTTP_BYTES, MailContentError::TooLarge);
    let mut message = mime_message(&header, validity, uid)?;
    if parts.is_empty() {
        return Ok(message);
    }
    let sections: Vec<_> = parts
        .iter()
        .map(|part| {
            part.path
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(".")
        })
        .collect();
    let fields = parts
        .iter()
        .zip(&sections)
        .map(|(part, path)| {
            format!(
                "BODY.PEEK[{path}.MIME]<0.{}> BODY.PEEK[{path}]<0.{}>",
                MIME_HEADER_BYTES + 1,
                part.octets + 1
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    let mut payloads: Vec<Option<Vec<u8>>> = (0..parts.len()).map(|_| None).collect();
    let mut mime_headers: Vec<Option<Vec<u8>>> = (0..parts.len()).map(|_| None).collect();
    {
        tracing::debug!(target: "mail_transfer_metrics", stage = "selected_parts_start", "mail transfer metrics");
        let stream = session
            .uid_fetch(uid.to_string(), format!("(UID {fields})"))
            .await?;
        futures_util::pin_mut!(stream);
        while let Some(fetch) = stream.try_next().await? {
            if fetch.uid != Some(uid) {
                continue;
            }
            for (index, part) in parts.iter().enumerate() {
                if let Some(body) = fetch.section(&SectionPath::Part(part.path.clone(), None)) {
                    payloads[index] = Some(body.to_vec());
                }
                if let Some(header) = fetch.section(&SectionPath::Part(
                    part.path.clone(),
                    Some(MessageSection::Mime),
                )) {
                    mime_headers[index] = Some(header.to_vec());
                }
            }
        }
    }
    let (mut plain, mut html) = (String::new(), String::new());
    for (index, part) in parts.iter().enumerate() {
        let bytes = payloads[index]
            .take()
            .context(MailContentError::Incomplete)?;
        tracing::debug!(target: "mail_transfer_metrics", stage = "selected_part_received",
            part_index = index, received_bytes = bytes.len(), advertised_bytes = part.octets,
            "mail transfer metrics");
        anyhow::ensure!(bytes.len() == part.octets, MailContentError::Incomplete);
        // Exchange can omit a requested part's MIME header while returning the
        // body. BODYSTRUCTURE carries the same type/charset/encoding metadata.
        let mut raw = mime_headers[index]
            .take()
            .filter(|header| header.iter().any(|byte| !byte.is_ascii_whitespace()))
            .unwrap_or_else(|| part.fallback_mime.clone());
        anyhow::ensure!(raw.len() <= MIME_HEADER_BYTES, MailContentError::TooLarge);
        if !raw.ends_with(b"\r\n\r\n") && !raw.ends_with(b"\n\n") {
            raw.extend_from_slice(b"\r\n\r\n");
        }
        raw.extend_from_slice(&bytes);
        let parsed = mailparse::parse_mail(&raw).context(MailContentError::Incomplete)?;
        let decoded = parsed.get_body().context(MailContentError::Incomplete)?;
        anyhow::ensure!(
            plain.len() + html.len() + decoded.len() < DETAIL_BYTES,
            MailContentError::TooLarge
        );
        let target = if part.html { &mut html } else { &mut plain };
        target.push_str(&decoded);
        target.push('\n');
    }
    let text = if plain.is_empty() {
        html_to_text(&html)
    } else {
        plain.clone()
    };
    message.snippet = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(300)
        .collect();
    message.code = extract_code(&message.subject, &text);
    (message.body, message.content_type) = if html.is_empty() {
        (plain, "text".into())
    } else {
        (html, "html".into())
    };
    Ok(message)
}

fn credential_key(account: &MailCredentials) -> u64 {
    let mut hash = DefaultHasher::new();
    account.account_id.hash(&mut hash);
    account.email.to_lowercase().hash(&mut hash);
    account.client_id.hash(&mut hash);
    valid_tenant(&account.tenant_id).hash(&mut hash);
    account.password.hash(&mut hash);
    account.imap_host.hash(&mut hash);
    account.imap_port.hash(&mut hash);
    // Refresh token lives inside the entry, allowing rotation without cache loss.
    hash.finish()
}
fn valid_tenant(tenant: &str) -> String {
    let value = tenant.trim().to_ascii_lowercase();
    static GUID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
    });
    if matches!(value.as_str(), "consumers" | "common" | "organizations") || GUID.is_match(&value) {
        value
    } else {
        "consumers".into()
    }
}
fn should_fallback(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RemoteError>().is_some_and(|remote| {
        // No fallback on throttling, server errors, or invalid/revoked credentials.
        // A second protocol cannot fix those and just increases queue latency.
        if remote.operation == "OAuth" {
            matches!(
                remote.code.as_str(),
                "invalid_scope" | "consent_required" | "invalid_resource"
            ) || (remote.code == "invalid_grant" && remote.oauth_code == Some(65001))
        } else {
            matches!(remote.status.as_u16(), 401 | 403 | 404 | 410)
        }
    })
}
async fn read_json(mut response: reqwest::Response, operation: &'static str) -> Result<Value> {
    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok());
    if response
        .content_length()
        .is_some_and(|size| size > MAX_HTTP_BYTES as u64)
    {
        return Err(MailContentError::TooLarge.into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(MailNetworkError::from)? {
        if bytes.len() + chunk.len() > MAX_HTTP_BYTES {
            return Err(MailContentError::TooLarge.into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if !status.is_success() {
        // Error descriptions sometimes contain user identifiers or token material.
        // Return only bounded machine-readable codes; never echo response bodies.
        let code = value
            .pointer("/error/code")
            .or_else(|| value.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("remote_error");
        let code: String = code
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .take(80)
            .collect();
        let retry_after = retry_after.or_else(|| {
            value
                .get("error_codes")
                .and_then(Value::as_array)
                .filter(|codes| codes.iter().any(|code| code.as_u64() == Some(50196)))
                .map(|_| 90)
        });
        return Err(RemoteError {
            operation,
            status,
            code,
            oauth_code: value
                .get("error_codes")
                .and_then(Value::as_array)
                .and_then(|codes| codes.first())
                .and_then(Value::as_u64),
            retry_after,
        }
        .into());
    }
    if value.is_null() {
        bail!("{operation} trả JSON không hợp lệ");
    }
    Ok(value)
}
fn graph_message(value: &Value) -> MailMessage {
    let string = |pointer: &str| {
        value
            .pointer(pointer)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let subject = string("/subject");
    let snippet = string("/bodyPreview");
    let body = value
        .pointer("/body/content")
        .and_then(Value::as_str)
        .unwrap_or(&snippet)
        .to_owned();
    let code = extract_code(&subject, &body);
    MailMessage {
        id: string("/id"),
        subject,
        snippet,
        body,
        from_name: string("/from/emailAddress/name"),
        from_address: string("/from/emailAddress/address"),
        date: string("/receivedDateTime"),
        content_type: string("/body/contentType").to_lowercase(),
        code,
    }
}

struct XOAuth2 {
    response: Option<String>,
}
impl async_imap::Authenticator for XOAuth2 {
    type Response = String;
    fn process(&mut self, _: &[u8]) -> Self::Response {
        // On a subsequent server error challenge, acknowledge with an empty reply
        // instead of repeatedly resending credentials.
        self.response.take().unwrap_or_default()
    }
}
async fn open_imap(account: &MailCredentials, token: Option<&str>) -> Result<ImapSession> {
    let host = account
        .imap_host
        .as_deref()
        .unwrap_or("outlook.office365.com");
    let socket = TcpStream::connect((host, account.imap_port))
        .await
        .context("Không kết nối được IMAP")?;
    // Use the same portable Rust TLS stack as HTTP. Explicit ring selection
    // avoids global-provider ambiguity and native OpenSSL during cross-builds.
    let roots = tokio_rustls::rustls::RootCertStore::from_iter(
        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
    );
    let config = tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config));
    let server_name = tokio_rustls::rustls::pki_types::ServerName::try_from(host.to_owned())
        .context("Tên máy chủ IMAP không hợp lệ")?;
    let stream = tls
        .connect(server_name, socket)
        .await
        .context("IMAP TLS thất bại")?;
    let mut client = async_imap::Client::new(stream);
    let greeting = client
        .read_response()
        .await
        .context("Không đọc được lời chào IMAP")?;
    if greeting.is_none() {
        bail!("Máy chủ IMAP đóng kết nối");
    }
    if let Some(token) = token {
        let auth = XOAuth2 {
            response: Some(format!(
                "user={}\x01auth=Bearer {token}\x01\x01",
                account.email
            )),
        };
        client
            .authenticate("XOAUTH2", auth)
            .await
            .map_err(imap_login_error)
    } else {
        client
            .login(
                &account.email,
                account.password.as_deref().context("Thiếu mật khẩu IMAP")?,
            )
            .await
            .map_err(imap_login_error)
    }
}
fn imap_login_error<T>(failure: (async_imap::error::Error, T)) -> anyhow::Error {
    match failure.0 {
        error @ (async_imap::error::Error::Io(_) | async_imap::error::Error::ConnectionLost) => {
            error.into()
        }
        _ => ImapAuthenticationDenied.into(),
    }
}
fn sequence_window(total: u32, limit: usize, offset: usize) -> Option<(u32, u32)> {
    let last = total.saturating_sub(offset.min(u32::MAX as usize) as u32);
    if last == 0 || limit == 0 {
        return None;
    }
    Some((
        last.saturating_sub(limit.min(u32::MAX as usize) as u32 - 1)
            .max(1),
        last,
    ))
}
fn parse_imap_id(id: &str) -> Result<(u32, u32)> {
    let mut parts = id.split(':');
    if parts.next() != Some("imap") {
        bail!("ID IMAP không hợp lệ");
    }
    let validity: u32 = parts
        .next()
        .context("Thiếu UIDVALIDITY")?
        .parse()
        .context("UIDVALIDITY không hợp lệ")?;
    let uid: u32 = parts
        .next()
        .context("Thiếu UID")?
        .parse()
        .context("UID không hợp lệ")?;
    if parts.next().is_some() || validity == 0 || uid == 0 {
        bail!("ID IMAP không hợp lệ");
    }
    Ok((validity, uid))
}
fn mime_message(raw: &[u8], validity: u32, uid: u32) -> Result<MailMessage> {
    let parsed = mailparse::parse_mail(raw).context("Không phân tích được MIME")?;
    let subject = parsed
        .headers
        .get_first_value("Subject")
        .unwrap_or_default();
    let sender = parsed.headers.get_first_value("From").unwrap_or_default();
    let (from_name, from_address) = mailparse::addrparse(&sender)
        .ok()
        .and_then(|addresses| {
            addresses.iter().find_map(|address| match address {
                mailparse::MailAddr::Single(single) => Some((
                    single.display_name.clone().unwrap_or_default(),
                    single.addr.clone(),
                )),
                _ => None,
            })
        })
        .unwrap_or_else(|| (String::new(), sender));
    let date = parsed.headers.get_first_value("Date").unwrap_or_default();
    let (mut plain, mut html) = (String::new(), String::new());
    mime_bodies(&parsed, &mut plain, &mut html);
    let text = if !plain.is_empty() {
        plain.clone()
    } else {
        html_to_text(&html)
    };
    let (body, content_type) = if !html.is_empty() {
        (html, "html")
    } else {
        (plain, "text")
    };
    let snippet = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(300)
        .collect();
    let code = extract_code(&subject, &text);
    Ok(MailMessage {
        id: format!("imap:{validity}:{uid}"),
        subject,
        from_name,
        from_address,
        date,
        snippet,
        body,
        content_type: content_type.into(),
        code,
    })
}
fn mime_bodies(parsed: &mailparse::ParsedMail<'_>, plain: &mut String, html: &mut String) {
    if parsed.get_content_disposition().disposition == mailparse::DispositionType::Attachment {
        return;
    }
    if !parsed.subparts.is_empty() {
        for part in &parsed.subparts {
            mime_bodies(part, plain, html);
        }
    } else if let Ok(body) = parsed.get_body() {
        match parsed.ctype.mimetype.as_str() {
            "text/plain" if plain.len() < DETAIL_BYTES => {
                plain.push_str(&body);
                plain.push('\n');
            }
            "text/html" if html.len() < DETAIL_BYTES => {
                html.push_str(&body);
                html.push('\n');
            }
            _ => {}
        }
    }
}

/// Text-only rendering; HTML is never forwarded to Telegram unescaped.
pub fn html_to_text(value: &str) -> String {
    static SCRIPT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<(?:script|style)\b[^>]*>.*?</(?:script|style)\s*>").unwrap()
    });
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").unwrap());
    let value = SCRIPT.replace_all(value, " ");
    let value = TAG.replace_all(&value, " ");
    value
        .replace("&nbsp;", " ")
        .replace("&#160;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Plaintext email rendering for Telegram detail. Preserve clickable web links
/// without inserting HTML or including unsafe/non-web URL schemes. OTP extraction
/// intentionally uses html_to_text instead, so URL query digits are not candidates.
pub fn html_to_readable_text(value: &str) -> String {
    static SCRIPT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<(?:script|style)\b[^>]*>.*?(?:</(?:script|style)\s*>|$)").unwrap()
    });
    static ANCHOR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<a\b(?P<attrs>[^>]*?)>(?P<label>.*?)</a\s*>").unwrap());
    static HREF: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)(?:^|\s)href\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#).unwrap()
    });
    let without_scripts = SCRIPT.replace_all(value, " ");
    // Choose a marker absent from the input so literal email text is preserved.
    let mut marker = "\u{e000}MAIL_LINK\u{e001}".to_owned();
    while value.contains(&marker) {
        marker.push('\u{e001}');
    }
    let mut links = Vec::new();
    let replaced = ANCHOR.replace_all(&without_scripts, |captures: &regex::Captures<'_>| {
        let label = html_to_text(&captures["label"]);
        let href = HREF.captures(&captures["attrs"]).and_then(|attrs| {
            (1..=3).find_map(|index| {
                attrs
                    .get(index)
                    .map(|capture| decode_link_entities(capture.as_str()))
            })
        });
        let url = href
            .and_then(|href| url::Url::parse(href.trim()).ok())
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some());
        let readable = match url {
            Some(url) if label.is_empty() || label == url.as_str() => url.to_string(),
            Some(url) => format!("{label} ({url})"),
            None => label,
        };
        let index = links.len();
        links.push(readable);
        format!("{marker}{index}\u{e002}")
    });
    let mut text = html_to_text(&replaced);
    for (index, link) in links.into_iter().enumerate() {
        text = text.replace(&format!("{marker}{index}\u{e002}"), &link);
    }
    text
}

fn decode_link_entities(value: &str) -> String {
    static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"&(#x[0-9a-fA-F]+|#X[0-9a-fA-F]+|#[0-9]+|[a-zA-Z]+);").unwrap()
    });
    ENTITY
        .replace_all(value, |captures: &regex::Captures<'_>| {
            let entity = &captures[1];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            decoded
                .map(|character| character.to_string())
                .unwrap_or_else(|| captures[0].to_owned())
        })
        .into_owned()
}

#[path = "otp.rs"]
mod otp;

pub fn extract_code(subject: &str, body: &str) -> Option<Code> {
    otp::find_best_code(subject, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn credentials(id: i64) -> MailCredentials {
        MailCredentials {
            account_id: id,
            email: format!("{id}@example.com"),
            refresh_token: "original".into(),
            client_id: "client".into(),
            tenant_id: "consumers".into(),
            password: None,
            imap_host: None,
            imap_port: 993,
        }
    }
    #[test]
    fn fetch_window_does_not_scale_with_mailbox_size() {
        assert_eq!(sequence_window(1_000_000, 5, 0), Some((999_996, 1_000_000)));
        assert_eq!(sequence_window(1_000_000, 5, 5), Some((999_991, 999_995)));
        assert_eq!(
            sequence_window(1_000_000, 5, 1005),
            Some((998_991, 998_995))
        );
        assert_eq!(sequence_window(u32::MAX, 5, usize::MAX), None);
        assert_eq!(sequence_window(2, 5, 0), Some((1, 2)));
        assert_eq!(sequence_window(0, 5, 0), None);
        assert_eq!(sequence_window(5, 5, 5), None);
    }
    #[test]
    fn uid_identity_and_injection_validation() {
        assert_eq!(parse_imap_id("imap:123:456").unwrap(), (123, 456));
        for id in [
            "imap:123:1:*",
            "imap:0:1",
            "imap:1:0",
            "imap:1:1\r\nLOGOUT",
            "imap_123",
        ] {
            assert!(parse_imap_id(id).is_err());
        }
    }
    #[test]
    fn credential_rotation_retains_access_but_replacement_invalidates() {
        let mut state = AccountState::new("old");
        state.current_refresh = "rotated".into();
        state.graph = Some(CachedToken {
            access: "cached".into(),
            expires: Instant::now() + Duration::from_secs(30),
        });
        state.sync_credentials("rotated");
        assert!(state.graph.is_some());
        state.sync_credentials("replacement");
        assert!(state.graph.is_none());
        assert_eq!(state.current_refresh, "replacement");
    }
    #[tokio::test]
    async fn single_flight_and_failures_are_scoped_per_account() {
        let service = MailService::new(MailOptions::default()).unwrap();
        let a = service.state(&credentials(1)).await.unwrap();
        let a2 = service.state(&credentials(1)).await.unwrap();
        let b = service.state(&credentials(2)).await.unwrap();
        assert!(Arc::ptr_eq(&a, &a2));
        let mut guard = a.lock().await;
        guard.blocked_until = Some(Instant::now() + Duration::from_secs(90));
        assert!(a2.try_lock().is_err());
        assert!(b.try_lock().unwrap().blocked_until.is_none());
    }
    #[test]
    fn cache_identity_includes_tenant() {
        let a = credentials(1);
        let mut b = a.clone();
        b.tenant_id = "organizations".into();
        assert_ne!(credential_key(&a), credential_key(&b));
    }
    #[test]
    fn otp_handles_vietnamese_mime_and_zeroes() {
        assert!(extract_code("Mã xác nhận", "Mã OTP của bạn là 000000").is_none());
        assert_eq!(
            extract_code("Verify your email", "Your verification code is G-123456")
                .unwrap()
                .value,
            "123456"
        );
        assert_eq!(
            extract_code("Security code", "883-574").unwrap().value,
            "883-574"
        );
        assert_eq!(extract_code("Your code", "8F2A1K").unwrap().value, "8F2A1K");
        assert!(extract_code("Invoice 123456", "Your code: 123456").is_none());
        assert!(extract_code("Hello", "Order number 123456").is_none());
        let raw = b"Subject: Verification code\r\nFrom: Example <sender@example.com>\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\nWW91ciBjb2RlIGlzIDEyMzQ1Ng==";
        let message = mime_message(raw, 7, 9).unwrap();
        assert_eq!(message.code.unwrap().value, "123456");
        assert_eq!(message.from_address, "sender@example.com");
        assert_eq!(message.id, "imap:7:9");
    }
    #[test]
    fn never_fallback_on_throttle_or_revoked_credentials() {
        let error = |operation, status, code: &str| {
            anyhow::Error::new(RemoteError {
                operation,
                status,
                code: code.into(),
                oauth_code: None,
                retry_after: None,
            })
        };
        assert!(!should_fallback(&error(
            "Graph",
            StatusCode::TOO_MANY_REQUESTS,
            "TooManyRequests"
        )));
        assert!(!should_fallback(&error(
            "OAuth",
            StatusCode::BAD_REQUEST,
            "invalid_grant"
        )));
        assert!(should_fallback(&error(
            "OAuth",
            StatusCode::BAD_REQUEST,
            "invalid_scope"
        )));
        assert!(should_fallback(&error(
            "Graph",
            StatusCode::FORBIDDEN,
            "ErrorAccessDenied"
        )));
        let consent = anyhow::Error::new(RemoteError {
            operation: "OAuth",
            status: StatusCode::BAD_REQUEST,
            code: "invalid_grant".into(),
            oauth_code: Some(65001),
            retry_after: None,
        });
        assert!(should_fallback(&consent));
    }
    #[test]
    fn html_script_does_not_contaminate_code() {
        assert_eq!(
            html_to_text("<style>.x{}</style><script>123456</script><p>Hello &amp; bye</p>"),
            "Hello & bye"
        );
    }

    #[derive(Clone)]
    struct MockState {
        tokens: Arc<std::sync::atomic::AtomicUsize>,
        graphs: Arc<std::sync::atomic::AtomicUsize>,
        mode: u8,
        slow_started: Arc<tokio::sync::Notify>,
    }
    async fn mock_token(
        axum::extract::State(state): axum::extract::State<MockState>,
        axum::Form(form): axum::Form<HashMap<String, String>>,
    ) -> axum::Json<Value> {
        state
            .tokens
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(form.get("grant_type").unwrap(), "refresh_token");
        assert!(form.get("scope").is_none_or(|scope| scope == GRAPH_SCOPE));
        axum::Json(serde_json::json!({
            "access_token":format!("access-{}",form["client_id"]),
            "refresh_token":"rotated", "expires_in":3600
        }))
    }
    async fn mock_graph(
        axum::extract::State(state): axum::extract::State<MockState>,
        headers: axum::http::HeaderMap,
        axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
    ) -> (StatusCode, axum::Json<Value>) {
        let count = state
            .graphs
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(query.get("$select").unwrap().contains("bodyPreview"));
        if state.mode == 5 {
            assert_eq!(query.get("$skip").unwrap(), "1005");
            assert_eq!(query.get("$top").unwrap(), "6");
        }
        if state.mode == 1 && count == 0 {
            return (
                StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({"error":{"code":"InvalidAuthenticationToken"}})),
            );
        }
        let slow_account = headers.get("authorization").unwrap() == "Bearer access-slow";
        if slow_account && state.mode == 2 {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({"error":{"code":"Unavailable"}})),
            );
        }
        if slow_account && state.mode == 3 {
            state.slow_started.notify_one();
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        if state.mode == 4 {
            let mut message = serde_json::json!({"id":"body-only","subject":"Verification code","bodyPreview":"Open this message to read your code"});
            if query
                .get("$select")
                .is_some_and(|select| select.ends_with(",body"))
            {
                message["body"] = serde_json::json!({"contentType":"text","content":format!("{} Your code is 654321", "x".repeat(400))});
            }
            return (
                StatusCode::OK,
                axum::Json(serde_json::json!({"value":[message]})),
            );
        }
        (
            StatusCode::OK,
            axum::Json(serde_json::json!({"value":[{
                "id":"graph-message", "subject":"Verification code 123456", "bodyPreview":"Your code is 123456",
                "receivedDateTime":"2026-01-01T00:00:00Z", "from":{"emailAddress":{"address":"sender@example.com"}}
            }]})),
        )
    }
    async fn mock_detail(headers: axum::http::HeaderMap) -> axum::Json<Value> {
        assert_eq!(
            headers.get("prefer").unwrap(),
            "outlook.body-content-type=\"html\""
        );
        axum::Json(
            serde_json::json!({"id":"body-only","subject":"Verification code", "body":{
                "contentType":"html","content":"<p>Your code is <b>654321</b></p><a href=\"https://example.com\">Open</a>"
            }}),
        )
    }
    async fn mock_service(
        mode: u8,
        options: MailOptions,
    ) -> (MailService, MockState, tokio::task::JoinHandle<()>) {
        use axum::{
            Router,
            routing::{get, post},
        };
        let state = MockState {
            tokens: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            graphs: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            mode,
            slow_started: Arc::new(tokio::sync::Notify::new()),
        };
        let router = Router::new()
            .route("/consumers/oauth2/v2.0/token", post(mock_token))
            .route("/me/messages", get(mock_graph))
            .route("/me/messages/{id}", get(mock_detail))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let mut service = MailService::new(options).unwrap();
        // Only tests can replace these fixed production endpoints.
        let inner = Arc::get_mut(&mut service.inner).unwrap();
        inner.token_base = format!("http://{address}");
        inner.graph_base = format!("http://{address}/me/");
        (service, state, handle)
    }
    #[tokio::test]
    async fn rest_pagination_beyond_one_thousand_still_fetches_only_one_page() {
        let (service, state, server) = mock_service(5, MailOptions::default()).await;
        let messages = service
            .read_page(&credentials(1), 6, 1005)
            .await
            .unwrap()
            .messages;
        assert_eq!(messages.len(), 1);
        assert_eq!(state.graphs.load(Ordering::SeqCst), 1);
        server.abort();
    }
    #[tokio::test]
    async fn mock_concurrent_reads_exchange_once_and_reuse_persisted_rotation() {
        let (service, state, server) = mock_service(0, MailOptions::default()).await;
        let requests = (0..12).map(|_| {
            let service = service.clone();
            tokio::spawn(async move { service.read(&credentials(1), 5).await.unwrap() })
        });
        for result in futures_util::future::join_all(requests).await {
            let result = result.unwrap();
            assert_eq!(result.rotated_refresh_token.as_deref(), Some("rotated"));
            assert_eq!(result.messages[0].code.as_ref().unwrap().value, "123456");
        }
        let mut account = credentials(1);
        account.refresh_token = "rotated".into();
        assert!(
            service
                .read(&account, 5)
                .await
                .unwrap()
                .rotated_refresh_token
                .is_none()
        );
        assert_eq!(state.tokens.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(state.graphs.load(std::sync::atomic::Ordering::SeqCst), 13);
        server.abort();
    }
    #[tokio::test]
    async fn mock_401_refreshes_at_most_once() {
        let (service, state, server) = mock_service(1, MailOptions::default()).await;
        assert!(service.read(&credentials(1), 5).await.is_ok());
        assert_eq!(state.tokens.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(state.graphs.load(std::sync::atomic::Ordering::SeqCst), 2);
        server.abort();
    }
    #[tokio::test]
    async fn mock_failed_account_does_not_block_another_and_rotation_survives_error() {
        let (service, state, server) = mock_service(2, MailOptions::default()).await;
        let mut bad = credentials(1);
        bad.client_id = "slow".into();
        assert!(service.read(&bad, 5).await.is_err());
        assert_eq!(
            service.rotated_refresh_token(&bad).await.as_deref(),
            Some("rotated")
        );
        assert!(service.read(&bad, 5).await.is_err());
        assert_eq!(state.graphs.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(service.read(&credentials(2), 5).await.is_ok());
        assert_eq!(state.graphs.load(std::sync::atomic::Ordering::SeqCst), 2);
        server.abort();
    }
    #[tokio::test]
    async fn mock_slow_io_is_cancelled_and_other_account_is_responsive() {
        let options = MailOptions {
            request_timeout_secs: 1,
            operation_timeout_secs: 2,
            ..MailOptions::default()
        };
        let (service, state, server) = mock_service(3, options).await;
        let mut slow = credentials(1);
        slow.client_id = "slow".into();
        let slow_service = service.clone();
        let slow_account = slow.clone();
        let started = Instant::now();
        let operation = tokio::spawn(async move { slow_service.read(&slow_account, 5).await });
        timeout(Duration::from_secs(1), state.slow_started.notified())
            .await
            .unwrap();
        let healthy_started = Instant::now();
        assert!(service.read(&credentials(2), 5).await.is_ok());
        assert!(healthy_started.elapsed() < Duration::from_millis(750));
        assert!(operation.await.unwrap().is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            service.rotated_refresh_token(&slow).await.as_deref(),
            Some("rotated")
        );
        server.abort();
    }
    #[tokio::test]
    async fn cache_capacity_never_grows_when_all_entries_are_busy() {
        let options = MailOptions {
            cache_capacity: 1,
            ..MailOptions::default()
        };
        let service = MailService::new(options).unwrap();
        let first = service.state(&credentials(1)).await.unwrap();
        assert!(service.state(&credentials(2)).await.is_err());
        assert_eq!(service.inner.states.lock().await.len(), 1);
        drop(first);
        assert!(service.state(&credentials(2)).await.is_ok());
        assert_eq!(service.inner.states.lock().await.len(), 1);
    }
    #[tokio::test]
    async fn code_lookup_reads_full_body_and_detail_preserves_html() {
        let (service, _, server) = mock_service(4, MailOptions::default()).await;
        let account = credentials(1);
        assert!(
            service.read(&account, 5).await.unwrap().messages[0]
                .code
                .is_none()
        );
        assert_eq!(
            service.read_codes(&account, 5).await.unwrap().messages[0]
                .code
                .as_ref()
                .unwrap()
                .value,
            "654321"
        );
        let detail = service.detail(&account, "body-only").await.unwrap();
        assert_eq!(detail.messages[0].content_type, "html");
        assert!(detail.messages[0].body.contains("<a href="));
        server.abort();
    }
    #[tokio::test]
    async fn pending_rotation_does_not_wait_for_account_lock() {
        let (service, _, server) = mock_service(0, MailOptions::default()).await;
        let account = credentials(1);
        service.read(&account, 5).await.unwrap();
        let state = service.state(&account).await.unwrap();
        let _network_lock = state.lock().await;
        assert_eq!(
            timeout(
                Duration::from_millis(100),
                service.rotated_refresh_token(&account)
            )
            .await
            .unwrap()
            .as_deref(),
            Some("rotated")
        );
        server.abort();
    }

    #[tokio::test]
    async fn imap_protocol_fetches_one_bounded_window_and_uses_uid_identity() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client_io, server_io) = tokio::io::duplex(16_384);
        let server = tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(server_io);
            let mut reader = BufReader::new(reader);
            writer.write_all(b"* OK mock IMAP ready\r\n").await.unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let tag = line.split_whitespace().next().unwrap().to_owned();
            assert!(line.contains(" LOGIN "));
            writer
                .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                .await
                .unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let tag = line.split_whitespace().next().unwrap().to_owned();
            assert!(line.contains(" EXAMINE \"INBOX\""));
            writer.write_all(format!("* 1000000 EXISTS\r\n* OK [UIDVALIDITY 7] UIDs valid\r\n{tag} OK [READ-ONLY] selected\r\n").as_bytes()).await.unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let tag = line.split_whitespace().next().unwrap().to_owned();
            assert!(
                line.contains(" FETCH 999999:1000000 (UID RFC822.SIZE BODY.PEEK[]<0.131072>)"),
                "{line}"
            );
            assert!(!line.contains("SEARCH"));
            for (sequence, uid, code) in [(999_999, 101, "123456"), (1_000_000, 105, "654321")] {
                let raw = format!(
                    "Subject: Verification code\r\nContent-Type: text/plain\r\n\r\nYour code is {code}"
                );
                writer
                    .write_all(
                        format!(
                            "* {sequence} FETCH (UID {uid} BODY[]<0> {{{}}}\r\n{raw})\r\n",
                            raw.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
            writer
                .write_all(format!("{tag} OK fetched\r\n").as_bytes())
                .await
                .unwrap();
        });
        let mut client = async_imap::Client::new(client_io);
        client.read_response().await.unwrap();
        let mut session = client
            .login("fixture@example.com", "fixture")
            .await
            .map_err(|(error, _)| error)
            .unwrap();
        let messages = timeout(
            Duration::from_secs(2),
            fetch_imap_session(&mut session, 2, 0, None, false),
        )
        .await
        .unwrap()
        .unwrap()
        .messages;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].id, "imap:7:105");
        assert_eq!(messages[0].code.as_ref().unwrap().value, "654321");
        assert_eq!(messages[1].id, "imap:7:101");
        server.await.unwrap();
    }

    #[test]
    fn readable_email_preserves_quoted_and_unquoted_web_links() {
        let html = r#"<p>Confirm your account:</p><a href="https://example.com/verify?a=1&amp;b=2"><b>Confirm</b></a>
            <a href='https://example.com/signin?token=abc&#38;x=2'>Sign in</a>
            <a href=https://example.com/unquoted?a=1&amp;b=2>Open</a>"#;
        let text = html_to_readable_text(html);
        assert!(text.contains("Confirm (https://example.com/verify?a=1&b=2)"));
        assert!(text.contains("Sign in (https://example.com/signin?token=abc&x=2)"));
        assert!(text.contains("Open (https://example.com/unquoted?a=1&b=2)"));
        assert!(!text.contains("href="));
    }
    #[test]
    fn readable_email_excludes_scripts_and_non_web_schemes() {
        let html = r#"<script><a href="https://evil.test/">Hidden</a></script>
            <style><a href="https://evil.test/">Hidden</a></style>
            <a href="javascript:alert(1)">Visible</a>
            <a href="&#106;avascript:alert(2)">Encoded</a>
            <a href="data:text/html,hidden">Data</a>
            <a href="file:///etc/passwd">File</a>
            <a href="https://example.com/ok">Safe</a>"#;
        let text = html_to_readable_text(html);
        assert_eq!(
            text,
            "Visible Encoded Data File Safe (https://example.com/ok)"
        );
        assert_eq!(
            html_to_readable_text("Keep<script>unfinished secret"),
            "Keep"
        );
    }
    #[test]
    fn readable_links_do_not_change_otp_extraction() {
        let html = r#"Your verification link: <a href="https://example.com/verify?token=123456">Sign in</a>"#;
        assert!(html_to_readable_text(html).contains("token=123456"));
        assert!(extract_code("Verify your email", html).is_none());
    }

    #[derive(Clone)]
    struct CompatState {
        mode: u8,
        calls: Arc<Mutex<Vec<String>>>,
    }
    async fn compat_token(
        axum::extract::State(state): axum::extract::State<CompatState>,
        axum::Form(form): axum::Form<HashMap<String, String>>,
    ) -> (StatusCode, axum::http::HeaderMap, axum::Json<Value>) {
        let requested = form.get("scope").map(String::as_str);
        state
            .calls
            .lock()
            .await
            .push(format!("token:{}", requested.unwrap_or("<inherited>")));
        let mut headers = axum::http::HeaderMap::new();
        if requested.is_some() {
            let status = if state.mode == 6 {
                headers.insert("retry-after", "55".parse().unwrap());
                StatusCode::TOO_MANY_REQUESTS
            } else {
                StatusCode::BAD_REQUEST
            };
            return (
                status,
                headers,
                axum::Json(serde_json::json!({"error":"invalid_grant","error_codes":[70000]})),
            );
        }
        if state.mode == 4 {
            return (
                StatusCode::BAD_REQUEST,
                headers,
                axum::Json(serde_json::json!({"error":"invalid_grant","error_codes":[70000]})),
            );
        }
        let scope = match state.mode {
            0 | 6 => "https://graph.microsoft.com/Mail.Read",
            1 => "https://outlook.office.com/Mail.Read",
            2 => "https://outlook.office.com/IMAP.AccessAsUser.All",
            _ => "",
        };
        (
            StatusCode::OK,
            headers,
            axum::Json(serde_json::json!({
                "access_token":"inherited-access", "refresh_token":"baseline-rotated", "expires_in":3600, "scope":scope
            })),
        )
    }
    async fn compat_graph(
        axum::extract::State(state): axum::extract::State<CompatState>,
    ) -> (StatusCode, axum::Json<Value>) {
        state.calls.lock().await.push("graph".into());
        if matches!(state.mode, 3 | 6) {
            return (
                StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({"error":{"code":"InvalidAuthenticationToken"}})),
            );
        }
        (
            StatusCode::OK,
            axum::Json(
                serde_json::json!({"value":[{"id":"graph-inherited","subject":"Verification code 246810"}]}),
            ),
        )
    }
    async fn compat_outlook(
        axum::extract::State(state): axum::extract::State<CompatState>,
        uri: axum::http::Uri,
        headers: axum::http::HeaderMap,
    ) -> axum::Json<Value> {
        state.calls.lock().await.push("outlook".into());
        assert_eq!(
            headers.get("authorization").unwrap(),
            "Bearer inherited-access"
        );
        let message = serde_json::json!({"Id":"legacy-message","Subject":"Verification code 246810","BodyPreview":"Use code 246810",
            "DateTimeReceived":"2026-01-01T00:00:00Z","From":{"EmailAddress":{"Name":"Example","Address":"sender@example.com"}},
            "Body":{"ContentType":"HTML","Content":"<p>Code 246810</p>"}});
        axum::Json(if uri.path().ends_with("/legacy-message") {
            message
        } else {
            serde_json::json!({"value":[message]})
        })
    }
    async fn compat_service(mode: u8) -> (MailService, CompatState, tokio::task::JoinHandle<()>) {
        use axum::{
            Router,
            routing::{get, post},
        };
        let state = CompatState {
            mode,
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let router = Router::new()
            .route("/consumers/oauth2/v2.0/token", post(compat_token))
            .route("/me/messages", get(compat_graph))
            .route("/outlook/messages", get(compat_outlook))
            .route("/outlook/messages/{id}", get(compat_outlook))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let mut service = MailService::new(MailOptions::default()).unwrap();
        let inner = Arc::get_mut(&mut service.inner).unwrap();
        inner.token_base = format!("http://{address}");
        inner.graph_base = format!("http://{address}/me/");
        inner.outlook_base = format!("http://{address}/outlook/");
        (service, state, server)
    }
    #[tokio::test]
    async fn inherited_graph_consent_works_without_requesting_new_scope() {
        let (service, state, server) = compat_service(0).await;
        let result = service.read(&credentials(1), 5).await.unwrap();
        assert_eq!(result.messages[0].id, "graph-inherited");
        assert_eq!(
            state.calls.lock().await.as_slice(),
            ["token:<inherited>", "graph"]
        );
        assert_eq!(
            result.rotated_refresh_token.as_deref(),
            Some("baseline-rotated")
        );
        server.abort();
    }
    #[tokio::test]
    async fn inherited_outlook_scope_routes_directly_and_preserves_detail() {
        let (service, state, server) = compat_service(1).await;
        let account = credentials(1);
        let result = service.read(&account, 5).await.unwrap();
        assert_eq!(result.messages[0].id, "outlook:legacy-message");
        assert_eq!(result.messages[0].from_address, "sender@example.com");
        let detail = service
            .detail(&account, &result.messages[0].id)
            .await
            .unwrap();
        assert_eq!(detail.messages[0].body, "<p>Code 246810</p>");
        assert_eq!(detail.messages[0].content_type, "html");
        assert_eq!(
            state.calls.lock().await.as_slice(),
            ["token:<inherited>", "outlook", "outlook"]
        );
        server.abort();
    }
    #[tokio::test]
    async fn inherited_imap_scope_does_not_require_graph_or_new_imap_consent() {
        let (service, state, server) = compat_service(2).await;
        let account = credentials(1);
        let entry = service.state(&account).await.unwrap();
        let mut cached = entry.lock().await;
        service
            .ensure_baseline(&account, &mut cached)
            .await
            .unwrap();
        assert!(cached.preferred == Provider::Imap);
        assert_eq!(
            service
                .token(&account, &mut cached, Provider::Imap)
                .await
                .unwrap(),
            "inherited-access"
        );
        assert_eq!(state.calls.lock().await.as_slice(), ["token:<inherited>"]);
        server.abort();
    }
    #[tokio::test]
    async fn rejected_additional_graph_scope_keeps_opaque_inherited_token_for_outlook() {
        let (service, state, server) = compat_service(3).await;
        let account = credentials(1);
        let result = service.read(&account, 5).await.unwrap();
        assert_eq!(result.messages[0].id, "outlook:legacy-message");
        assert_eq!(
            service.rotated_refresh_token(&account).await.as_deref(),
            Some("baseline-rotated")
        );
        assert_eq!(
            state.calls.lock().await.as_slice(),
            [
                "token:<inherited>",
                "graph",
                &format!("token:{GRAPH_SCOPE}"),
                "outlook"
            ]
        );
        // Success sticks: future reads do not repeat the failing Graph path.
        service.read(&account, 5).await.unwrap();
        assert_eq!(state.calls.lock().await.last().unwrap(), "outlook");
        assert_eq!(state.calls.lock().await.len(), 5);
        server.abort();
    }
    #[tokio::test]
    async fn rejected_baseline_grant_stops_without_api_or_other_scope_attempts() {
        let (service, state, server) = compat_service(4).await;
        assert!(service.read(&credentials(1), 5).await.is_err());
        assert_eq!(state.calls.lock().await.as_slice(), ["token:<inherited>"]);
        server.abort();
    }
    #[tokio::test]
    async fn scoped_throttle_does_not_fallback_or_discard_retry_after() {
        let (service, state, server) = compat_service(6).await;
        let account = credentials(1);
        let error = match service.read(&account, 5).await {
            Ok(_) => panic!("must throttle"),
            Err(error) => error,
        };
        assert_eq!(
            error.downcast_ref::<RemoteError>().unwrap().retry_after,
            Some(55)
        );
        assert_eq!(state.calls.lock().await.len(), 3);
        let entry = service.state(&account).await.unwrap();
        assert!(
            entry
                .lock()
                .await
                .blocked_until
                .unwrap()
                .saturating_duration_since(Instant::now())
                > Duration::from_secs(50)
        );
        server.abort();
    }

    #[derive(Clone)]
    struct PoolMock {
        connections: Arc<std::sync::atomic::AtomicUsize>,
        examines: Arc<std::sync::atomic::AtomicUsize>,
        fetches: Arc<std::sync::atomic::AtomicUsize>,
        closed: Arc<std::sync::atomic::AtomicUsize>,
        total: Arc<std::sync::atomic::AtomicU32>,
        validity: Arc<std::sync::atomic::AtomicU32>,
        pause_fetch: Arc<AtomicBool>,
        fetch_started: Arc<tokio::sync::Notify>,
        close_first_after_fetch: bool,
    }
    impl PoolMock {
        fn new() -> Self {
            Self {
                connections: Arc::new(0.into()),
                examines: Arc::new(0.into()),
                fetches: Arc::new(0.into()),
                closed: Arc::new(0.into()),
                total: Arc::new(1.into()),
                validity: Arc::new(7.into()),
                pause_fetch: Arc::new(false.into()),
                fetch_started: Arc::new(tokio::sync::Notify::new()),
                close_first_after_fetch: false,
            }
        }
        async fn connect(&self) -> Result<async_imap::Session<tokio::io::DuplexStream>> {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let connection = self.connections.fetch_add(1, Ordering::SeqCst) + 1;
            let (client, server) = tokio::io::duplex(16_384);
            let state = self.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(server);
                let mut reader = BufReader::new(reader);
                writer
                    .write_all(b"* OK pooled fixture ready\r\n")
                    .await
                    .unwrap();
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let Some((tag, command)) = line.trim_end().split_once(' ') else {
                        break;
                    };
                    let response = if command.starts_with("LOGIN ") {
                        format!("{tag} OK authenticated\r\n")
                    } else if command.starts_with("EXAMINE ") {
                        state.examines.fetch_add(1, Ordering::SeqCst);
                        format!(
                            "* {} EXISTS\r\n* OK [UIDVALIDITY {}] UIDs valid\r\n{tag} OK [READ-ONLY] selected\r\n",
                            state.total.load(Ordering::SeqCst),
                            state.validity.load(Ordering::SeqCst)
                        )
                    } else if command.starts_with("FETCH ") || command.starts_with("UID FETCH ") {
                        state.fetches.fetch_add(1, Ordering::SeqCst);
                        state.fetch_started.notify_waiters();
                        if state.pause_fetch.load(Ordering::SeqCst) {
                            // Wait for EOF: the client must drop a cancelled/timeout socket.
                            line.clear();
                            let _ = reader.read_line(&mut line).await;
                            break;
                        }
                        let uid_mode = command.starts_with("UID FETCH ");
                        let set = command
                            .strip_prefix("UID FETCH ")
                            .or_else(|| command.strip_prefix("FETCH "))
                            .unwrap()
                            .split_whitespace()
                            .next()
                            .unwrap();
                        let total = state.total.load(Ordering::SeqCst);
                        let (first, last) = if uid_mode {
                            let sequence = set.parse::<u32>().unwrap().saturating_sub(1000);
                            (sequence, sequence)
                        } else if let Some((first, last)) = set.split_once(':') {
                            (first.parse().unwrap(), last.parse().unwrap())
                        } else {
                            let number = set.parse().unwrap();
                            (number, number)
                        };
                        let mut response = String::new();
                        for sequence in first.max(1)..=last.min(total) {
                            let raw = format!(
                                "Subject: Verification code\r\nContent-Type: text/plain\r\n\r\nYour code is {:06}",
                                sequence + 1000
                            );
                            response.push_str(&format!(
                                "* {sequence} FETCH (UID {} BODY[]<0> {{{}}}\r\n{raw})\r\n",
                                sequence + 1000,
                                raw.len()
                            ));
                        }
                        response.push_str(&format!("{tag} OK fetched\r\n"));
                        if state.close_first_after_fetch && connection == 1 {
                            let _ = writer.write_all(response.as_bytes()).await;
                            break;
                        }
                        response
                    } else {
                        panic!("Unexpected fixture IMAP command (no logout/search expected)");
                    };
                    if writer.write_all(response.as_bytes()).await.is_err() {
                        break;
                    }
                }
                state.closed.fetch_add(1, Ordering::SeqCst);
            });
            let mut client = async_imap::Client::new(client);
            client.read_response().await?;
            client
                .login("fixture@example.com", "fixture")
                .await
                .map_err(|(error, _)| error.into())
        }
    }
    fn pool_request() -> MailRequest<'static> {
        MailRequest {
            limit: 5,
            offset: 0,
            id: None,
            full_body: false,
            check_only: false,
        }
    }
    #[tokio::test]
    async fn validation_imap_checks_empty_inbox_without_fetching_messages() {
        let _background_test = crate::import_validation::background_test_guard().await;
        let server = PoolMock::new();
        server.total.store(0, Ordering::SeqCst);
        let mut session = server.connect().await.unwrap();
        validate_imap_session(&mut session).await.unwrap();
        assert_eq!(server.examines.load(Ordering::SeqCst), 1);
        assert_eq!(server.fetches.load(Ordering::SeqCst), 0);
        drop(session);
        timeout(Duration::from_secs(1), async {
            while server.closed.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn imap_pool_reuses_authentication_but_fetches_new_mail_every_time() {
        let pool = ImapPool::new(32, Duration::from_secs(90));
        let server = PoolMock::new();
        let (first, phases) =
            pooled_imap_read(&pool, 1, 1, pool_request(), Duration::from_secs(1), || {
                server.connect()
            })
            .await
            .unwrap();
        assert!(!phases.reused);
        assert_eq!(first[0].id, "imap:7:1001");
        server.total.store(2, Ordering::SeqCst);
        let (second, phases) =
            pooled_imap_read(&pool, 1, 1, pool_request(), Duration::from_secs(1), || {
                server.connect()
            })
            .await
            .unwrap();
        assert!(phases.reused && !phases.reconnected);
        assert_eq!(second[0].id, "imap:7:1002");
        assert_eq!(second[0].code.as_ref().unwrap().value, "001002");
        assert_eq!(server.connections.load(Ordering::SeqCst), 1);
        assert_eq!(server.examines.load(Ordering::SeqCst), 2);
        assert_eq!(server.fetches.load(Ordering::SeqCst), 2);
    }
    #[tokio::test]
    async fn imap_pool_reconnects_once_after_stale_socket_disconnect() {
        let pool = ImapPool::new(32, Duration::from_secs(90));
        let mut server = PoolMock::new();
        server.close_first_after_fetch = true;
        pooled_imap_read(&pool, 1, 1, pool_request(), Duration::from_secs(1), || {
            server.connect()
        })
        .await
        .unwrap();
        let (messages, phases) =
            pooled_imap_read(&pool, 1, 1, pool_request(), Duration::from_secs(1), || {
                server.connect()
            })
            .await
            .unwrap();
        assert!(phases.reused && phases.reconnected);
        assert_eq!(messages.len(), 1);
        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
        assert_eq!(pool.state.lock().await.idle.len(), 1);
    }
    #[tokio::test]
    async fn imap_pool_cancellation_drops_checked_out_socket() {
        let pool = ImapPool::new(32, Duration::from_secs(90));
        let server = PoolMock::new();
        pooled_imap_read(&pool, 1, 1, pool_request(), Duration::from_secs(1), || {
            server.connect()
        })
        .await
        .unwrap();
        server.pause_fetch.store(true, Ordering::SeqCst);
        let notified = server.fetch_started.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let running_pool = pool.clone();
        let running_server = server.clone();
        let request = tokio::spawn(async move {
            pooled_imap_read(
                &running_pool,
                1,
                1,
                pool_request(),
                Duration::from_secs(2),
                || running_server.connect(),
            )
            .await
        });
        timeout(Duration::from_secs(1), notified).await.unwrap();
        request.abort();
        let _ = request.await;
        assert!(pool.state.lock().await.idle.is_empty());
        server.pause_fetch.store(false, Ordering::SeqCst);
        let (_, phases) =
            pooled_imap_read(&pool, 1, 1, pool_request(), Duration::from_secs(1), || {
                server.connect()
            })
            .await
            .unwrap();
        assert!(!phases.reused);
        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
    }
    #[tokio::test]
    async fn imap_pool_timeout_retries_only_once_and_never_returns_dirty_stream() {
        let pool = ImapPool::new(32, Duration::from_secs(90));
        let server = PoolMock::new();
        pooled_imap_read(&pool, 1, 1, pool_request(), Duration::from_secs(1), || {
            server.connect()
        })
        .await
        .unwrap();
        server.pause_fetch.store(true, Ordering::SeqCst);
        assert!(
            pooled_imap_read(
                &pool,
                1,
                1,
                pool_request(),
                Duration::from_millis(30),
                || server.connect()
            )
            .await
            .is_err()
        );
        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
        assert!(pool.state.lock().await.idle.is_empty());
        server.pause_fetch.store(false, Ordering::SeqCst);
        pooled_imap_read(&pool, 1, 1, pool_request(), Duration::from_secs(1), || {
            server.connect()
        })
        .await
        .unwrap();
        assert_eq!(server.connections.load(Ordering::SeqCst), 3);
    }
    #[tokio::test]
    async fn imap_pool_credential_replacement_and_explicit_invalidation_revoke_sessions() {
        let pool = ImapPool::new(32, Duration::from_secs(90));
        let server = PoolMock::new();
        let mut account = AccountState::new("original");
        let original_generation = account.generation;
        pooled_imap_read(
            &pool,
            1,
            account.generation,
            pool_request(),
            Duration::from_secs(1),
            || server.connect(),
        )
        .await
        .unwrap();
        account.current_refresh = "rotated".into();
        account.sync_credentials("rotated");
        assert_eq!(account.generation, original_generation);
        let (_, phases) = pooled_imap_read(
            &pool,
            1,
            account.generation,
            pool_request(),
            Duration::from_secs(1),
            || server.connect(),
        )
        .await
        .unwrap();
        assert!(phases.reused);
        account.sync_credentials("replacement");
        assert_ne!(account.generation, original_generation);
        let (_, phases) = pooled_imap_read(
            &pool,
            1,
            account.generation,
            pool_request(),
            Duration::from_secs(1),
            || server.connect(),
        )
        .await
        .unwrap();
        assert!(!phases.reused);
        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
        let (session, ticket) = pool.checkout(1, account.generation).await;
        pool.invalidate(1).await;
        pool.checkin(1, account.generation, ticket, session.unwrap())
            .await;
        assert!(pool.state.lock().await.idle.is_empty());
    }
    #[tokio::test]
    async fn imap_pool_is_bounded_evicts_oldest_and_expires_idle_sockets() {
        let pool = ImapPool::new(2, Duration::from_secs(90));
        let server = PoolMock::new();
        for key in 1..=3 {
            pooled_imap_read(
                &pool,
                key,
                1,
                pool_request(),
                Duration::from_secs(1),
                || server.connect(),
            )
            .await
            .unwrap();
        }
        assert_eq!(pool.state.lock().await.idle.len(), 2);
        assert!(!pool.state.lock().await.idle.contains_key(&1));
        let (_, phases) =
            pooled_imap_read(&pool, 2, 1, pool_request(), Duration::from_secs(1), || {
                server.connect()
            })
            .await
            .unwrap();
        assert!(phases.reused);
        let expiring = ImapPool::new(2, Duration::from_millis(30));
        pooled_imap_read(
            &expiring,
            1,
            1,
            pool_request(),
            Duration::from_secs(1),
            || server.connect(),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert!(expiring.state.lock().await.idle.is_empty());
        let (_, phases) = pooled_imap_read(
            &expiring,
            1,
            1,
            pool_request(),
            Duration::from_secs(1),
            || server.connect(),
        )
        .await
        .unwrap();
        assert!(!phases.reused);
    }
    #[tokio::test]
    async fn imap_pool_uidvalidity_and_missing_uid_errors_do_not_reconnect() {
        let pool = ImapPool::new(32, Duration::from_secs(90));
        let server = PoolMock::new();
        pooled_imap_read(&pool, 1, 1, pool_request(), Duration::from_secs(1), || {
            server.connect()
        })
        .await
        .unwrap();
        server.validity.store(8, Ordering::SeqCst);
        let request = MailRequest {
            id: Some("imap:7:1001"),
            ..pool_request()
        };
        assert!(
            pooled_imap_read(&pool, 1, 1, request, Duration::from_secs(1), || server
                .connect())
            .await
            .is_err()
        );
        assert_eq!(server.connections.load(Ordering::SeqCst), 1);
        assert!(pool.state.lock().await.idle.is_empty());
        pooled_imap_read(&pool, 1, 1, pool_request(), Duration::from_secs(1), || {
            server.connect()
        })
        .await
        .unwrap();
        let request = MailRequest {
            id: Some("imap:8:9999"),
            ..pool_request()
        };
        assert!(
            pooled_imap_read(&pool, 1, 1, request, Duration::from_secs(1), || server
                .connect())
            .await
            .is_err()
        );
        assert_eq!(server.connections.load(Ordering::SeqCst), 2);
        assert!(pool.state.lock().await.idle.is_empty());
        assert!(!stale_imap_connection(&anyhow!("MIME parsing failed")));
    }
    #[test]
    fn multipart_alternative_retains_html_head_style_and_uses_plain_for_otp() {
        let raw=b"Subject: Verification\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=parts\r\n\r\n--parts\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nYour code is 123456\r\n--parts\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<!doctype html><html><head><style>.card{color:red}</style></head><body><div class=card>Your code is 123456</div><a href=\"https://example.com/verify\">Verify</a></body></html>\r\n--parts--\r\n";
        let message = mime_message(raw, 7, 1001).unwrap();
        assert_eq!(message.content_type, "html");
        assert!(
            message
                .body
                .contains("<head><style>.card{color:red}</style></head>")
        );
        assert!(message.body.contains("https://example.com/verify"));
        assert_eq!(message.code.unwrap().value, "123456");
        assert_eq!(message.snippet, "Your code is 123456");
    }

    #[tokio::test]
    async fn live_limit_reduction_waits_for_inflight_work_and_keeps_account_cache() {
        let service = MailService::new(MailOptions {
            max_concurrent: 8,
            token_concurrency: 3,
            ..MailOptions::default()
        })
        .unwrap();
        let cached = service.state(&credentials(1)).await.unwrap();
        let occupied_work = service.inner.work.acquire_many(8).await.unwrap();
        let occupied_tokens = service.inner.tokens.acquire_many(3).await.unwrap();
        let updating = service.clone();
        let task = tokio::spawn(async move { updating.reconfigure_limits(4, 1).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!task.is_finished());
        drop(occupied_work);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!task.is_finished());
        drop(occupied_tokens);
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(service.inner.work.available_permits(), 4);
        assert_eq!(service.inner.tokens.available_permits(), 1);
        assert!(Arc::ptr_eq(
            &cached,
            &service.state(&credentials(1)).await.unwrap()
        ));
        service.reconfigure_limits(12, 5).await.unwrap();
        assert_eq!(service.inner.work.available_permits(), 12);
        assert_eq!(service.inner.tokens.available_permits(), 5);
        service.reconfigure_limits(0, 0).await.unwrap();
        assert_eq!(*service.inner.limits.lock().await, (4, 1));
    }
    #[tokio::test]
    async fn cancelled_limit_update_keeps_completed_stage_consistent() {
        let service = MailService::new(MailOptions {
            max_concurrent: 8,
            token_concurrency: 3,
            ..MailOptions::default()
        })
        .unwrap();
        let occupied = service.inner.tokens.acquire_many(3).await.unwrap();
        let updating = service.clone();
        let task = tokio::spawn(async move { updating.reconfigure_limits(4, 1).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        task.abort();
        let _ = task.await;
        assert_eq!(*service.inner.limits.lock().await, (4, 3));
        assert_eq!(service.inner.work.available_permits(), 4);
        drop(occupied);
        service.reconfigure_limits(4, 1).await.unwrap();
        assert_eq!(service.inner.work.available_permits(), 4);
        assert_eq!(service.inner.tokens.available_permits(), 1);
    }

    #[derive(Clone, Default)]
    struct ValidationMock {
        tokens: Arc<Mutex<HashMap<String, usize>>>,
        mail_calls: Arc<Mutex<HashMap<String, usize>>>,
        active: Arc<std::sync::atomic::AtomicUsize>,
        maximum: Arc<std::sync::atomic::AtomicUsize>,
        entered: Arc<tokio::sync::Notify>,
    }
    async fn validation_token(
        axum::extract::State(state): axum::extract::State<ValidationMock>,
        axum::Form(form): axum::Form<HashMap<String, String>>,
    ) -> (StatusCode, axum::Json<Value>) {
        let client = &form["client_id"];
        if client == "styled" {
            assert_eq!(form["refresh_token"], "AbC!*$+/_=-");
        }
        *state.tokens.lock().await.entry(client.clone()).or_default() += 1;
        let response = |status, body| (status, axum::Json(body));
        if client == "invalid" {
            return response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({
                "error":"invalid_grant","error_description":"PRIVATE_REFRESH_TOKEN@example.test"}),
            );
        }
        if client == "throttled" {
            return response(
                StatusCode::TOO_MANY_REQUESTS,
                serde_json::json!({"error":"slow_down"}),
            );
        }
        if client == "denied"
            && form
                .get("scope")
                .is_some_and(|scope| scope.contains("IMAP"))
        {
            return response(
                StatusCode::FORBIDDEN,
                serde_json::json!({"error":"access_denied"}),
            );
        }
        response(
            StatusCode::OK,
            serde_json::json!({
                "access_token":client, "refresh_token":format!("rotated-{client}"),
                "expires_in":3600,"scope":"Mail.Read"
            }),
        )
    }
    async fn validation_mail(
        axum::extract::State(state): axum::extract::State<ValidationMock>,
        headers: axum::http::HeaderMap,
        axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
    ) -> (StatusCode, axum::Json<Value>) {
        let client = headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix("Bearer ")
            .unwrap()
            .to_owned();
        let number = {
            let mut calls = state.mail_calls.lock().await;
            let count = calls.entry(client.clone()).or_default();
            *count += 1;
            *count
        };
        assert!(matches!(
            query.get("$select").map(String::as_str),
            Some("id" | "Id")
        ));
        assert_eq!(query.get("$top").unwrap(), "1");
        if client == "denied" {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({"error":{"code":"AccessDenied"}})),
            );
        }
        let active = state.active.fetch_add(1, Ordering::SeqCst) + 1;
        state.maximum.fetch_max(active, Ordering::SeqCst);
        if matches!(client.as_str(), "slow" | "cancel") && number == 1 {
            state.entered.notify_one();
            tokio::time::sleep(Duration::from_secs(2)).await;
        } else {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        state.active.fetch_sub(1, Ordering::SeqCst);
        (StatusCode::OK, axum::Json(serde_json::json!({"value":[]})))
    }
    async fn validation_fixture(
        seconds: u64,
    ) -> (MailService, ValidationMock, tokio::task::JoinHandle<()>) {
        use axum::{
            Router,
            routing::{get, post},
        };
        let state = ValidationMock::default();
        let app = Router::new()
            .route("/consumers/oauth2/v2.0/token", post(validation_token))
            .route("/me/messages", get(validation_mail))
            .route("/outlook/messages", get(validation_mail))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut service = MailService::new(MailOptions {
            operation_timeout_secs: seconds,
            max_concurrent: 4,
            ..MailOptions::default()
        })
        .unwrap();
        let inner = Arc::get_mut(&mut service.inner).unwrap();
        inner.token_base = format!("http://{address}");
        inner.graph_base = format!("http://{address}/me/");
        inner.outlook_base = format!("http://{address}/outlook/");
        (service, state, server)
    }
    fn validation_input(client: &str) -> NewAccount {
        NewAccount {
            email: "fixture@example.test".into(),
            refresh_token: "old-refresh".into(),
            client_id: client.into(),
            tenant_id: "consumers".into(),
            raw_input: "original|private|input".into(),
        }
    }
    #[tokio::test]
    async fn validation_empty_mailbox_rotation_duplicates_and_safe_failures() {
        let _background_test = crate::import_validation::background_test_guard().await;
        let (service, state, server) = validation_fixture(40).await;
        let item = validation_input("valid");
        let results =
            futures_util::future::join_all((0..6).map(|_| service.validate_account(&item))).await;
        for result in results {
            let validated = result.unwrap();
            assert_eq!(validated.refresh_token, "rotated-valid");
            assert_eq!(validated.raw_input, item.raw_input);
        }
        assert_eq!(state.tokens.lock().await.get("valid"), Some(&1));
        assert_eq!(state.mail_calls.lock().await.get("valid"), Some(&6));
        let mut rotated_item = validation_input("valid");
        rotated_item.refresh_token = "rotated-valid".into();
        service.validate_account(&rotated_item).await.unwrap();
        assert_eq!(state.tokens.lock().await.get("valid"), Some(&1));
        for (client, expected) in [
            ("invalid", AccountValidationError::Credentials),
            ("denied", AccountValidationError::Permissions),
            ("throttled", AccountValidationError::Throttled),
        ] {
            let error = service
                .validate_account(&validation_input(client))
                .await
                .err()
                .unwrap();
            assert_eq!(error, expected);
            assert!(!format!("{error} {error:?}").contains("PRIVATE_REFRESH"));
            assert!(!error.to_string().contains('@'));
        }
        assert!(service.inner.states.lock().await.is_empty());
        assert!(service.inner.rotations.lock().await.is_empty());
        assert!(service.inner.imap_pool.state.lock().await.idle.is_empty());
        server.abort();
    }
    #[tokio::test]
    async fn validation_styled_import_normalizes_before_oauth_and_returns_canonical_fields() {
        let _background_test = crate::import_validation::background_test_guard().await;
        let (service, _, server) = validation_fixture(40).await;
        let item = NewAccount {
            email: "\u{2066}𝑨＠ｅｘａｍｐｌｅ．ｃｏｍ\u{2069}".into(),
            refresh_token: "𝑨𝒃𝑪！＊＄＋／＿＝－".into(),
            client_id: "𝘀𝘁𝘆𝗹𝗲𝗱".into(),
            tenant_id: "𝒄𝒐𝒏𝒔𝒖𝒎𝒆𝒓𝒔".into(),
            raw_input: "original styled input 𝑨！＊＄".into(),
        };
        let validated = service.validate_account(&item).await.unwrap();
        assert_eq!(validated.email, "A@example.com");
        assert_eq!(validated.client_id, "styled");
        assert_eq!(validated.tenant_id, "consumers");
        assert_eq!(validated.refresh_token, "rotated-styled");
        assert_eq!(validated.raw_input, item.raw_input);
        server.abort();
    }
    #[tokio::test]
    async fn validation_connection_failure_is_safe_network_category() {
        let _background_test = crate::import_validation::background_test_guard().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let mut service = MailService::new(MailOptions::default()).unwrap();
        Arc::get_mut(&mut service.inner).unwrap().token_base = format!("http://{address}");
        assert_eq!(
            service
                .validate_account(&validation_input("network"))
                .await
                .err(),
            Some(AccountValidationError::Network)
        );
    }
    #[tokio::test]
    async fn validation_shares_two_background_slots_and_preserves_interactive_capacity() {
        let _background_test = crate::import_validation::background_test_guard().await;
        let (service, state, server) = validation_fixture(40).await;
        let background = shared_background_slots();
        // Simulate one /readall worker: only one import may use the other slot.
        let readall = background.acquire().await.unwrap();
        let items: Vec<_> = (0..6)
            .map(|i| validation_input(&format!("client-{i}")))
            .collect();
        let results =
            futures_util::future::join_all(items.iter().map(|item| service.validate_account(item)))
                .await;
        assert!(results.into_iter().all(|result| result.is_ok()));
        assert_eq!(state.maximum.load(Ordering::SeqCst), 1);
        assert_eq!(service.inner.work.available_permits(), 4);
        drop(readall);
        state.maximum.store(0, Ordering::SeqCst);
        let results =
            futures_util::future::join_all(items.iter().map(|item| service.validate_account(item)))
                .await;
        assert!(results.into_iter().all(|result| result.is_ok()));
        assert!(state.maximum.load(Ordering::SeqCst) <= 2);
        server.abort();
    }
    #[tokio::test]
    async fn validation_timeout_cancellation_and_queue_deadline_keep_rotations_without_live_cache()
    {
        let _background_test = crate::import_validation::background_test_guard().await;
        let (service, state, server) = validation_fixture(1).await;
        let input = validation_input("slow");
        let error = service.validate_account(&input).await.err().unwrap();
        assert_eq!(error, AccountValidationError::Timeout);
        let validated = service.validate_account(&input).await.unwrap();
        assert_eq!(validated.refresh_token, "rotated-slow");
        assert_eq!(state.tokens.lock().await.get("slow"), Some(&1));
        let background = shared_background_slots();
        let occupied = background.acquire_many(2).await.unwrap();
        assert_eq!(
            service
                .validate_account(&validation_input("queued"))
                .await
                .err(),
            Some(AccountValidationError::Timeout)
        );
        assert!(!state.tokens.lock().await.contains_key("queued"));
        drop(occupied);
        let task_service = service.clone();
        // Consume the prior slow-call notification before waiting on cancel.
        let _ = state.entered.notified().await;
        let task = tokio::spawn(async move {
            task_service
                .validate_account(&validation_input("cancel"))
                .await
        });
        timeout(Duration::from_secs(2), state.entered.notified())
            .await
            .unwrap();
        task.abort();
        let _ = task.await;
        let validated = service
            .validate_account(&validation_input("cancel"))
            .await
            .unwrap();
        assert_eq!(validated.refresh_token, "rotated-cancel");
        assert_eq!(state.tokens.lock().await.get("cancel"), Some(&1));
        assert!(service.inner.states.lock().await.is_empty());
        assert!(service.inner.rotations.lock().await.is_empty());
        assert!(service.inner.imap_pool.state.lock().await.idle.is_empty());
        server.abort();
    }

    #[derive(Clone, Default)]
    struct DetailMock {
        mode: u8,
        commands: Arc<Mutex<Vec<String>>>,
        part_started: Arc<tokio::sync::Notify>,
        closed: Arc<AtomicBool>,
    }
    impl DetailMock {
        async fn connect(&self) -> Result<async_imap::Session<tokio::io::DuplexStream>> {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let (client, server) = tokio::io::duplex(65_536);
            let state = self.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(server);
                let mut reader = BufReader::new(reader);
                writer
                    .write_all(b"* OK detail fixture ready\r\n")
                    .await
                    .unwrap();
                let header = if state.mode == 9 {
                    "Subject: Verification\r\nFrom: Example <sender@example.test>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n"
                } else if state.mode == 5 {
                    "Subject: Verification\r\nFrom: Example <sender@example.test>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n"
                } else {
                    "Subject: Verification\r\nFrom: Example <sender@example.test>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=parts\r\n\r\n"
                };
                let html = if state.mode == 8 {
                    "<!doctype html><html><head><style>.mail{color:red}</style></head><body><table cellpadding='0'><tr><td>Café code: 654321 &amp; fin</td></tr></table></body></html>"
                } else {
                    "<!doctype html><html><head><style>.mail{color:red}</style></head><body><table cellpadding='0'><tr><td>Full code: 654321 &amp; fin</td></tr></table></body></html>"
                };
                let plain = if state.mode == 5 {
                    format!("{}\nYour code is 654321", "x".repeat(PREVIEW_BYTES + 10))
                } else {
                    "Your code is 654321".to_owned()
                };
                let html_bytes = if state.mode == 8 {
                    html.chars().map(|c| c as u8).collect::<Vec<_>>()
                } else {
                    html.as_bytes().to_vec()
                };
                let html_data =
                    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, html_bytes);
                let html_charset = if state.mode == 8 {
                    "WINDOWS-1252"
                } else {
                    "UTF-8"
                };
                let html_size = if matches!(state.mode, 1 | 6) {
                    MAX_HTTP_BYTES + 1
                } else {
                    html_data.len()
                };
                let structure = if state.mode == 4 {
                    "(\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 0 0)".to_owned()
                } else if state.mode == 5 {
                    format!(
                        "(\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" {} 2)",
                        plain.len()
                    )
                } else {
                    format!(
                        "((\"APPLICATION\" \"OCTET-STREAM\" NIL NIL NIL \"BASE64\" 10485760 NIL (\"ATTACHMENT\" (\"FILENAME\" \"large.bin\")) NIL NIL)((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" {} 1)(\"TEXT\" \"HTML\" (\"CHARSET\" \"{html_charset}\") NIL NIL \"BASE64\" {html_size} 1) \"ALTERNATIVE\") \"MIXED\")",
                        plain.len()
                    )
                };
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let Some((tag, command)) = line.trim_end().split_once(' ') else {
                        break;
                    };
                    state.commands.lock().await.push(command.to_owned());
                    let response = if command.starts_with("LOGIN ") {
                        format!("{tag} OK authenticated\r\n")
                    } else if command.starts_with("EXAMINE ") {
                        format!(
                            "* {} EXISTS\r\n* OK [UIDVALIDITY 7] UIDs valid\r\n{tag} OK selected\r\n",
                            if matches!(state.mode, 6 | 7) { 2 } else { 1 }
                        )
                    } else if command.contains("RFC822.SIZE") {
                        if state.mode == 9 {
                            let mut raw = format!("{header}{html}");
                            raw.push_str(&" ".repeat(19325 - raw.len()));
                            format!(
                                "* 1 FETCH (UID 1001 RFC822.SIZE 67510 BODY[]<0> {{{}}}\r\n{raw})\r\n{tag} OK fetched\r\n",
                                raw.len()
                            )
                        } else if state.mode == 5 {
                            let raw = format!("{header}{plain}");
                            let prefix = &raw[..PREVIEW_BYTES];
                            format!(
                                "* 1 FETCH (UID 1001 RFC822.SIZE {} BODY[]<0> {{{}}}\r\n{prefix})\r\n{tag} OK fetched\r\n",
                                raw.len(),
                                prefix.len()
                            )
                        } else {
                            // A real truncated partial literal fills the requested
                            // window; a shorter literal already means EOF per RFC.
                            let limit = if command.contains("<0.131072>") {
                                PREVIEW_BYTES
                            } else {
                                DETAIL_BYTES
                            };
                            let mut prefix = format!(
                                "{header}--parts\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment\r\n\r\n"
                            );
                            prefix.push_str(&"A".repeat(limit - prefix.len()));
                            if matches!(state.mode, 6 | 7) {
                                let normal = "Subject: Normal verification\r\nContent-Type: text/plain\r\n\r\nYour code is 246810";
                                format!(
                                    "* 1 FETCH (UID 1001 RFC822.SIZE 11000000 BODY[]<0> {{{}}}\r\n{prefix})\r\n* 2 FETCH (UID 1002 RFC822.SIZE {} BODY[]<0> {{{}}}\r\n{normal})\r\n{tag} OK fetched\r\n",
                                    prefix.len(),
                                    normal.len(),
                                    normal.len()
                                )
                            } else {
                                format!(
                                    "* 1 FETCH (UID 1001 RFC822.SIZE 11000000 BODY[]<0> {{{}}}\r\n{prefix})\r\n{tag} OK fetched\r\n",
                                    prefix.len()
                                )
                            }
                        }
                    } else if command.contains("BODYSTRUCTURE") {
                        if state.mode == 7 {
                            let _ = writer
                                .write_all(b"* 1 FETCH (UID 1001 BODYSTRUCTURE (")
                                .await;
                            break;
                        }
                        format!(
                            "* 1 FETCH (UID 1001 BODYSTRUCTURE {structure} BODY[HEADER]<0> {{{}}}\r\n{header})\r\n{tag} OK fetched\r\n",
                            header.len()
                        )
                    } else if command.contains(".MIME]") {
                        state.part_started.notify_one();
                        if state.mode == 3 {
                            line.clear();
                            let _ = reader.read_line(&mut line).await;
                            break;
                        }
                        let mut response = "* 1 FETCH (UID 1001".to_owned();
                        let selected = if state.mode == 4 {
                            vec![("1", "Content-Type: text/plain; charset=utf-8\r\n\r\n", "")]
                        } else if state.mode == 5 {
                            vec![(
                                "1",
                                "Content-Type: text/plain; charset=utf-8\r\n\r\n",
                                plain.as_str(),
                            )]
                        } else {
                            vec![
                                (
                                    "2.1",
                                    "Content-Type: text/plain; charset=utf-8\r\n\r\n",
                                    plain.as_str(),
                                ),
                                (
                                    "2.2",
                                    "Content-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n",
                                    if state.mode == 2 {
                                        &html_data[..4]
                                    } else {
                                        &html_data
                                    },
                                ),
                            ]
                        };
                        for (path, mime, data) in selected {
                            assert!(command.contains(&format!("BODY.PEEK[{path}]")));
                            if state.mode != 8 {
                                response.push_str(&format!(
                                    " BODY[{path}.MIME]<0> {{{}}}\r\n{mime}",
                                    mime.len()
                                ));
                            }
                            response.push_str(&format!(
                                " BODY[{path}]<0> {{{}}}\r\n{data}",
                                data.len()
                            ));
                        }
                        response.push_str(&format!(")\r\n{tag} OK fetched\r\n"));
                        response
                    } else {
                        panic!("Unexpected detail fixture command");
                    };
                    if writer.write_all(response.as_bytes()).await.is_err() {
                        break;
                    }
                }
                state.closed.store(true, Ordering::SeqCst);
            });
            let mut client = async_imap::Client::new(client);
            client.read_response().await?;
            client
                .login("fixture@example.test", "fixture")
                .await
                .map_err(|(error, _)| error.into())
        }
    }
    fn detail_request() -> MailRequest<'static> {
        MailRequest {
            id: Some("imap:7:1001"),
            ..pool_request()
        }
    }
    #[tokio::test]
    async fn imap_short_complete_literal_ignores_stale_advertised_size() {
        let mock = DetailMock {
            mode: 9,
            ..DetailMock::default()
        };
        let pool = ImapPool::new(32, Duration::from_secs(90));
        for request in [
            detail_request(),
            MailRequest {
                full_body: true,
                ..pool_request()
            },
        ] {
            let detail = request.id.is_some();
            let (messages, _) =
                pooled_imap_read(&pool, 1, 1, request, Duration::from_secs(2), || {
                    mock.connect()
                })
                .await
                .unwrap();
            assert_eq!(messages[0].code.as_ref().unwrap().value, "654321");
            if detail {
                assert_eq!(messages[0].content_type, "html");
                assert!(messages[0].body.contains("<style>.mail{color:red}</style>"));
                assert!(messages[0].body.contains("</body></html>"));
            }
        }
        let commands = mock.commands.lock().await;
        assert_eq!(
            commands
                .iter()
                .filter(|command| command.starts_with("LOGIN "))
                .count(),
            1
        );
        assert!(
            !commands
                .iter()
                .any(|command| command.contains("BODYSTRUCTURE"))
        );
        assert_eq!(pool.state.lock().await.idle.len(), 1);
    }
    #[tokio::test]
    async fn imap_selected_parts_decode_from_bodystructure_when_mime_headers_omitted() {
        let mock = DetailMock {
            mode: 8,
            ..DetailMock::default()
        };
        let pool = ImapPool::new(32, Duration::from_secs(90));
        let (messages, _) = pooled_imap_read(
            &pool,
            1,
            1,
            detail_request(),
            Duration::from_secs(2),
            || mock.connect(),
        )
        .await
        .unwrap();
        let message = &messages[0];
        assert_eq!(message.content_type, "html");
        assert!(message.body.contains("Café code: 654321"));
        assert!(message.body.contains("<style>.mail{color:red}</style>"));
        assert!(message.body.contains("</body></html>"));
        assert_eq!(message.code.as_ref().unwrap().value, "654321");
        let commands = mock.commands.lock().await;
        assert!(
            commands
                .iter()
                .any(|command| command.contains("BODY.PEEK[2.2]"))
        );
        assert!(
            !commands
                .iter()
                .any(|command| command.contains("BODY.PEEK[1]"))
        );
        assert_eq!(pool.state.lock().await.idle.len(), 1);
    }
    #[tokio::test]
    async fn imap_large_attachment_preserves_complete_html_and_plain_otp_without_attachment_fetch()
    {
        let mock = DetailMock::default();
        let pool = ImapPool::new(32, Duration::from_secs(90));
        let (messages, _) = pooled_imap_read(
            &pool,
            1,
            1,
            detail_request(),
            Duration::from_secs(2),
            || mock.connect(),
        )
        .await
        .unwrap();
        let message = &messages[0];
        assert_eq!(message.content_type, "html");
        assert!(message.body.starts_with("<!doctype html>"));
        assert!(message.body.contains("<style>.mail{color:red}</style>"));
        assert!(message.body.contains("cellpadding='0'"));
        assert!(message.body.contains("</body></html>"));
        assert_eq!(message.code.as_ref().unwrap().value, "654321");
        assert_eq!(message.from_address, "sender@example.test");
        let commands = mock.commands.lock().await;
        assert!(
            commands
                .iter()
                .any(|command| command.contains("BODY.PEEK[2.2]"))
        );
        assert!(
            !commands
                .iter()
                .any(|command| command.contains("BODY.PEEK[1]"))
        );
        assert_eq!(pool.state.lock().await.idle.len(), 1);
    }
    #[tokio::test]
    async fn imap_incomplete_and_oversize_display_parts_fail_without_reusing_socket() {
        for mode in [1, 2] {
            let mock = DetailMock {
                mode,
                ..DetailMock::default()
            };
            let pool = ImapPool::new(32, Duration::from_secs(90));
            let error = pooled_imap_read(
                &pool,
                1,
                1,
                detail_request(),
                Duration::from_secs(2),
                || mock.connect(),
            )
            .await
            .err()
            .unwrap();
            assert!(error.to_string().contains(if mode == 1 {
                "vượt giới hạn"
            } else {
                "bị thiếu"
            }));
            assert!(pool.state.lock().await.idle.is_empty());
            assert_eq!(
                safe_mail_error(&error),
                Some(if mode == 1 {
                    MailContentError::TooLarge.safe_message()
                } else {
                    MailContentError::Incomplete.safe_message()
                })
            );
            if mode == 1 {
                assert!(
                    !mock
                        .commands
                        .lock()
                        .await
                        .iter()
                        .any(|command| command.contains(".MIME]"))
                );
            }
        }
    }
    #[tokio::test]
    async fn imap_empty_display_part_is_valid() {
        let mock = DetailMock {
            mode: 4,
            ..DetailMock::default()
        };
        let mut session = mock.connect().await.unwrap();
        let messages = fetch_imap_session(&mut session, 1, 0, Some("imap:7:1001"), true)
            .await
            .unwrap()
            .messages;
        assert!(messages[0].body.trim().is_empty());
        assert!(messages[0].code.is_none());
    }
    #[tokio::test]
    async fn imap_cancelled_display_part_fetch_closes_socket_and_does_not_pool_it() {
        let mock = DetailMock {
            mode: 3,
            ..DetailMock::default()
        };
        let pool = ImapPool::new(32, Duration::from_secs(90));
        let task_mock = mock.clone();
        let task_pool = pool.clone();
        let task = tokio::spawn(async move {
            pooled_imap_read(
                &task_pool,
                1,
                1,
                detail_request(),
                Duration::from_secs(10),
                || task_mock.connect(),
            )
            .await
        });
        timeout(Duration::from_secs(2), mock.part_started.notified())
            .await
            .unwrap();
        task.abort();
        let _ = task.await;
        timeout(Duration::from_secs(2), async {
            while !mock.closed.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(pool.state.lock().await.idle.is_empty());
    }
    #[tokio::test]
    async fn imap_list_recovers_body_hidden_behind_attachment() {
        let mock = DetailMock::default();
        let mut session = mock.connect().await.unwrap();
        let messages = fetch_imap_session(&mut session, 5, 0, None, false)
            .await
            .unwrap()
            .messages;
        assert!(messages[0].snippet.contains("654321"));
        assert_eq!(messages[0].code.as_ref().unwrap().value, "654321");
        assert!(
            !mock
                .commands
                .lock()
                .await
                .iter()
                .any(|command| command.contains("BODY.PEEK[1]"))
        );
    }
    #[tokio::test]
    async fn imap_codes_scan_complete_text_but_regular_preview_stays_bounded() {
        for full_body in [false, true] {
            let mock = DetailMock {
                mode: 5,
                ..DetailMock::default()
            };
            let pool = ImapPool::new(32, Duration::from_secs(90));
            let request = MailRequest {
                full_body,
                ..pool_request()
            };
            let (messages, _) =
                pooled_imap_read(&pool, 1, 1, request, Duration::from_secs(2), || {
                    mock.connect()
                })
                .await
                .unwrap();
            assert_eq!(
                messages[0].code.as_ref().map(|code| code.value.as_str()),
                full_body.then_some("654321")
            );
            assert_eq!(messages[0].body, messages[0].snippet);
            assert!(messages[0].body.len() <= 300);
            if full_body {
                assert!(!messages[0].code.as_ref().unwrap().context.is_empty());
            }
            assert_eq!(
                mock.commands
                    .lock()
                    .await
                    .iter()
                    .any(|command| command.contains("BODYSTRUCTURE")),
                full_body
            );
        }
    }
    #[test]
    fn safe_mail_error_only_exposes_typed_fixed_messages() {
        assert_eq!(
            safe_mail_error(&anyhow!("SECRET_TOKEN remote detail")),
            None
        );
        let typed =
            anyhow::Error::new(MailContentError::Incomplete).context("private provider context");
        assert_eq!(
            safe_mail_error(&typed),
            Some(MailContentError::Incomplete.safe_message())
        );
    }
    #[tokio::test]
    async fn imap_optional_snippet_failure_keeps_other_list_rows_and_discards_socket() {
        for mode in [6, 7] {
            let mock = DetailMock {
                mode,
                ..DetailMock::default()
            };
            let pool = ImapPool::new(32, Duration::from_secs(90));
            let (messages, _) =
                pooled_imap_read(&pool, 1, 1, pool_request(), Duration::from_secs(2), || {
                    mock.connect()
                })
                .await
                .unwrap();
            assert_eq!(messages.len(), 2);
            assert_eq!(messages[0].id, "imap:7:1002");
            assert_eq!(messages[0].code.as_ref().unwrap().value, "246810");
            assert_eq!(messages[1].id, "imap:7:1001");
            assert_eq!(messages[1].subject, "Verification");
            assert!(messages[1].snippet.is_empty());
            assert!(pool.state.lock().await.idle.is_empty());
            timeout(Duration::from_secs(1), async {
                while !mock.closed.load(Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
    }
}
