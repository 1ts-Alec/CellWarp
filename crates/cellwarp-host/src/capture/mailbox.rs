//! Strict single-slot (size-1) frame mailbox.
//!
//! Whenever a newer captured frame arrives before the encoder consumes the
//! previous frame, the stale frame is immediately evicted and dropped outside
//! the mutex so capture never blocks and queue depth never exceeds 1.

use std::sync::{Condvar, Mutex};

/// Counters tracking frame handoff and stale-frame dropping inside [`SingleSlotMailbox`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MailboxStats {
    pub published: u64,
    pub consumed: u64,
    pub dropped_stale: u64,
}

#[derive(Debug)]
struct Inner<T> {
    slot: Option<T>,
    closed: bool,
    /// Consumer-side shutdown: producers may keep publishing, but the encoder
    /// thread exits. Cleared by [`SingleSlotMailbox::resume`] when a new pipeline
    /// attaches to the same mailbox (e.g. after a mid-session resize).
    shutdown: bool,
    stats: MailboxStats,
}

/// Bounded size-1 mailbox between a frame producer (PipeWire / compositor) and
/// the hardware video encoder thread.
#[derive(Debug)]
pub struct SingleSlotMailbox<T> {
    inner: Mutex<Inner<T>>,
    cv: Condvar,
}

impl<T> Default for SingleSlotMailbox<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> SingleSlotMailbox<T> {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                slot: None,
                closed: false,
                shutdown: false,
                stats: MailboxStats::default(),
            }),
            cv: Condvar::new(),
        }
    }

    /// Insert `item` into the single slot, immediately dropping any unconsumed
    /// stale item (outside the lock). Returns `true` if a stale item was dropped.
    pub fn publish(&self, item: T) -> bool {
        let stale = {
            let mut guard = self.inner.lock().expect("mailbox mutex poisoned");
            if guard.closed {
                drop(guard);
                drop(item);
                return false;
            }
            let prev = guard.slot.replace(item);
            guard.stats.published += 1;
            if prev.is_some() {
                guard.stats.dropped_stale += 1;
            }
            prev
        };
        let replaced = stale.is_some();
        drop(stale);
        self.cv.notify_one();
        replaced
    }

    /// Block until a frame is available or the mailbox is closed.
    pub fn take_blocking(&self) -> Option<T> {
        let mut guard = self.inner.lock().expect("mailbox mutex poisoned");
        loop {
            if let Some(item) = guard.slot.take() {
                guard.stats.consumed += 1;
                return Some(item);
            }
            if guard.closed || guard.shutdown {
                return None;
            }
            guard = self.cv.wait(guard).expect("mailbox mutex poisoned");
        }
    }

    /// Non-blocking take of the current slot if populated.
    pub fn try_take(&self) -> Option<T> {
        let mut guard = self.inner.lock().expect("mailbox mutex poisoned");
        let item = guard.slot.take()?;
        guard.stats.consumed += 1;
        Some(item)
    }

    /// Check whether an unconsumed item is currently sitting in the slot.
    pub fn has_pending(&self) -> bool {
        self.inner
            .lock()
            .expect("mailbox mutex poisoned")
            .slot
            .is_some()
    }

    /// Ask the consuming thread to exit without blocking future producers.
    ///
    /// Used when a pipeline is torn down but the capture producer (for example a
    /// headless compositor) stays alive and will feed a replacement pipeline.
    pub fn request_shutdown(&self) {
        let mut guard = self.inner.lock().expect("mailbox mutex poisoned");
        guard.shutdown = true;
        drop(guard);
        self.cv.notify_all();
    }

    /// Re-arm a mailbox for a new consumer pipeline.
    pub fn resume(&self) {
        let mut guard = self.inner.lock().expect("mailbox mutex poisoned");
        guard.shutdown = false;
    }

    /// Close the mailbox, waking any waiting consumer and dropping any queued item.
    pub fn close(&self) {
        let leftover = {
            let mut guard = self.inner.lock().expect("mailbox mutex poisoned");
            guard.closed = true;
            guard.shutdown = true;
            guard.slot.take()
        };
        drop(leftover);
        self.cv.notify_all();
    }

    pub fn stats(&self) -> MailboxStats {
        self.inner.lock().expect("mailbox mutex poisoned").stats
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    struct DropTrack {
        id: usize,
        drops: Arc<AtomicUsize>,
    }

    impl Drop for DropTrack {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn mailbox_strictly_drops_stale_frames_and_keeps_latest() {
        let mb = Arc::new(SingleSlotMailbox::new());
        let drops = Arc::new(AtomicUsize::new(0));

        // Rapidly publish 100 frames without consuming yet: 99 must be dropped stale,
        // only frame 99 remains in the single slot.
        for i in 0..100 {
            let replaced = mb.publish(DropTrack {
                id: i,
                drops: drops.clone(),
            });
            assert_eq!(replaced, i > 0);
        }

        assert_eq!(drops.load(Ordering::Relaxed), 99);
        let latest = mb.try_take().unwrap();
        assert_eq!(latest.id, 99);
        drop(latest);
        assert_eq!(drops.load(Ordering::Relaxed), 100);

        let stats = mb.stats();
        assert_eq!(stats.published, 100);
        assert_eq!(stats.consumed, 1);
        assert_eq!(stats.dropped_stale, 99);
    }

    #[test]
    fn mailbox_wakes_consumer_and_handles_close() {
        let mb = Arc::new(SingleSlotMailbox::<u32>::new());
        let mb_consumer = mb.clone();

        let h = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while let Some(v) = mb_consumer.take_blocking() {
                seen.push(v);
                std::thread::sleep(Duration::from_millis(5));
            }
            seen
        });

        for i in 1..=30u32 {
            mb.publish(i);
            std::thread::sleep(Duration::from_millis(1));
        }
        mb.close();
        let seen = h.join().unwrap();
        assert!(!seen.is_empty());
        assert!(seen.windows(2).all(|w| w[0] < w[1]));
        assert!(mb.stats().dropped_stale > 0);
    }
}
