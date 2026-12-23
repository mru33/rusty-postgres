//! A bounded, reusable connection pool.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::{Client, ClientError, ClientOptions, TransactionStatus};

/// A snapshot of pool counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// Connections that exist, whether idle or checked out.
    pub open: usize,
    /// Connections waiting in the idle list.
    pub idle: usize,
    /// Connections currently checked out.
    pub in_use: usize,
    /// Callers blocked waiting for a connection.
    pub waiting: usize,
}

struct IdleConnection {
    client: Client,
    since: Instant,
}

struct PoolState {
    idle: Vec<IdleConnection>,
    in_use: usize,
    open: usize,
    waiting: usize,
    closed: bool,
    idle_timeout: Option<Duration>,
    health_check_after: Duration,
    acquire_timeout: Duration,
}

struct PoolInner {
    options: ClientOptions,
    max_size: usize,
    state: Mutex<PoolState>,
    available: Condvar,
}

impl Drop for PoolInner {
    fn drop(&mut self) {
        if let Ok(state) = self.state.get_mut() {
            state.closed = true;
            state.idle.clear();
        }
    }
}

impl PoolInner {
    fn lock(&self) -> std::sync::MutexGuard<'_, PoolState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn release_slot(&self) {
        let mut state = self.lock();
        state.in_use = state.in_use.saturating_sub(1);
        state.open = state.open.saturating_sub(1);
        drop(state);
        self.available.notify_one();
    }
}

/// A bounded pool of [`Client`] connections.
///
/// The pool is cheaply cloneable; every clone shares the same connections and
/// counters. Idle connections are discarded lazily when they exceed the idle
/// timeout. A stale idle connection is checked with `SELECT 1` before being
/// handed out.
#[derive(Clone)]
pub struct Pool {
    inner: Arc<PoolInner>,
}

impl fmt::Debug for Pool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pool")
            .field("max_size", &self.inner.max_size)
            .field("stats", &self.stats())
            .finish()
    }
}

