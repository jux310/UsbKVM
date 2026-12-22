//! Keyboard and mouse input on its way to the server: events leave in order, joined into
//! requests of at most [`MAX_EVENTS_PER_REQUEST`], and the queue knows what the host may be
//! holding, to release it when a request fails or the page goes. Independent of the DOM (the
//! request, the task spawner and the timer are passed in), so it is tested natively.

use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use futures_channel::oneshot;

/// Events per request: about 12 kB of JSON, well under the server's 64 kB limit.
pub const MAX_EVENTS_PER_REQUEST: usize = 400;
/// Wait between the attempts to release what a failed request may have left held.
const RELEASE_RETRY_MS: i32 = 1000;

pub type LocalFuture<T> = Pin<Box<dyn Future<Output = T>>>;

/// A key or mouse event.
pub trait Input: Clone + 'static {
    /// The keys or buttons it presses (`true`) or releases.
    fn changes(&self) -> Vec<(u8, bool)>;
    /// The events releasing `codes`, which are some or all of what is `held`.
    fn release(codes: &BTreeSet<u8>, held: &BTreeSet<u8>) -> Vec<Self>;
}

/// Sends one request; `true` for one that must outlive the page.
pub type Post<E> = Box<dyn Fn(Vec<E>, bool) -> LocalFuture<Result<(), String>>>;
/// Adds an event to the last one still queued when nothing is lost by it (`true` while a key or
/// button is pressed); false: it is queued on its own.
pub type Merge<E> = Box<dyn Fn(&mut E, &E, bool) -> bool>;

pub struct Hooks<E> {
    pub post: Post<E>,
    pub merge: Merge<E>,
    pub spawn: Box<dyn Fn(LocalFuture<()>)>,
    pub sleep: Box<dyn Fn(i32) -> LocalFuture<()>>,
    /// Runs after [`InputQueue::held`] may have changed because of a request.
    pub changed: Box<dyn Fn()>,
}

struct State<E> {
    /// Events of no request yet.
    pending: VecDeque<E>,
    /// Events that left `pending` in requests, ever.
    taken: u64,
    /// Calls to settle once `taken` reaches their last event and its request ends.
    waiters: VecDeque<(u64, oneshot::Sender<Result<(), String>>)>,
    /// What to wait for once `taken` reaches a position, before the events after it leave.
    waits: VecDeque<(u64, LocalFuture<()>)>,
    sending: bool,
    releasing: bool,
    /// Pressed as of the last event queued: what the user holds.
    wanted: BTreeSet<u8>,
    /// What the host may hold: pressed by an event, with no acknowledged release since.
    on_host: BTreeSet<u8>,
}

impl<E: Input> State<E> {
    /// The host got `events`.
    fn acknowledge(&mut self, events: &[E]) {
        for (code, is_down) in events.iter().flat_map(Input::changes) {
            if is_down {
                self.on_host.insert(code);
            } else {
                self.on_host.remove(&code);
            }
        }
    }

    /// The position of the last event queued, on the scale of `taken`.
    fn end(&self) -> u64 {
        self.taken + self.pending.len() as u64
    }

    fn held(&self) -> BTreeSet<u8> {
        self.wanted.union(&self.on_host).copied().collect()
    }
}

pub struct InputQueue<E> {
    state: RefCell<State<E>>,
    hooks: Hooks<E>,
}

/// The keys or buttons that `events` press.
fn presses<'a, E: Input>(events: impl IntoIterator<Item = &'a E>) -> impl Iterator<Item = u8> {
    events.into_iter().flat_map(Input::changes).filter(|(_, is_down)| *is_down).map(|(code, _)| code)
}

/// A request on its way and its events.
type Request<E> = (LocalFuture<Result<(), String>>, Vec<E>);

impl<E: Input> InputQueue<E> {
    pub fn new(hooks: Hooks<E>) -> Rc<Self> {
        let state = State {
            pending: VecDeque::new(),
            taken: 0,
            waiters: VecDeque::new(),
            waits: VecDeque::new(),
            sending: false,
            releasing: false,
            wanted: BTreeSet::new(),
            on_host: BTreeSet::new(),
        };
        Rc::new(Self { state: RefCell::new(state), hooks })
    }

    /// The keys or buttons the user holds or the host may hold.
    pub fn held(&self) -> BTreeSet<u8> {
        self.state.borrow().held()
    }

