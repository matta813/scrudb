//! Connection management, limits, idle tracking, and query cancellation registry.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use scrudb_common::{DbError, Result};

use crate::auth::constant_time_eq;

/// Per-connection token used by PostgreSQL `CancelRequest` messages.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct CancelToken {
    /// Backend process / connection identifier.
    pub pid: u32,
    /// Secret cancellation key associated with `pid`.
    pub secret_key: u32,
}

impl CancelToken {
    /// Creates a new [`CancelToken`].
    pub const fn new(pid: u32, secret_key: u32) -> Self {
        Self { pid, secret_key }
    }

    /// Returns `true` if `pid` and `secret_key` match this token in constant time.
    pub fn matches(&self, pid: u32, secret_key: u32) -> bool {
        self.pid == pid
            && constant_time_eq(&self.secret_key.to_be_bytes(), &secret_key.to_be_bytes())
    }
}

type CancelEntryMap = HashMap<u32, (u32, Arc<AtomicBool>)>;

/// Thread-safe registry mapping active connection PIDs to cancellation flags.
#[derive(Clone, Debug, Default)]
pub struct CancellationRegistry {
    entries: Arc<Mutex<CancelEntryMap>>,
}

impl CancellationRegistry {
    /// Creates an empty cancellation registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a [`CancelToken`] and returns its cooperative cancellation flag.
    pub fn register(&self, token: CancelToken) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        let mut map = self.entries.lock().expect("cancel registry poisoned");
        map.insert(token.pid, (token.secret_key, Arc::clone(&flag)));
        flag
    }

    /// Signals cancellation if `pid` exists and `secret_key` matches.
    pub fn cancel(&self, pid: u32, secret_key: u32) -> bool {
        let map = self.entries.lock().expect("cancel registry poisoned");
        if let Some((expected, flag)) = map.get(&pid)
            && constant_time_eq(&expected.to_be_bytes(), &secret_key.to_be_bytes())
        {
            flag.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }

    /// Removes the registration for `pid`.
    pub fn unregister(&self, pid: u32) {
        let mut map = self.entries.lock().expect("cancel registry poisoned");
        map.remove(&pid);
    }

    /// Checks whether cancellation has been requested for `pid`.
    pub fn is_canceled(&self, pid: u32) -> bool {
        let map = self.entries.lock().expect("cancel registry poisoned");
        map.get(&pid)
            .is_some_and(|(_, flag)| flag.load(Ordering::SeqCst))
    }

    /// Returns `Err(DbError::query_canceled(...))` (`57014`) if `flag` is set.
    pub fn check_not_canceled(flag: &AtomicBool) -> Result<()> {
        if flag.load(Ordering::SeqCst) {
            Err(DbError::query_canceled(
                "canceling statement due to user request",
            ))
        } else {
            Ok(())
        }
    }
}

/// Metadata tracked for an active client connection.
#[derive(Clone, Debug)]
pub struct ConnectionInfo {
    /// Unique monotonic connection identifier.
    pub id: u64,
    /// Authenticated username.
    pub user: String,
    /// Target database name.
    pub database: String,
    /// Client address string.
    pub client_addr: String,
    /// Associated cancellation token.
    pub cancel_token: CancelToken,
    /// Timestamp when the connection was established.
    pub connected_at: Instant,
    /// Timestamp of the last recorded activity.
    pub last_activity: Instant,
}

#[derive(Debug)]
struct ManagerInner {
    max_connections: usize,
    next_id: AtomicU64,
    next_pid: AtomicU32,
    active: Mutex<HashMap<u64, ConnectionInfo>>,
    cancel_registry: CancellationRegistry,
}

/// Tracks active connections, enforces `max_connections`, monitors idle sessions,
/// and integrates with [`CancellationRegistry`].
#[derive(Clone, Debug)]
pub struct ConnectionManager {
    inner: Arc<ManagerInner>,
}

impl ConnectionManager {
    /// Creates a new [`ConnectionManager`] enforcing the given `max_connections` limit.
    pub fn new(max_connections: usize) -> Self {
        Self {
            inner: Arc::new(ManagerInner {
                max_connections,
                next_id: AtomicU64::new(1),
                next_pid: AtomicU32::new(1000),
                active: Mutex::new(HashMap::new()),
                cancel_registry: CancellationRegistry::new(),
            }),
        }
    }