impl Pool {
    /// Creates a pool for `options` holding at most `max_size` connections.
    ///
    /// A `max_size` of zero is treated as one. The default idle timeout is
    /// five minutes, the default health-check age is 30 seconds and the
    /// default checkout wait is 30 seconds.
    pub fn new(options: ClientOptions, max_size: usize) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                options,
                max_size: max_size.max(1),
                state: Mutex::new(PoolState {
                    idle: Vec::new(),
                    in_use: 0,
                    open: 0,
                    waiting: 0,
                    closed: false,
                    idle_timeout: Some(Duration::from_secs(300)),
                    health_check_after: Duration::from_secs(30),
                    acquire_timeout: Duration::from_secs(30),
                }),
                available: Condvar::new(),
            }),
        }
    }

    /// Sets the age after which an idle connection is discarded.
    pub fn set_idle_timeout(&self, timeout: Option<Duration>) {
        self.inner.lock().idle_timeout = timeout;
    }

    /// Sets the idle age after which a checkout runs `SELECT 1`.
    pub fn set_health_check_after(&self, age: Duration) {
        self.inner.lock().health_check_after = age;
    }

    /// Sets the wait applied by [`Pool::get`].
    pub fn set_acquire_timeout(&self, timeout: Duration) {
        self.inner.lock().acquire_timeout = timeout;
    }

    /// Checks out a connection, waiting up to the configured acquire timeout.
    pub fn get(&self) -> Result<PooledClient, ClientError> {
        let timeout = self.inner.lock().acquire_timeout;
        self.get_timeout(timeout)
    }

    /// Checks out a connection, waiting at most `timeout`.
    ///
    /// Returns [`ClientError::Timeout`] when no connection becomes available
    /// in time.
    pub fn get_timeout(&self, timeout: Duration) -> Result<PooledClient, ClientError> {
        let start = Instant::now();
        let deadline = start
            .checked_add(timeout)
            .unwrap_or_else(|| start + Duration::from_secs(86_400));
        let mut state = self.inner.lock();

        loop {
            if state.closed {
                return Err(ClientError::Protocol(
                    "connection pool is closed".to_owned(),
                ));
            }

            if let Some(idle) = state.idle.pop() {
                state.in_use += 1;
                let idle_timeout = state.idle_timeout;
                let health_check_after = state.health_check_after;
                let idle_age = idle.since.elapsed();
                drop(state);

                if idle_timeout.is_some_and(|timeout| idle_age >= timeout) {
                    self.inner.release_slot();
                    state = self.inner.lock();
                    continue;
                }

                let mut client = idle.client;
                if idle_age >= health_check_after
                    && client.simple_query("SELECT 1").is_err()
                    && client.reconnect().is_err()
                {
                    self.inner.release_slot();
                    state = self.inner.lock();
                    continue;
                }

                return Ok(PooledClient {
                    inner: Arc::clone(&self.inner),
                    client: Some(client),
                    broken: false,
                });
            }

            if state.open < self.inner.max_size {
                state.open += 1;
                state.in_use += 1;
                drop(state);
                match Client::connect(self.inner.options.clone()) {
                    Ok(client) => {
                        return Ok(PooledClient {
                            inner: Arc::clone(&self.inner),
                            client: Some(client),
                            broken: false,
                        });
                    }
                    Err(error) => {
                        self.inner.release_slot();
                        return Err(error);
                    }
                }
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(ClientError::Timeout);
            }
            state.waiting += 1;
            let (next, wait) = self
                .inner
                .available
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
            state.waiting = state.waiting.saturating_sub(1);
            if wait.timed_out() && state.idle.is_empty() && state.open >= self.inner.max_size {
                return Err(ClientError::Timeout);
            }
        }
    }

    /// A snapshot of the pool counters.
    pub fn stats(&self) -> PoolStats {
        let state = self.inner.lock();
        PoolStats {
            open: state.open,
            idle: state.idle.len(),
            in_use: state.in_use,
            waiting: state.waiting,
        }
    }

    /// Closes the pool, discarding idle connections and waking waiters.
    pub fn close(&self) {
        let mut state = self.inner.lock();
        if state.closed {
            return;
        }
        state.closed = true;
        let idle = std::mem::take(&mut state.idle);
        state.open = state.open.saturating_sub(idle.len());
        drop(state);
        drop(idle);
        self.inner.available.notify_all();
    }
}

/// A checked-out connection that returns to its pool when dropped.
///
/// Dropping the guard rolls back an open transaction before returning the
/// connection. A connection whose reset fails, or that was marked broken, is
/// discarded instead.
pub struct PooledClient {
    inner: Arc<PoolInner>,
    client: Option<Client>,
    broken: bool,
}

impl PooledClient {
    /// Marks the connection as unusable so it is discarded on drop.
    pub fn mark_broken(&mut self) {
        self.broken = true;
    }
}

impl Deref for PooledClient {
    type Target = Client;

    fn deref(&self) -> &Self::Target {
        self.client.as_ref().expect("pooled client is present")
    }
}

impl DerefMut for PooledClient {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.client.as_mut().expect("pooled client is present")
    }
}

impl Drop for PooledClient {
    fn drop(&mut self) {
        let Some(mut client) = self.client.take() else {
            return;
        };
        let closed = self.inner.lock().closed;
        let usable = if closed || self.broken {
            false
        } else {
            reset_client(&mut client).is_ok()
        };

        let mut state = self.inner.lock();
        state.in_use = state.in_use.saturating_sub(1);
        if usable && !state.closed {
            state.idle.push(IdleConnection {
                client,
                since: Instant::now(),
            });
        } else {
            state.open = state.open.saturating_sub(1);
        }
        drop(state);
        self.inner.available.notify_one();
    }
}

fn reset_client(client: &mut Client) -> Result<(), ClientError> {
    if client.transaction_status() != TransactionStatus::Idle {
        client.simple_query("ROLLBACK")?;
    }
    let _ = client.notices();
    let _ = client.notifications();
    Ok(())
}
