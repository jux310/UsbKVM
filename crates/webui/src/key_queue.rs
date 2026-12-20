//! The keyboard request queue: key events go to `/kvm/keyboard` in order, joined into
//! requests of at most [`MAX_EVENTS_PER_REQUEST`]. Independent of the DOM (the request and
//! the task spawner are passed in), so it is tested natively.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use futures_channel::oneshot;
use usbkvm_api::{KeyEvent, KeyboardEventRequest};

/// Events per request: about 12 kB of JSON, well under the server's 64 kB limit.
pub const MAX_EVENTS_PER_REQUEST: usize = 400;

pub type LocalFuture<T> = Pin<Box<dyn Future<Output = T>>>;
/// Sends one request; started when called, so requests leave in call order.
pub type Post = Box<dyn Fn(KeyboardEventRequest) -> LocalFuture<Result<(), String>>>;
pub type Spawn = Box<dyn Fn(LocalFuture<()>)>;

/// One call's events: settled when they are all sent, or when they are dropped.
struct Batch {
    events: Vec<KeyEvent>,
    sent: usize,
    done: Option<oneshot::Sender<Result<(), String>>>,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Batch>,
    sending: bool,
    idle: Vec<oneshot::Sender<()>>,
}

pub struct KeyQueue {
    state: RefCell<State>,
    post: Post,
    spawn: Spawn,
}

impl KeyQueue {
    pub fn new(post: Post, spawn: Spawn) -> Rc<Self> {
        Rc::new(Self { state: RefCell::default(), post, spawn })
    }

    /// Sends `events` after those of earlier calls. Resolves once they reached the server;
    /// fails when a request fails, which drops every queued event: typing on after a lost
    /// request would garble it, and a stuck queue would block every later batch and the reset.
    pub fn send(self: &Rc<Self>, events: Vec<KeyEvent>) -> impl Future<Output = Result<(), String>> + use<> {
        let (tx, rx) = oneshot::channel();
        let start = {
            let mut state = self.state.borrow_mut();
            if events.is_empty() {
                let _ = tx.send(Ok(()));
                false
            } else {
                state.queue.push_back(Batch { events, sent: 0, done: Some(tx) });
                !std::mem::replace(&mut state.sending, true)
            }
        };
        if start {
            // The first request starts now, with what is queued now; later calls wait for it.
            let first = self.next_request();
            let queue = self.clone();
            (self.spawn)(Box::pin(async move { queue.drain(first).await }));
        }
        async move { rx.await.unwrap_or_else(|_| Err("dropped".into())) }
    }

    /// Whole calls joined into one request, up to the limit: the request (started) and its size.
    fn next_request(&self) -> Option<(LocalFuture<Result<(), String>>, usize)> {
        let keys: Vec<Option<KeyEvent>> = {
            let state = self.state.borrow();
            let mut keys = Vec::new();
            for batch in &state.queue {
                let take = (batch.events.len() - batch.sent).min(MAX_EVENTS_PER_REQUEST - keys.len());
                keys.extend(batch.events[batch.sent..batch.sent + take].iter().copied().map(Some));
                if keys.len() >= MAX_EVENTS_PER_REQUEST {
                    break;
                }
            }
            keys
        };
        if keys.is_empty() {
            return None;
        }
        let count = keys.len();
        Some(((self.post)(KeyboardEventRequest { keys, reset: None }), count))
    }

    async fn drain(self: Rc<Self>, mut request: Option<(LocalFuture<Result<(), String>>, usize)>) {
        while let Some((sent, count)) = request.take() {
            if let Err(e) = sent.await {
                let dropped: Vec<Batch> = self.state.borrow_mut().queue.drain(..).collect();
                for mut batch in dropped {
                    if let Some(done) = batch.done.take() {
                        let _ = done.send(Err(e.clone()));
                    }
                }
                break;
            }
            let mut settled = Vec::new();
            {
                let mut state = self.state.borrow_mut();
                let mut left = count;
                while left > 0 {
                    let Some(batch) = state.queue.front_mut() else { break };
                    let n = left.min(batch.events.len() - batch.sent);
                    batch.sent += n;
                    left -= n;
                    if batch.sent == batch.events.len() {
                        settled.extend(state.queue.pop_front().and_then(|mut b| b.done.take()));
                    }
                }
            }
            for done in settled {
                let _ = done.send(Ok(()));
            }
            request = self.next_request();
        }
        let idle = {
            let mut state = self.state.borrow_mut();
            state.sending = false;
            std::mem::take(&mut state.idle)
        };
        for waiter in idle {
            let _ = waiter.send(());
        }
    }