    /// The keys or buttons the user holds.
    pub fn pressed(&self) -> BTreeSet<u8> {
        self.state.borrow().wanted.clone()
    }

    /// Sends `events` after those of earlier calls. Resolves once they reached the server;
    /// fails when a request fails, which drops every queued event (typing on after a lost
    /// request would garble it) and starts releasing what the user does not hold.
    pub fn send(self: &Rc<Self>, events: Vec<E>) -> impl Future<Output = Result<(), String>> + use<E> {
        let (tx, rx) = oneshot::channel();
        let start = {
            let mut state = self.state.borrow_mut();
            let state = &mut *state;
            for event in events {
                let pressed = !state.wanted.is_empty();
                for (code, is_down) in event.changes() {
                    if is_down {
                        state.wanted.insert(code);
                        state.on_host.insert(code);
                    } else {
                        state.wanted.remove(&code);
                    }
                }
                let waits = state.waits.back().is_some_and(|(position, _)| *position == state.end());
                if waits || !state.pending.back_mut().is_some_and(|last| (self.hooks.merge)(last, &event, pressed)) {
                    state.pending.push_back(event);
                }
            }
            if state.pending.is_empty() && !state.sending {
                let _ = tx.send(Ok(()));
                false
            } else {
                state.waiters.push_back((state.end(), tx));
                !std::mem::replace(&mut state.sending, true)
            }
        };
        if start {
            // The first request starts now, with what is queued now; later calls wait for it.
            let first = self.next_request();
            let queue = self.clone();
            (self.hooks.spawn)(Box::pin(async move { queue.drain(first).await }));
        }
        async move { rx.await.unwrap_or_else(|_| Err("dropped".into())) }
    }

    /// Makes what is queued here from now on wait for what `other` has queued so far. Each queue
    /// can wait for the other: a wait is always for earlier events, so one of them goes on.
    pub fn wait_for<T: Input>(&self, other: &Rc<InputQueue<T>>) {
        let earlier = other.send(Vec::new());
        let mut state = self.state.borrow_mut();
        let position = state.end();
        state.waits.push_back((position, Box::pin(async move { drop(earlier.await) })));
    }

    /// The wait that holds back the queued events, if one does.
    fn due_wait(&self) -> Option<LocalFuture<()>> {
        let mut state = self.state.borrow_mut();
        let due = !state.pending.is_empty() && state.waits.front().is_some_and(|(position, _)| *position == state.taken);
        due.then(|| state.waits.pop_front()).flatten().map(|(_, wait)| wait)
    }

    fn next_request(&self) -> Option<Request<E>> {
        let events: Vec<E> = {
            let mut state = self.state.borrow_mut();
            let free = state.waits.front().map_or(usize::MAX, |(position, _)| (position - state.taken) as usize);
            let count = state.pending.len().min(MAX_EVENTS_PER_REQUEST).min(free);
            state.taken += count as u64;
            let events: Vec<E> = state.pending.drain(..count).collect();
            // The release acknowledged last may be of a key that this request presses again.
            state.on_host.extend(presses(&events));
            events
        };
        (!events.is_empty()).then(|| ((self.hooks.post)(events.clone(), false), events))
    }

    async fn drain(self: Rc<Self>, mut request: Option<Request<E>>) {
        let mut failed = false;
        loop {
            let Some((sent, events)) = request.take() else {
                let wait = self.due_wait();
                let waited = wait.is_some();
                if let Some(wait) = wait {
                    wait.await;
                }
                request = self.next_request();
                if request.is_none() && !waited {
                    break;
                }
                continue;
            };
            let result = sent.await;
            let settled: Vec<_> = {
                let mut state = self.state.borrow_mut();
                let state = &mut *state;
                if result.is_ok() {
                    state.acknowledge(&events);
                    let count = state.waiters.iter().take_while(|(end, _)| *end <= state.taken).count();
                    state.waiters.drain(..count).collect()
                } else {
                    // It may have reached the host all the same: what it pressed counts as held.
                    let dropped = std::mem::take(&mut state.pending);
                    state.waits.clear();
                    state.on_host.extend(presses(events.iter().chain(&dropped)));
                    state.waiters.drain(..).collect()
                }
            };
            failed = result.is_err();
            (self.hooks.changed)();
            for (_, done) in settled {
                let _ = done.send(result.clone());
            }
            request = self.next_request();
        }
        // Nothing is queued, but someone may have come to wait after `forget`.
        let settled = {
            let mut state = self.state.borrow_mut();
            state.sending = false;
            std::mem::take(&mut state.waiters)
        };
        for (_, done) in settled {
            let _ = done.send(Ok(()));
        }
        if failed {
            self.release_strays();
        }
    }

