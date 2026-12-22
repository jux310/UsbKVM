//! Small synchronisation helpers: an auto-reset signal for worker threads, a counter
//! that blocking and async waiters can watch, and a minimal `block_on`.

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

/// Locks, ignoring poisoning (the daemon is built with panic = abort).
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn wait<'a, T>(cv: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    cv.wait(guard).unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn wait_timeout<'a, T>(cv: &Condvar, guard: MutexGuard<'a, T>, timeout: Duration) -> MutexGuard<'a, T> {
    cv.wait_timeout(guard, timeout).unwrap_or_else(|e| e.into_inner()).0
}

/// Auto-reset signal for one waiting thread; a `set` with no waiter is remembered.
#[derive(Default)]
pub(crate) struct Signal {
    set: Mutex<bool>,
    cv: Condvar,
}

impl Signal {
    pub fn set(&self) {
        *lock(&self.set) = true;
        self.cv.notify_one();
    }

    pub fn wait(&self) {
        let mut set = lock(&self.set);
        while !*set {
            set = wait(&self.cv, set);
        }
        *set = false;
    }

    /// Returns whether the signal was set (false on timeout).
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut set = lock(&self.set);
        while !*set {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            set = wait_timeout(&self.cv, set, deadline - now);
        }
        *set = false;
        true
    }
}

/// A counter that threads and futures can wait on.
#[derive(Default)]
pub(crate) struct Notifier {
    state: Mutex<NotifierState>,
    cv: Condvar,
}

#[derive(Default)]
struct NotifierState {
    value: u64,
    // The pending async waiters, by key ([`Notifier::poll`]).
    wakers: Vec<(u64, Waker)>,
    next_key: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Until {
    /// The value differs from this one.
    Changed(u64),
    /// The value is at least this one.
    AtLeast(u64),
}

impl Until {
    fn reached(self, value: u64) -> bool {
        match self {
            Until::Changed(v) => value != v,
            Until::AtLeast(v) => value >= v,
        }
    }
}

impl Notifier {
    pub fn value(&self) -> u64 {
        lock(&self.state).value
    }

    /// Adds one to the value and wakes every waiter.
    pub fn increment(&self) {
        self.update(|v| v + 1);
    }

    /// Raises the value to at least `value` and wakes every waiter.
    pub fn raise_to(&self, value: u64) {
        self.update(|v| v.max(value));
    }

    fn update(&self, f: impl FnOnce(u64) -> u64) {
        let wakers = {
            let mut state = lock(&self.state);
            state.value = f(state.value);
            std::mem::take(&mut state.wakers)
        };
        self.cv.notify_all();
        for (_, waker) in wakers {
            waker.wake();
        }
    }

    /// Blocks until the condition holds or the timeout expires; returns whether it holds.
    pub fn wait(&self, until: Until, timeout: Option<Duration>) -> bool {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut state = lock(&self.state);
        loop {
            if until.reached(state.value) {
                return true;
            }
            match deadline {
                None => state = wait(&self.cv, state),
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    state = wait_timeout(&self.cv, state, deadline - now);
                }
            }
        }
    }

    /// Polls for the condition. `key` identifies the waiter (`None` before its first
    /// poll); it must call [`forget`](Self::forget) with it when dropped, or its waker
    /// stays registered until the next update.
    pub fn poll(&self, until: Until, key: &mut Option<u64>, cx: &mut Context<'_>) -> Poll<()> {
        let mut state = lock(&self.state);
        if until.reached(state.value) {
            return Poll::Ready(());
        }
        let k = *key.get_or_insert_with(|| {
            state.next_key += 1;
            state.next_key
        });
        match state.wakers.iter_mut().find(|(id, _)| *id == k) {
            Some((_, waker)) => waker.clone_from(cx.waker()),
            None => state.wakers.push((k, cx.waker().clone())),
        }
        Poll::Pending
    }

    /// Removes the waker a dropped waiter registered with [`poll`](Self::poll).
    pub fn forget(&self, key: Option<u64>) {
        if let Some(key) = key {
            lock(&self.state).wakers.retain(|(id, _)| *id != key);
        }
    }

    #[cfg(test)]
    pub(crate) fn wakers(&self) -> usize {
        lock(&self.state).wakers.len()
    }
}

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs a future on the current thread until it completes or the timeout expires
/// (for callers without an async runtime: tests, tools, blocking threads).
pub fn block_on_timeout<F: Future>(future: F, timeout: Option<Duration>) -> Option<F::Output> {
    let deadline = timeout.map(|t| Instant::now() + t);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return Some(output);
        }
        match deadline {
            None => thread::park(),
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return None;
                }
                thread::park_timeout(deadline - now);
            }
        }
    }
}

/// Runs a future on the current thread until it completes.
pub fn block_on<F: Future>(future: F) -> F::Output {
    match block_on_timeout(future, None) {
        Some(output) => output,
        None => unreachable!("no timeout"),
    }
}

/// A waker that remembers being woken.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Woken(std::sync::atomic::AtomicBool);

#[cfg(test)]
impl Woken {
    /// Whether it was woken since the last call.
    pub(crate) fn take(&self) -> bool {
        self.0.swap(false, std::sync::atomic::Ordering::AcqRel)
    }
}

#[cfg(test)]
impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}