    /// Releases every key on the host, after the events already queued.
    pub async fn reset(self: &Rc<Self>) -> Result<(), String> {
        loop {
            let wait = {
                let mut state = self.state.borrow_mut();
                if !state.sending {
                    break;
                }
                let (tx, rx) = oneshot::channel();
                state.idle.push(tx);
                rx
            };
            let _ = wait.await;
        }
        (self.post)(KeyboardEventRequest { keys: vec![Some(KeyEvent { scan_code: 1, is_down: false, delay: None })], reset: Some(true) }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::{LocalPool, LocalSpawner};
    use futures::task::LocalSpawnExt;
    use std::cell::Cell;
    use std::task::Poll;

    /// Requests seen: (scan codes, reset). `fail` makes the next requests fail.
    #[derive(Default)]
    struct Server {
        posted: RefCell<Vec<(Vec<u8>, bool)>>,
        fail: Cell<u32>,
    }

    /// A future that is pending once, like a network request.
    fn later<T: 'static>(value: T) -> LocalFuture<T> {
        let mut value = Some(value);
        let mut polled = false;
        Box::pin(std::future::poll_fn(move |cx| {
            if polled {
                Poll::Ready(value.take().unwrap())
            } else {
                polled = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }))
    }

    fn queue(server: &Rc<Server>, spawner: LocalSpawner) -> Rc<KeyQueue> {
        let server = server.clone();
        KeyQueue::new(
            Box::new(move |request| {
                let codes = request.keys.iter().map(|k| k.unwrap().scan_code).collect();
                server.posted.borrow_mut().push((codes, request.reset == Some(true)));
                let fail = server.fail.get();
                if fail > 0 {
                    server.fail.set(fail - 1);
                    later(Err("network error".to_string()))
                } else {
                    later(Ok(()))
                }
            }),
            Box::new(move |task| spawner.spawn_local(task).unwrap()),
        )
    }

    fn key(scan_code: u8) -> KeyEvent {
        KeyEvent { scan_code, is_down: true, delay: None }
    }

    #[test]
    fn a_failed_request_does_not_block_later_typing_or_the_reset() {
        let mut pool = LocalPool::new();
        let server = Rc::new(Server::default());
        let q = queue(&server, pool.spawner());
        server.fail.set(1);
        let first = q.send(vec![key(4)]);
        // Queued behind the failing request: dropped with it, and its caller is told.
        let second = q.send(vec![key(5)]);
        assert!(pool.run_until(first).is_err());
        assert!(pool.run_until(second).is_err());
        assert_eq!(server.posted.borrow().len(), 1);
        pool.run_until(q.send(vec![key(6)])).unwrap();
        assert_eq!(server.posted.borrow().last().unwrap().0, [6]);
        pool.run_until(q.reset()).unwrap();
        assert!(server.posted.borrow().last().unwrap().1);
    }

    #[test]
    fn calls_queued_during_a_request_go_together_and_settle_in_order() {
        let mut pool = LocalPool::new();
        let server = Rc::new(Server::default());
        let q = queue(&server, pool.spawner());
        let order = Rc::new(RefCell::new(Vec::new()));
        let mut all = Vec::new();
        for (name, events) in [("first", vec![key(4)]), ("second", vec![key(5), key(6)]), ("third", vec![key(7)])] {
            let sent = q.send(events);
            let order = order.clone();
            all.push(async move {
                sent.await.unwrap();
                order.borrow_mut().push(name);
            });
        }
        for f in all {
            pool.run_until(f);
        }
        let posted: Vec<_> = server.posted.borrow().iter().map(|p| p.0.clone()).collect();
        assert_eq!(posted, [vec![4], vec![5, 6, 7]]);
        assert_eq!(*order.borrow(), ["first", "second", "third"]);
    }

    #[test]
    fn a_call_split_across_requests_settles_after_its_last_part() {
        let mut pool = LocalPool::new();
        let server = Rc::new(Server::default());
        let q = queue(&server, pool.spawner());
        let long = q.send(vec![key(4); 500]);
        let after = q.send(vec![key(5)]);
        pool.run_until(after).unwrap();
        pool.run_until(long).unwrap();
        let sizes: Vec<_> = server.posted.borrow().iter().map(|p| p.0.len()).collect();
        assert_eq!(sizes, [400, 101]);
    }

    #[test]
    fn long_text_goes_in_requests_of_at_most_400_events() {
        let mut pool = LocalPool::new();
        let server = Rc::new(Server::default());
        let q = queue(&server, pool.spawner());
        pool.run_until(q.send((0..1000).map(|i| key(4 + (i % 20) as u8)).collect())).unwrap();
        let sizes: Vec<_> = server.posted.borrow().iter().map(|p| p.0.len()).collect();
        assert_eq!(sizes, [400, 400, 200]);
    }
}