    /// Releases what the host may hold and the user does not, trying until the server takes
    /// it. What the user holds, or presses again meanwhile, stays down.
    fn release_strays(self: &Rc<Self>) {
        if std::mem::replace(&mut self.state.borrow_mut().releasing, true) {
            return;
        }
        let queue = self.clone();
        (self.hooks.spawn)(Box::pin(async move {
            loop {
                let events = {
                    let mut state = queue.state.borrow_mut();
                    let strays: BTreeSet<u8> = state.on_host.difference(&state.wanted).copied().collect();
                    if strays.is_empty() {
                        state.releasing = false;
                        return;
                    }
                    E::release(&strays, &state.held())
                };
                if queue.send(events).await.is_err() {
                    (queue.hooks.sleep)(RELEASE_RETRY_MS).await;
                }
            }
        }));
    }

    /// Releases everything held, after the events already queued. With nothing held there is
    /// nothing to wait for, not even a request that hangs.
    pub fn release_all(self: &Rc<Self>) -> impl Future<Output = Result<(), String>> + use<E> {
        let held = self.held();
        let sent = (!held.is_empty()).then(|| self.send(E::release(&held, &held)));
        async move {
            match sent {
                Some(sent) => sent.await,
                None => Ok(()),
            }
        }
    }

    /// Releases everything held as the page goes: at once, in a request that outlives it.
    pub fn release_on_exit(self: &Rc<Self>) {
        let held = self.held();
        if held.is_empty() {
            return;
        }
        self.state.borrow_mut().wanted.clear();
        let events = E::release(&held, &held);
        let sent = (self.hooks.post)(events.clone(), true);
        let queue = self.clone();
        // This runs on only when the browser keeps the page and shows it again.
        (self.hooks.spawn)(Box::pin(async move {
            if sent.await.is_ok() {
                queue.state.borrow_mut().acknowledge(&events);
                (queue.hooks.changed)();
            } else {
                queue.release_strays();
            }
        }));
    }