    /// Acquires a new connection slot, returning `SqlState::TOO_MANY_CONNECTIONS` when full.
    ///
    /// Dropping the returned [`ConnectionHandle`] automatically releases the slot
    /// and unregisters its cancellation token.
    pub fn acquire(
        &self,
        user: impl Into<String>,
        database: impl Into<String>,
        client_addr: impl Into<String>,
    ) -> Result<ConnectionHandle> {
        let mut active = self
            .inner
            .active
            .lock()
            .expect("connection manager poisoned");
        if active.len() >= self.inner.max_connections {
            return Err(DbError::too_many_connections(format!(
                "sorry, too many clients already (max_connections={})",
                self.inner.max_connections
            )));
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let pid = self.inner.next_pid.fetch_add(1, Ordering::Relaxed);
        // Deterministic non-zero secret derived from pid/id using SplitMix-style mixing.
        let secret_key = mix_secret(id, pid);
        let cancel_token = CancelToken::new(pid, secret_key);
        let cancel_flag = self.inner.cancel_registry.register(cancel_token);
        let now = Instant::now();
        active.insert(
            id,
            ConnectionInfo {
                id,
                user: user.into(),
                database: database.into(),
                client_addr: client_addr.into(),
                cancel_token,
                connected_at: now,
                last_activity: now,
            },
        );
        Ok(ConnectionHandle {
            id,
            cancel_token,
            cancel_flag,
            inner: Arc::clone(&self.inner),
        })
    }

    /// Records activity for `conn_id`.
    pub fn touch(&self, conn_id: u64) {
        let mut active = self
            .inner
            .active
            .lock()
            .expect("connection manager poisoned");
        if let Some(info) = active.get_mut(&conn_id) {
            info.last_activity = Instant::now();
        }
    }

    /// Returns IDs of connections idle for at least `max_idle`.
    pub fn idle_connections(&self, max_idle: Duration) -> Vec<u64> {
        let now = Instant::now();
        let active = self
            .inner
            .active
            .lock()
            .expect("connection manager poisoned");
        active
            .values()
            .filter(|info| now.duration_since(info.last_activity) >= max_idle)
            .map(|info| info.id)
            .collect()
    }

    /// Removes and unregisters all connections idle for at least `max_idle`, returning their IDs.
    pub fn evict_idle(&self, max_idle: Duration) -> Vec<u64> {
        let now = Instant::now();
        let mut active = self
            .inner
            .active
            .lock()
            .expect("connection manager poisoned");
        let evicted: Vec<(u64, u32)> = active
            .values()
            .filter(|info| now.duration_since(info.last_activity) >= max_idle)
            .map(|info| (info.id, info.cancel_token.pid))
            .collect();
        for &(id, pid) in &evicted {
            active.remove(&id);
            self.inner.cancel_registry.unregister(pid);
        }
        evicted.into_iter().map(|(id, _)| id).collect()
    }

    /// Returns the current number of active connections.
    pub fn active_count(&self) -> usize {
        self.inner
            .active
            .lock()
            .expect("connection manager poisoned")
            .len()
    }

    /// Returns the configured maximum number of connections.
    pub fn max_connections(&self) -> usize {
        self.inner.max_connections
    }

    /// Returns a reference to the shared [`CancellationRegistry`].
    pub fn cancel_registry(&self) -> &CancellationRegistry {
        &self.inner.cancel_registry
    }

    /// Explicitly releases a connection by ID.
    pub fn release(&self, conn_id: u64) {
        let mut active = self
            .inner
            .active
            .lock()
            .expect("connection manager poisoned");
        if let Some(info) = active.remove(&conn_id) {
            self.inner.cancel_registry.unregister(info.cancel_token.pid);
        }
    }
}

/// RAII handle representing an active connection slot inside a [`ConnectionManager`].
#[derive(Debug)]
pub struct ConnectionHandle {
    id: u64,
    cancel_token: CancelToken,
    cancel_flag: Arc<AtomicBool>,
    inner: Arc<ManagerInner>,
}

impl ConnectionHandle {
    /// Returns the connection ID.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Returns the connection's cancellation token.
    pub fn cancel_token(&self) -> CancelToken {
        self.cancel_token
    }

    /// Returns the cooperative cancellation flag for this connection.
    pub fn cancel_flag(&self) -> &Arc<AtomicBool> {
        &self.cancel_flag
    }

    /// Checks whether this connection's active query has been canceled.
    pub fn check_not_canceled(&self) -> Result<()> {
        CancellationRegistry::check_not_canceled(&self.cancel_flag)
    }
}

impl Drop for ConnectionHandle {
    fn drop(&mut self) {
        let mut active = self
            .inner
            .active
            .lock()
            .expect("connection manager poisoned");
        active.remove(&self.id);
        self.inner.cancel_registry.unregister(self.cancel_token.pid);
    }
}

fn mix_secret(id: u64, pid: u32) -> u32 {
    let mut z = id
        .wrapping_add((pid as u64) << 32)
        .wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    let out = ((z ^ (z >> 31)) & 0xffff_ffff) as u32;
    if out == 0 { 1 } else { out }
}
