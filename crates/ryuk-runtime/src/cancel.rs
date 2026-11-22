//! Cancellation shared between a requester and the session's kernel wait.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Something that can unblock a session's kernel wait.
///
/// The point of the abstraction: [`CancellationToken`] knows how to *ask*
/// for cancellation without knowing that the kernel's answer is an
/// `eventfd` write. [`crate::engine::CancelSignal`] is the implementation
/// the engine hands it.
pub trait CancelWake: std::fmt::Debug + Send + Sync {
    /// Make a blocked wait return. Must not block, and must be safe to
    /// call from a thread that is not the waiter.
    fn wake(&self);
}

#[derive(Debug, Default)]
struct TokenState {
    flag: Arc<AtomicBool>,
    waker: Option<Box<dyn CancelWake>>,
}

/// Cancellation, shared between whoever requests it and the session's
/// kernel wait.
///
/// Requesting cancellation sets a flag *and* wakes the engine, so the
/// session notices within microseconds instead of at its next tick. The
/// flag alone is kept because it is what [`Self::is_cancelled`] reads
/// without touching any file descriptor — including on the degraded sleep
/// path, where no `eventfd` exists.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken(Arc<Mutex<TokenState>>);

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request cancellation and wake the session if it is waiting.
    ///
    /// Idempotent. The waker runs while the lock is held, which is safe
    /// because [`CancelWake::wake`] is a single non-blocking `eventfd`
    /// write: it cannot block, and it cannot re-enter this mutex.
    pub fn cancel(&self) {
        let state = self.lock();
        state.flag.store(true, Ordering::Release);
        if let Some(waker) = state.waker.as_deref() {
            waker.wake();
        }
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.lock().flag.load(Ordering::Acquire)
    }

    /// The raw flag, for the engine's degraded path and for tests.
    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.lock().flag)
    }

    /// Register the engine's wakeup, replacing any previous one.
    ///
    /// A token cancelled *before* the engine existed would otherwise leave
    /// the session blocked in `epoll_wait` until its next tick, so an
    /// already-set flag wakes the freshly attached waker immediately.
    pub(crate) fn attach(&self, waker: Box<dyn CancelWake>) {
        let mut state = self.lock();
        let cancelled = state.flag.load(Ordering::Acquire);
        state.waker = Some(waker);
        if cancelled && let Some(waker) = state.waker.as_deref() {
            waker.wake();
        }
    }

    /// Lock, tolerating poisoning: a panicked holder leaves a flag and a
    /// waker that are still safe to read, and one thread's panic must not
    /// turn into a stuck session.
    fn lock(&self) -> std::sync::MutexGuard<'_, TokenState> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}