    /// Drops what is queued and held: the host got a new device, which holds nothing.
    pub fn forget(&self) {
        let waiters = {
            let mut state = self.state.borrow_mut();
            state.pending.clear();
            state.waits.clear();
            state.wanted.clear();
            state.on_host.clear();
            std::mem::take(&mut state.waiters)
        };
        for (_, done) in waiters {
            let _ = done.send(Ok(()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pointer::merge_moves;
    use futures::FutureExt;
    use futures::executor::{LocalPool, LocalSpawner};
    use futures::task::LocalSpawnExt;
    use std::cell::Cell;
    use std::fmt::Debug;
    use std::task::Poll;
    use usbkvm_api::{KeyEvent, PointerEventItem, PointerType};

    /// Requests seen, and whether each was marked to outlive the page. `fail` makes the next
    /// requests fail.
    struct Server<E> {
        posted: RefCell<Vec<(Vec<E>, bool)>>,
        fail: Cell<u32>,
        slept: Cell<u32>,
    }

    impl<E: Clone> Server<E> {
        fn requests(&self) -> Vec<Vec<E>> {
            self.posted.borrow().iter().map(|p| p.0.clone()).collect()
        }

        fn last(&self) -> Vec<E> {
            self.requests().pop().unwrap()
        }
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

    fn queue<E: Input + Debug>(pool: &LocalPool, merge: impl Fn(&mut E, &E, bool) -> bool + 'static) -> (Rc<InputQueue<E>>, Rc<Server<E>>) {
        let server = Rc::new(Server { posted: RefCell::default(), fail: Cell::new(0), slept: Cell::new(0) });
        let spawner: LocalSpawner = pool.spawner();
        let (posts, sleeps) = (server.clone(), server.clone());
        let queue = InputQueue::new(Hooks {
            post: Box::new(move |events, outlives_page| {
                posts.posted.borrow_mut().push((events, outlives_page));
                let fail = posts.fail.get();
                posts.fail.set(fail.saturating_sub(1));
                later(if fail > 0 { Err("network error".to_string()) } else { Ok(()) })
            }),
            spawn: Box::new(move |task| spawner.spawn_local(task).unwrap()),
            sleep: Box::new(move |_| {
                sleeps.slept.set(sleeps.slept.get() + 1);
                later(())
            }),
            merge: Box::new(merge),
            changed: Box::new(|| {}),
        });
        (queue, server)
    }

    fn keyboard(pool: &LocalPool) -> (Rc<InputQueue<KeyEvent>>, Rc<Server<KeyEvent>>) {
        queue(pool, |_, _, _| false)
    }

    fn mouse(pool: &LocalPool) -> (Rc<InputQueue<PointerEventItem>>, Rc<Server<PointerEventItem>>) {
        queue(pool, |last, next, pressed| merge_moves(PointerType::AbsoluteMouse, last, next, pressed))
    }

    fn down(scan_code: u8) -> KeyEvent {
        KeyEvent { scan_code, is_down: true, delay: None }
    }

    fn up(scan_code: u8) -> KeyEvent {
        KeyEvent { scan_code, is_down: false, delay: None }
    }

    fn at(x: i16, y: i16) -> PointerEventItem {
        PointerEventItem { x: Some(x), y: Some(y), ..Default::default() }
    }

    fn left(is_down: bool) -> PointerEventItem {
        PointerEventItem { left: Some(is_down), ..Default::default() }
    }

    #[test]
    fn a_failed_request_does_not_block_later_typing() {
        let mut pool = LocalPool::new();
        let (q, server) = keyboard(&pool);
        server.fail.set(1);
        let first = q.send(vec![down(4)]);
        // Queued behind the failing request: dropped with it, and its caller is told.
        let second = q.send(vec![down(5)]);
        assert!(pool.run_until(first).is_err());
        assert!(pool.run_until(second).is_err());
        assert_eq!(server.requests(), [[down(4)]]);
        pool.run_until(q.send(vec![down(6)])).unwrap();
        assert_eq!(server.last(), [down(6)]);
    }

    #[test]
    fn calls_queued_during_a_request_go_together_and_settle_in_order() {
        let mut pool = LocalPool::new();
        let (q, server) = keyboard(&pool);
        let order = Rc::new(RefCell::new(Vec::new()));
        let mut all = Vec::new();
        for (name, events) in [("first", vec![down(4)]), ("second", vec![down(5), down(6)]), ("third", vec![down(7)])] {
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
        assert_eq!(server.requests(), [vec![down(4)], vec![down(5), down(6), down(7)]]);
        assert_eq!(*order.borrow(), ["first", "second", "third"]);
    }

    #[test]
    fn long_text_goes_in_requests_of_at_most_400_events() {
        let mut pool = LocalPool::new();
        let (q, server) = keyboard(&pool);
        let long = q.send(vec![down(4); 1000]);
        let after = q.send(vec![down(5)]);
        pool.run_until(after).unwrap();
        pool.run_until(long).unwrap();
        let sizes: Vec<_> = server.requests().iter().map(Vec::len).collect();
        assert_eq!(sizes, [400, 400, 201]);
    }

    #[test]
    fn a_lost_release_is_sent_again_until_the_server_takes_it() {
        let mut pool = LocalPool::new();
        let (q, server) = keyboard(&pool);
        pool.run_until(q.send(vec![down(4)])).unwrap();
        server.fail.set(3);
        assert!(pool.run_until(q.send(vec![up(4)])).is_err());
        assert!(q.held().contains(&4));
        pool.run_until_stalled();
        assert_eq!(server.requests(), vec![vec![down(4)], vec![up(4)], vec![up(4)], vec![up(4)], vec![up(4)]]);
        assert_eq!(server.slept.get(), 2);
        assert!(q.held().is_empty());
    }

    #[test]
    fn what_the_user_holds_stays_down_after_a_failure() {
        let mut pool = LocalPool::new();
        let (q, server) = keyboard(&pool);
        // Shift is still held when the request with a whole keystroke fails.
        pool.run_until(q.send(vec![down(225)])).unwrap();
        server.fail.set(1);
        assert!(pool.run_until(q.send(vec![down(4), up(4)])).is_err());
        pool.run_until_stalled();
        assert_eq!(server.last(), [up(4)]);
        assert_eq!(q.held(), BTreeSet::from([225]));

        // Pressed again while its release was failing: not released behind the user's back.
        server.fail.set(1);
        drop(q.send(vec![up(225)]));
        drop(q.send(vec![down(225)]));
        pool.run_until_stalled();
        assert_eq!(server.requests().len(), 4);
        assert_eq!(q.held(), BTreeSet::from([225]));
    }

    #[test]
    fn a_key_pressed_again_before_its_release_arrives_is_still_held() {
        let mut pool = LocalPool::new();
        let (q, server) = keyboard(&pool);
        drop(q.send(vec![down(4)]));
        drop(q.send(vec![up(4)]));
        // Its release is on the way: the host may hold it still, the user does not.
        assert_eq!((q.pressed().len(), q.held().len()), (0, 1));
        drop(q.send(vec![down(4)]));
        pool.run_until_stalled();
        assert_eq!(q.held(), BTreeSet::from([4]));
        pool.run_until(q.release_all()).unwrap();
        assert_eq!(server.last(), [up(4)]);
        assert!(q.held().is_empty());
    }

    #[test]
    fn releases_follow_the_queued_events_and_need_something_held() {
        let mut pool = LocalPool::new();
        let (q, server) = keyboard(&pool);
        pool.run_until(q.release_all()).unwrap();
        q.release_on_exit();
        assert!(server.requests().is_empty());
        drop(q.send(vec![down(4)]));
        pool.run_until(q.release_all()).unwrap();
        assert_eq!(server.requests(), [[down(4)], [up(4)]]);

        pool.run_until(q.send(vec![down(224)])).unwrap();
        q.release_on_exit();
        assert_eq!(server.posted.borrow().last(), Some(&(vec![up(224)], true)));
        pool.run_until_stalled();
        assert!(q.held().is_empty());
    }

    #[test]
    fn with_nothing_held_a_release_waits_for_no_request() {
        let pool = LocalPool::new();
        let (q, server) = mouse(&pool);
        drop(q.send(vec![at(1, 1)]));
        // The move is still unanswered.
        assert_eq!(q.release_all().now_or_never(), Some(Ok(())));
        assert_eq!(server.requests(), [[at(1, 1)]]);
    }

    #[test]
    fn a_key_whose_second_press_is_on_its_way_is_released_on_exit() {
        let mut pool = LocalPool::new();
        let (q, server) = keyboard(&pool);
        pool.run_until(q.send(vec![down(4)])).unwrap();
        let released = q.send(vec![up(4)]);
        drop(q.send(vec![down(4)]));
        pool.run_until(released).unwrap();
        assert_eq!(server.last(), [down(4)]);
        drop(q.send(vec![up(4)]));
        q.release_on_exit();
        assert_eq!(server.posted.borrow().last(), Some(&(vec![up(4)], true)));
    }

    #[test]
    fn two_queues_that_wait_for_each_other_keep_the_order() {
        let mut pool = LocalPool::new();
        let (keys, key_server) = keyboard(&pool);
        let (clicks, _) = mouse(&pool);
        let click = || clicks.send(vec![left(true), left(false)]);
        let order = Rc::new(RefCell::new(Vec::new()));
        let arrives = |name: &'static str, sent: LocalFuture<Result<(), String>>| {
            let order = order.clone();
            pool.spawner().spawn_local(async move {
                sent.await.unwrap();
                order.borrow_mut().push(name);
            })
        };
        arrives("A", Box::pin(keys.send(vec![down(4)]))).unwrap();
        arrives("Ctrl down", Box::pin(keys.send(vec![down(224)]))).unwrap();
        clicks.wait_for(&keys);
        arrives("Ctrl+click", Box::pin(click())).unwrap();
        keys.wait_for(&clicks);
        arrives("Ctrl up", Box::pin(keys.send(vec![up(224)]))).unwrap();
        clicks.wait_for(&keys);
        arrives("click", Box::pin(click())).unwrap();
        pool.run_until_stalled();
        assert_eq!(*order.borrow(), ["A", "Ctrl down", "Ctrl+click", "Ctrl up", "click"]);
        assert_eq!(key_server.requests(), [[down(4)], [down(224)], [up(224)]]);
    }

    #[test]
    fn a_queue_that_forgets_while_it_waits_holds_up_nobody() {
        let mut pool = LocalPool::new();
        let (keys, _) = keyboard(&pool);
        let (clicks, _) = mouse(&pool);
        // Forgotten before the queue starts to send, and while it waits for the other one.
        for started in [false, true] {
            drop(keys.send(vec![down(4)]));
            clicks.wait_for(&keys);
            drop(clicks.send(vec![left(true)]));
            if started {
                pool.try_run_one();
            }
            clicks.forget();
            keys.wait_for(&clicks);
            assert_eq!(pool.run_until(keys.send(vec![up(4)])), Ok(()));
            assert_eq!(pool.run_until(clicks.send(vec![left(true), left(false)])), Ok(()));
            pool.run_until_stalled();
            assert!(!keys.state.borrow().sending && !clicks.state.borrow().sending);
        }
    }

    #[test]
    fn a_move_after_a_wait_is_not_joined_to_the_one_before() {
        let mut pool = LocalPool::new();
        let (keys, _) = keyboard(&pool);
        let (moves, server) = mouse(&pool);
        drop(moves.send(vec![at(0, 0)]));
        drop(moves.send(vec![at(1, 1)]));
        moves.wait_for(&keys);
        drop(moves.send(vec![at(2, 2)]));
        pool.run_until_stalled();
        assert_eq!(server.requests(), [[at(0, 0)], [at(1, 1)], [at(2, 2)]]);
    }

    #[test]
    fn a_failure_ends_the_waits_with_the_events_behind_them() {
        let mut pool = LocalPool::new();
        let (keys, key_server) = keyboard(&pool);
        let (clicks, click_server) = mouse(&pool);
        key_server.fail.set(1);
        drop(keys.send(vec![down(224)]));
        drop(keys.send(vec![down(5)]));
        clicks.wait_for(&keys);
        drop(clicks.send(vec![left(true)]));
        keys.wait_for(&clicks);
        drop(keys.send(vec![up(5), up(224)]));
        pool.run_until_stalled();
        assert_eq!(click_server.requests(), [[left(true)]]);
        // The release goes out whole, held back by nothing.
        assert_eq!(key_server.requests(), [vec![down(224)], vec![up(5), up(224)]]);
    }

    #[test]
    fn a_new_device_holds_nothing() {
        let mut pool = LocalPool::new();
        let (q, server) = mouse(&pool);
        pool.run_until(q.send(vec![left(true)])).unwrap();
        let first = q.send(vec![at(1, 1)]);
        let dropped = q.send(vec![at(2, 2)]);
        q.forget();
        pool.run_until(first).unwrap();
        pool.run_until(dropped).unwrap();
        pool.run_until(q.release_all()).unwrap();
        assert_eq!(server.requests(), [[left(true)], [at(1, 1)]]);
    }

    #[test]
    fn mouse_moves_queued_during_a_request_leave_as_the_last_position() {
        let mut pool = LocalPool::new();
        let (q, server) = mouse(&pool);
        let calls: Vec<_> = (0..500).map(|i| q.send(vec![at(i, i)])).collect();
        for call in calls {
            pool.run_until(call).unwrap();
        }
        assert_eq!(server.requests(), [[at(0, 0)], [at(499, 499)]]);
    }

    #[test]
    fn clicks_and_drags_keep_their_order_and_path() {
        let mut pool = LocalPool::new();
        let (q, server) = mouse(&pool);
        let events = [at(0, 0), at(1, 1), at(2, 2), left(true), at(3, 3), at(4, 4), left(false), at(5, 5), at(6, 6)];
        for event in &events {
            drop(q.send(vec![event.clone()]));
        }
        pool.run_until_stalled();
        assert_eq!(server.requests(), [vec![at(0, 0)], vec![at(2, 2), left(true), at(3, 3), at(4, 4), left(false), at(6, 6)]]);
    }

    #[test]
    fn a_button_whose_release_failed_is_released() {
        let mut pool = LocalPool::new();
        let (q, server) = mouse(&pool);
        pool.run_until(q.send(vec![left(true)])).unwrap();
        server.fail.set(1);
        assert!(pool.run_until(q.send(vec![PointerEventItem { left: Some(false), ..at(9, 9) }])).is_err());
        pool.run_until_stalled();
        assert_eq!(server.last(), [left(false)]);
        assert!(q.held().is_empty());
    }
}
