//! Event queues for the `/kvm/events` long poll.
//!
//! Each client gets a queue with an id. A queue holds at most 1000 events; it is dropped
//! when it overflows or when nobody read it for 60 seconds (checked on publish and when a
//! queue is created). At most 32 queues exist: a new one replaces the least recently read.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use uuid::Uuid;

use crate::api_types::Event;

const MAX_QUEUED_EVENTS: usize = 1000;
const MAX_IDLE: Duration = Duration::from_secs(60);
const MAX_CONSUMERS: usize = 32;

#[derive(Default)]
pub struct EventBus {
    consumers: Mutex<HashMap<Uuid, Arc<Consumer>>>,
}

pub struct Consumer {
    pub id: Uuid,
    queue: Mutex<VecDeque<Event>>,
    last_read: Mutex<Instant>,
    notify: Notify,
    disposed: AtomicBool,
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create_consumer(&self) -> Arc<Consumer> {
        let consumer = Arc::new(Consumer {
            id: Uuid::new_v4(),
            queue: Mutex::new(VecDeque::new()),
            last_read: Mutex::new(Instant::now()),
            notify: Notify::new(),
            disposed: AtomicBool::new(false),
        });
        let now = Instant::now();
        let mut consumers = self.consumers.lock().unwrap();
        consumers.retain(|_, c| {
            let keep = now.duration_since(c.last_read()) <= MAX_IDLE;
            if !keep {
                c.dispose();
            }
            keep
        });
        while consumers.len() >= MAX_CONSUMERS {
            let Some(oldest) = consumers.values().min_by_key(|c| c.last_read()).map(|c| c.id) else { break };
            if let Some(c) = consumers.remove(&oldest) {
                c.dispose();
            }
        }
        consumers.insert(consumer.id, consumer.clone());
        consumer
    }

    pub fn get_consumer(&self, id: Uuid) -> Option<Arc<Consumer>> {
        self.consumers.lock().unwrap().get(&id).cloned()
    }

    /// The consumer with `id`, or a new one (`isNew`) when there is no id or it expired.
    pub fn get_or_create(&self, id: Option<Uuid>) -> (Arc<Consumer>, bool) {
        match id.and_then(|id| self.get_consumer(id)) {
            Some(consumer) => (consumer, false),
            None => (self.create_consumer(), true),
        }
    }

    pub fn publish(&self, event: Event) {
        let now = Instant::now();
        let mut consumers = self.consumers.lock().unwrap();
        consumers.retain(|_, consumer| {
            if now.duration_since(consumer.last_read()) > MAX_IDLE || !consumer.enqueue(event.clone()) {
                consumer.dispose();
                false
            } else {
                true
            }
        });
    }

    pub fn len(&self) -> usize {
        self.consumers.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Consumer {
    fn enqueue(&self, event: Event) -> bool {
        let mut queue = self.queue.lock().unwrap();
        if queue.len() >= MAX_QUEUED_EVENTS {
            return false;
        }
        queue.push_back(event);
        drop(queue);
        self.notify.notify_one();
        true
    }

    fn last_read(&self) -> Instant {
        *self.last_read.lock().unwrap()
    }

    fn dispose(&self) {
        self.disposed.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn touch(&self) {
        *self.last_read.lock().unwrap() = Instant::now();
    }

    /// Takes every queued event.
    pub fn drain(&self) -> Vec<Event> {
        self.touch();
        self.queue.lock().unwrap().drain(..).collect()
    }

    /// Waits up to `timeout` for the next event; None on timeout or when the queue was dropped.
    pub async fn next(&self, timeout: Duration) -> Option<Event> {
        self.touch();
        let deadline = tokio::time::Instant::now() + timeout;
        let result = loop {
            let notified = self.notify.notified();
            if let Some(event) = self.queue.lock().unwrap().pop_front() {
                break Some(event);
            }
            if self.disposed.load(Ordering::SeqCst) {
                break None;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                break None;
            }
        };
        self.touch();
        result
    }

    #[cfg(test)]
    pub(crate) fn set_last_read(&self, at: Instant) {
        *self.last_read.lock().unwrap() = at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_types::UsbStateResponse;

    fn ev(attached: bool) -> Event {
        Event::UsbState(UsbStateResponse { attached, absolute_mouse: true })
    }

    #[tokio::test]
    async fn queues_and_expires() {
        let bus = EventBus::new();
        let (a, new) = bus.get_or_create(None);
        assert!(new);
        let (a2, new) = bus.get_or_create(Some(a.id));
        assert!(!new);
        assert_eq!(a.id, a2.id);
        bus.publish(ev(true));
        bus.publish(ev(false));
        assert_eq!(a.drain(), vec![ev(true), ev(false)]);
        assert_eq!(a.next(Duration::from_millis(20)).await, None);

        a.set_last_read(Instant::now() - Duration::from_secs(61));
        bus.publish(ev(true));
        assert!(bus.get_consumer(a.id).is_none());
        let (_, new) = bus.get_or_create(Some(a.id));
        assert!(new);
    }

    #[tokio::test]
    async fn overflow_drops_the_queue() {
        let bus = EventBus::new();
        let a = bus.create_consumer();
        for _ in 0..1000 {
            bus.publish(ev(true));
        }
        assert!(bus.get_consumer(a.id).is_some());
        bus.publish(ev(true));
        assert!(bus.get_consumer(a.id).is_none());
    }

    #[tokio::test]
    async fn queue_count_is_capped_without_publishing() {
        let bus = EventBus::new();
        let first = bus.create_consumer();
        let idle = bus.create_consumer();
        idle.set_last_read(Instant::now() - MAX_IDLE - Duration::from_secs(1));
        // An idle queue goes when the next one is created, even with nothing published.
        let _ = bus.create_consumer();
        assert!(bus.get_consumer(idle.id).is_none());
        assert_eq!(bus.len(), 2);
        // A loop of new clients never holds more than MAX_CONSUMERS queues; the least
        // recently read one makes room.
        first.set_last_read(Instant::now() - Duration::from_secs(30));
        for _ in 0..1000 {
            let _ = bus.create_consumer();
        }
        assert_eq!(bus.len(), MAX_CONSUMERS);
        assert!(bus.get_consumer(first.id).is_none());
        assert_eq!(first.next(Duration::from_secs(1)).await, None);
    }

    #[tokio::test]
    async fn wakes_a_waiter() {
        let bus = Arc::new(EventBus::new());
        let a = bus.create_consumer();
        let b = bus.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            b.publish(ev(true));
        });
        assert_eq!(a.next(Duration::from_secs(5)).await, Some(ev(true)));
    }
}
