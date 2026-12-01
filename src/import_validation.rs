//! Shared admission and safe results for checking accounts before persistence.
use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock, Mutex, Weak,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

/// Imports and /readall share two IO slots, reserving interactive mail capacity.
pub fn shared_background_slots() -> Arc<Semaphore> {
    static SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(2)));
    SLOTS.clone()
}

/// Unit tests exercise the same process-global IO budget in separate runtimes.
/// Isolate only tests that own that resource; production admission is unchanged.
#[cfg(test)]
pub(crate) async fn background_test_guard() -> tokio::sync::MutexGuard<'static, ()> {
    static TEST_RESOURCE: AsyncMutex<()> = AsyncMutex::const_new(());
    TEST_RESOURCE.lock().await
}

/// Safe to display or log: never carries remote bodies, credentials, or addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountValidationError {
    Credentials,
    Permissions,
    Throttled,
    Network,
    Timeout,
    Unknown,
}
impl AccountValidationError {
    pub fn category(self) -> &'static str {
        match self {
            Self::Credentials => "credentials",
            Self::Permissions => "permissions",
            Self::Throttled => "throttled",
            Self::Network => "network",
            Self::Timeout => "timeout",
            Self::Unknown => "unknown",
        }
    }
}
impl std::fmt::Display for AccountValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Credentials => "Thông tin đăng nhập không hợp lệ hoặc đã hết hạn.",
            Self::Permissions => "Tài khoản chưa có quyền truy cập hộp thư.",
            Self::Throttled => "Máy chủ đang giới hạn yêu cầu; vui lòng thử lại sau.",
            Self::Network => "Không kết nối được máy chủ mail; vui lòng thử lại.",
            Self::Timeout => "Kiểm tra hộp thư quá thời gian cho phép; vui lòng thử lại.",
            Self::Unknown => "Chưa xác minh được hộp thư; vui lòng kiểm tra rồi thử lại.",
        })
    }
}
impl std::error::Error for AccountValidationError {}

static NEXT_TEMPORARY_ID: AtomicI64 = AtomicI64::new(-1);
const CAPACITY: usize = 256;
const TTL: Duration = Duration::from_secs(300);

pub(crate) struct ValidationEntry<T> {
    pub id: i64,
    pub state: AsyncMutex<T>,
}
type Entries<T> = HashMap<[u8; 32], (Instant, Arc<ValidationEntry<T>>)>;

/// Only temporary token state is retained. Mailbox messages and connections are
/// never cached here. Matching imports serialize refreshes, including after a
/// cancelled request has already rotated its token.
pub(crate) struct ValidationRegistry<T> {
    entries: Arc<Mutex<Entries<T>>>,
    aliases: Mutex<HashMap<[u8; 32], Weak<ValidationEntry<T>>>>,
    reaper_started: AtomicBool,
}
impl<T: Send + 'static> ValidationRegistry<T> {
    pub fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            aliases: Mutex::new(HashMap::new()),
            reaper_started: AtomicBool::new(false),
        }
    }
    pub fn entry(
        &self,
        key: [u8; 32],
        make: impl FnOnce() -> T,
    ) -> Result<Arc<ValidationEntry<T>>, AccountValidationError> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        entries.retain(|_, (used, entry)| used.elapsed() < TTL || Arc::strong_count(entry) > 1);
        if let Some((used, entry)) = entries.get_mut(&key) {
            *used = Instant::now();
            return Ok(entry.clone());
        }
        if let Some(entry) = self
            .aliases
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&key)
            .and_then(Weak::upgrade)
        {
            return Ok(entry);
        }
        if entries.len() >= CAPACITY {
            let oldest = entries
                .iter()
                .filter(|(_, (_, entry))| Arc::strong_count(entry) == 1)
                .min_by_key(|(_, (used, _))| *used)
                .map(|(key, _)| *key);
            match oldest {
                Some(key) => {
                    entries.remove(&key);
                }
                None => return Err(AccountValidationError::Throttled),
            }
        }
        let id = NEXT_TEMPORARY_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_sub(1))
            .map_err(|_| AccountValidationError::Unknown)?;
        let entry = Arc::new(ValidationEntry {
            id,
            state: AsyncMutex::new(make()),
        });
        entries.insert(key, (Instant::now(), entry.clone()));
        // One periodic weak task per live registry; it never owns credentials.
        if !self.reaper_started.swap(true, Ordering::Relaxed) {
            let weak = Arc::downgrade(&self.entries);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    let Some(entries) = weak.upgrade() else {
                        break;
                    };
                    let mut entries = entries.lock().unwrap_or_else(|error| error.into_inner());
                    entries.retain(|_, (used, entry)| {
                        used.elapsed() < TTL || Arc::strong_count(entry) > 1
                    });
                }
            });
        }
        Ok(entry)
    }
    /// The freshly returned refresh token resolves to the same in-flight state.
    /// Weak, bounded aliases do not prevent expired token state being retired.
    pub fn alias(&self, key: [u8; 32], entry: &Arc<ValidationEntry<T>>) {
        let mut aliases = self
            .aliases
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        aliases.retain(|_, entry| entry.strong_count() > 0);
        if aliases.len() >= CAPACITY * 2
            && let Some(oldest) = aliases.keys().next().copied()
        {
            aliases.remove(&oldest);
        }
        aliases.insert(key, Arc::downgrade(entry));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn registry_bounds_idle_entries_and_keeps_active_duplicate_identity() {
        let registry = ValidationRegistry::new();
        let active = registry.entry([0; 32], || 7).unwrap();
        let duplicate = registry.entry([0; 32], || 8).unwrap();
        assert!(Arc::ptr_eq(&active, &duplicate));
        for index in 1..600u32 {
            let mut key = [0; 32];
            key[..4].copy_from_slice(&index.to_le_bytes());
            assert_ne!(registry.entry(key, || 9).unwrap().id, active.id);
        }
        let entries = registry.entries.lock().unwrap();
        assert_eq!(entries.len(), CAPACITY);
        assert!(entries.contains_key(&[0; 32]));
        assert!(active.id < 0);
    }
    #[tokio::test]
    async fn rotated_alias_shares_identity_but_does_not_retain_expired_tokens() {
        let registry = ValidationRegistry::new();
        let original = registry.entry([1; 32], || 7).unwrap();
        registry.alias([2; 32], &original);
        let rotated = registry.entry([2; 32], || 9).unwrap();
        assert!(Arc::ptr_eq(&original, &rotated));
        let old_id = original.id;
        drop(original);
        drop(rotated);
        registry
            .entries
            .lock()
            .unwrap()
            .get_mut(&[1; 32])
            .unwrap()
            .0 = Instant::now() - TTL;
        let fresh = registry.entry([2; 32], || 11).unwrap();
        assert_ne!(fresh.id, old_id);
        assert_eq!(*fresh.state.lock().await, 11);
    }
}
