//! Time, as the device's backend has it.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

#[derive(Debug, Default)]
struct HaltState {
    set: bool,
    next_id: u64,
    waiters: Vec<(u64, Waker)>,
}

/// Tells whoever waits or works on an action to stop. Once set it stays
/// set.
#[derive(Debug, Default)]
pub struct Halt {
    state: Mutex<HaltState>,
    changed: Condvar,
}

impl Halt {
    pub fn set(&self) {
        let waiters = {
            let mut state = lock(&self.state);
            state.set = true;
            std::mem::take(&mut state.waiters)
        };
        self.changed.notify_all();
        for (_, waker) in waiters {
            waker.wake();
        }
    }

    pub fn is_set(&self) -> bool {
        lock(&self.state).set
    }

    /// Waits until it is set, for `duration` at most.
    pub fn wait(&self, duration: Duration) {
        let _ = self
            .changed
            .wait_timeout_while(lock(&self.state), duration, |state| !state.set);
    }

    /// Completes once [`Self::set`] has been called, without polling.
    pub fn until_set(&self) -> impl Future<Output = ()> + '_ {
        HaltWait {
            halt: self,
            id: None,
        }
    }
}

struct HaltWait<'a> {
    halt: &'a Halt,
    id: Option<u64>,
}

impl Future for HaltWait<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut state = lock(&self.halt.state);
        if state.set {
            self.id = None;
            return Poll::Ready(());
        }
        if let Some(id) = self.id {
            if let Some((_, waker)) = state.waiters.iter_mut().find(|(wid, _)| *wid == id) {
                if !waker.will_wake(cx.waker()) {
                    *waker = cx.waker().clone();
                }
            } else {
                state.waiters.push((id, cx.waker().clone()));
            }
        } else {
            state.next_id += 1;
            let id = state.next_id;
            self.id = Some(id);
            state.waiters.push((id, cx.waker().clone()));
        }
        Poll::Pending
    }
}

impl Drop for HaltWait<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            lock(&self.halt.state).waiters.retain(|(wid, _)| *wid != id);
        }
    }
}

/// The run's clock. The journal, the videos and settling all use it.
pub trait Clock: Send + Sync {
    /// Nanoseconds since some fixed moment of this boot. Never goes back,
    /// and goes on while the machine sleeps.
    fn now_ns(&self) -> u64;

    /// Milliseconds since the Unix epoch.
    fn wall_ms(&self) -> u64;

    /// Waits for `duration`, or until `halt` is set.
    fn wait(&self, duration: Duration, halt: &Halt);
}

/// Locks `mutex`, whatever a thread that panicked with it left: the shim
/// keeps serving the device.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn halt_until_set_wakes_immediately_and_cleans_up_on_drop() {
        let halt = Arc::new(Halt::default());

        // Dropping an uncompleted waiter removes it from the waiter list.
        {
            let mut fut = std::pin::pin!(halt.until_set());
            let waker = std::task::Waker::noop();
            let mut cx = Context::from_waker(waker);
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            assert_eq!(lock(&halt.state).waiters.len(), 1);
        }
        assert_eq!(lock(&halt.state).waiters.len(), 0);

        // Setting halt wakes an awaiting future without polling.
        let trigger = halt.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            trigger.set();
        });
        futures_lite::future::block_on(halt.until_set());
        handle.join().unwrap();
        assert!(halt.is_set());
    }
}
