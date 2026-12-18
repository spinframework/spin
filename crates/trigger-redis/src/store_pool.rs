use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
    time::{Instant, sleep_until},
};

pub(super) struct StorePool<K, T> {
    slots: Arc<Semaphore>,
    idle: Mutex<Idle<K, T>>,
    retired: Notify,
    capacity: usize,
    pub(super) timeout: Duration,
}

pub(super) struct Slot<T> {
    // Field order matters: release Wasmtime resources before returning the permit.
    pub value: Option<T>,
    permit: OwnedSemaphorePermit,
}

struct Entry<K, T> {
    handler: Arc<K>,
    slot: Slot<T>,
    since: Instant,
}

struct Idle<K, T> {
    entries: VecDeque<Entry<K, T>>,
    reaping: bool,
    retiring: usize,
}

impl<K, T> Idle<K, T> {
    fn detach_oldest(&mut self) -> Option<Entry<K, T>> {
        let entry = self.entries.pop_front()?;
        self.retiring += 1;
        Some(entry)
    }
}

impl<K: Send + Sync + 'static, T: Send + 'static> StorePool<K, T> {
    pub fn new(limit: usize, capacity: usize, timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            slots: Arc::new(Semaphore::new(limit)),
            retired: Notify::new(),
            idle: Mutex::new(Idle {
                entries: VecDeque::new(),
                reaping: false,
                retiring: 0,
            }),
            capacity,
            timeout,
        })
    }

    pub async fn checkout(&self, handler: &Arc<K>) -> Slot<T> {
        let mut reserved = None;
        loop {
            let retired = {
                let mut idle = self.idle.lock().unwrap();
                // Handler identity isolates components even across subscribers.
                let matching = idle
                    .entries
                    .iter()
                    .rposition(|e| Arc::ptr_eq(&e.handler, handler));
                if let Some(index) = matching
                    && idle.entries[index].since.elapsed() < self.timeout
                {
                    let entry = idle.entries.remove(index).unwrap();
                    // A matching actor may have returned during eviction. Make
                    // its removal and release of the spare permit atomic.
                    drop(reserved);
                    drop(idle);
                    return entry.slot;
                }
                // Wasmtime may have fewer memories than store slots. A spare
                // slot isn't enough while detached stores still own memory.
                if idle.retiring == 0 {
                    // Check-in order puts all expired entries at the front.
                    let expired = idle
                        .entries
                        .front()
                        .is_some_and(|e| e.since.elapsed() >= self.timeout);
                    if !expired
                        && let Some(permit) = reserved
                            .take()
                            .or_else(|| self.slots.clone().try_acquire_owned().ok())
                    {
                        return Slot {
                            value: None,
                            permit,
                        };
                    }
                    if let Some(entry) = idle.detach_oldest() {
                        drop(idle);
                        // Keep the first evicted slot across cleanup. Otherwise
                        // a competing checkout can steal it before we retry.
                        drop(entry.slot.value);
                        reserved = reserved.or(Some(entry.slot.permit));
                        self.finish_retirement();
                        continue;
                    }
                }
                self.retired.notified()
            };
            retired.await;
        }
    }

    pub fn checkin(self: &Arc<Self>, handler: Arc<K>, slot: Slot<T>) {
        let mut idle = self.idle.lock().unwrap();
        let evicted = if idle.entries.len() >= self.capacity {
            idle.detach_oldest()
        } else {
            None
        };
        idle.entries.push_back(Entry {
            handler,
            slot,
            since: Instant::now(),
        });
        let start_reaper = !idle.reaping;
        idle.reaping = true;
        drop(idle);
        if let Some(entry) = evicted {
            self.retire(entry);
        }
        if start_reaper {
            let pool = Arc::downgrade(self);
            tokio::spawn(async move {
                while let Some(pool) = pool.upgrade() {
                    let Some(deadline) = pool.reap() else { break };
                    drop(pool);
                    sleep_until(deadline).await;
                }
            });
        }
    }

    fn reap(&self) -> Option<Instant> {
        loop {
            let mut idle = self.idle.lock().unwrap();
            let deadline = idle
                .entries
                .front()
                .and_then(|e| e.since.checked_add(self.timeout));
            match deadline {
                None => {
                    idle.reaping = false;
                    return None;
                }
                Some(t) if t > Instant::now() => return Some(t),
                Some(_) => {
                    let entry = idle.detach_oldest().unwrap();
                    drop(idle);
                    self.retire(entry);
                }
            }
        }
    }

    fn retire(&self, entry: Entry<K, T>) {
        drop(entry);
        self.finish_retirement();
    }

    fn finish_retirement(&self) {
        let mut idle = self.idle.lock().unwrap();
        idle.retiring -= 1;
        if idle.retiring == 0 {
            drop(idle);
            self.retired.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    #[tokio::test(start_paused = true)]
    async fn fresh_checkout_releases_expired_memory_before_reaper_runs() {
        let pool = StorePool::new(2, 2, Duration::from_secs(1));
        let memory = Arc::new(Semaphore::new(1));
        let a = Arc::new("a");
        let mut slot = pool.checkout(&a).await;
        slot.value = Some(memory.clone().try_acquire_owned().unwrap());
        // Simulate a scheduled reaper that hasn't had a chance to run.
        pool.idle.lock().unwrap().reaping = true;
        pool.checkin(a, slot);
        advance(pool.timeout).await;
        assert_eq!(pool.slots.available_permits(), 1);
        assert_eq!(memory.available_permits(), 0);

        let mut fresh = pool.checkout(&Arc::new("b")).await;
        assert!(fresh.value.is_none());
        fresh.value = Some(memory.try_acquire_owned().unwrap());
    }

    #[tokio::test]
    async fn fresh_checkout_waits_for_memory_already_being_reaped() {
        use std::sync::mpsc;

        struct SlowStore {
            _memory: OwnedSemaphorePermit,
            started: mpsc::Sender<()>,
            resume: mpsc::Receiver<()>,
        }
        impl Drop for SlowStore {
            fn drop(&mut self) {
                self.started.send(()).unwrap();
                self.resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }

        let pool = StorePool::new(2, 2, Duration::ZERO);
        let memory = Arc::new(Semaphore::new(1));
        let (started, dropping) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let a = Arc::new("a");
        let mut slot = pool.checkout(&a).await;
        slot.value = Some(SlowStore {
            _memory: memory.clone().try_acquire_owned().unwrap(),
            started,
            resume,
        });
        pool.idle.lock().unwrap().reaping = true;
        pool.checkin(a, slot);
        let reaper = std::thread::spawn({
            let pool = pool.clone();
            move || pool.reap()
        });
        dropping.recv_timeout(Duration::from_secs(5)).unwrap();
        let b = Arc::new("b");
        let mut checkout = std::pin::pin!(pool.checkout(&b));
        let waiting = futures::poll!(&mut checkout).is_pending();
        release.send(()).unwrap();
        reaper.join().unwrap();
        assert!(waiting);
        assert!(checkout.await.value.is_none());
        assert!(memory.try_acquire_owned().is_ok());
    }

    #[tokio::test]
    async fn full_pool_eviction_reserves_the_slot_for_its_checkout() {
        use futures::FutureExt;
        use std::task::{Context, Wake, Waker};

        struct Competitor {
            pool: Arc<StorePool<u8, OwnedSemaphorePermit>>,
            memory: Arc<Semaphore>,
            slot: Mutex<Option<Slot<OwnedSemaphorePermit>>>,
        }

        impl Wake for Competitor {
            fn wake(self: Arc<Self>) {
                let mut slot = self.pool.checkout(&Arc::new(4)).now_or_never().unwrap();
                slot.value = Some(self.memory.clone().try_acquire_many_owned(2).unwrap());
                *self.slot.lock().unwrap() = Some(slot);
            }
        }

        let pool = StorePool::new(2, 2, Duration::from_secs(60));
        let memory = Arc::new(Semaphore::new(3));
        for count in [1, 2] {
            let handler = Arc::new(count as u8);
            let mut slot = pool.checkout(&handler).await;
            slot.value = Some(memory.clone().try_acquire_many_owned(count).unwrap());
            pool.checkin(handler, slot);
        }

        // Run the competing checkout synchronously at the retirement wakeup,
        // before the first checkout can retry or allocate its one memory.
        let competitor = Arc::new(Competitor {
            pool: pool.clone(),
            memory: memory.clone(),
            slot: Mutex::new(None),
        });
        let waker = Waker::from(competitor.clone());
        let mut wakeup = std::pin::pin!(pool.retired.notified());
        assert!(
            wakeup
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        let mut first = pool.checkout(&Arc::new(3)).await;
        first.value = Some(memory.clone().try_acquire_owned().unwrap());
        assert!(competitor.slot.lock().unwrap().is_some());
        assert_eq!(memory.available_permits(), 0);
    }

    #[tokio::test]
    async fn reuse_during_eviction_releases_the_redundant_permit() {
        use futures::FutureExt;
        use std::task::{Context, Wake, Waker};

        struct Actor(Option<Box<dyn FnOnce() + Send>>);
        impl Drop for Actor {
            fn drop(&mut self) {
                if let Some(checkin) = self.0.take() {
                    checkin();
                }
            }
        }

        let pool = StorePool::new(2, 2, Duration::from_secs(60));
        let a = Arc::new("a");
        let b = Arc::new("b");
        let mut active = pool.checkout(&a).await;
        active.value = Some(Actor(None));
        let mut idle = pool.checkout(&b).await;
        idle.value = Some(Actor(Some(Box::new({
            let pool = pool.clone();
            let a = a.clone();
            move || pool.checkin(a, active)
        }))));
        pool.checkin(b, idle);

        // Observe the exact instant the semaphore releases the spare permit.
        struct Probe(Arc<StorePool<&'static str, Actor>>);
        impl Wake for Probe {
            fn wake(self: Arc<Self>) {
                assert!(self.0.idle.try_lock().is_err());
            }
        }
        let waker = Waker::from(Arc::new(Probe(pool.clone())));
        let mut probe = Box::pin(pool.slots.acquire());
        assert!(
            probe
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        let reused = pool.checkout(&a).await;
        assert!(reused.value.is_some());
        drop(probe.now_or_never().unwrap().unwrap());
        let fresh = pool.checkout(&Arc::new("c")).now_or_never().unwrap();
        assert!(fresh.value.is_none());
    }

    #[tokio::test]
    async fn checkout_waits_for_retiring_store_to_release_its_slot() {
        let pool = StorePool::new(1, 1, Duration::from_secs(60));
        let handler = Arc::new("a");
        let mut slot = pool.checkout(&handler).await;
        slot.value = Some(42);
        pool.checkin(handler.clone(), slot);
        let retiring = pool.idle.lock().unwrap().detach_oldest().unwrap();
        let mut checkout = std::pin::pin!(pool.checkout(&handler));
        assert!(futures::poll!(&mut checkout).is_pending());
        pool.retire(retiring);
        assert!(checkout.await.value.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn store_destruction_runs_outside_lock_before_permit_release() {
        struct Probe(std::sync::Weak<StorePool<u8, Probe>>);
        impl Drop for Probe {
            fn drop(&mut self) {
                let pool = self.0.upgrade().unwrap();
                assert!(pool.idle.try_lock().is_ok());
                assert_eq!(pool.slots.available_permits(), 0);
            }
        }
        let pool = StorePool::new(1, 1, Duration::from_secs(1));
        let handler = Arc::new(1);
        let mut slot = pool.checkout(&handler).await;
        slot.value = Some(Probe(Arc::downgrade(&pool)));
        pool.checkin(handler.clone(), slot);
        let mut next = pool.checkout(&Arc::new(2)).await;
        assert!(next.value.is_none());
        next.value = Some(Probe(Arc::downgrade(&pool)));
        pool.checkin(handler.clone(), next);
        advance(Duration::from_secs(2)).await;
        assert!(pool.checkout(&handler).await.value.is_none());
    }

    #[tokio::test]
    async fn alternating_handlers_reclaim_one_live_store_before_instantiation() {
        let pool = StorePool::new(1, 64, Duration::from_secs(60));
        let allocator = Arc::new(Semaphore::new(1));
        let a = Arc::new("a");
        let b = Arc::new("b");
        for handler in [&a, &b, &a, &b] {
            let mut slot = pool.checkout(handler).await;
            assert!(slot.value.is_none());
            slot.value = Some(allocator.clone().try_acquire_owned().unwrap());
            pool.checkin(handler.clone(), slot);
            assert_eq!(allocator.available_permits(), 0);
        }
        assert!(pool.checkout(&b).await.value.is_some());
        assert_eq!(allocator.available_permits(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn expires_under_a_hot_entry_and_during_silence() {
        let pool = StorePool::new(3, 2, Duration::from_secs(60));
        let handler = Arc::new("a");
        let mut older = pool.checkout(&handler).await;
        let mut newer = pool.checkout(&handler).await;
        let extra = pool.checkout(&handler).await;
        pool.checkin(handler.clone(), extra);
        older.value = Some(1);
        newer.value = Some(2);
        pool.checkin(handler.clone(), older);
        advance(Duration::from_secs(30)).await;
        pool.checkin(handler.clone(), newer);
        assert_eq!(pool.slots.available_permits(), 1);
        for _ in 0..100 {
            let hot = pool.checkout(&handler).await;
            assert_eq!(hot.value, Some(2));
            pool.checkin(handler.clone(), hot);
        }
        advance(Duration::from_secs(31)).await;
        tokio::task::yield_now().await;
        assert_eq!(pool.slots.available_permits(), 2);
        advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        assert_eq!(pool.slots.available_permits(), 3);
    }
}
