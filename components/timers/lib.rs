/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A generic timer scheduler module that can be integrated into a crossbeam based event
//! loop or used to launch a background timer thread.

#![deny(unsafe_code)]

use std::cell::RefCell;
use std::cmp::{self, Ord};
use std::collections::{BinaryHeap, HashSet};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, after, never};
use malloc_size_of_derive::MallocSizeOf;

/// A callback to pass to the [`TimerScheduler`] to be called when the timer is
/// dispatched.
pub type BoxedTimerCallback = Box<dyn Fn() + Send + 'static>;

/// Requests a TimerEvent-Message be sent after the given duration.
#[derive(MallocSizeOf)]
pub struct TimerEventRequest {
    #[ignore_malloc_size_of = "Size of a boxed function"]
    pub callback: BoxedTimerCallback,
    pub duration: Duration,
}

impl TimerEventRequest {
    fn dispatch(self) {
        (self.callback)()
    }
}

#[derive(MallocSizeOf)]
struct ScheduledEvent {
    id: TimerId,
    request: TimerEventRequest,
    for_time: Instant,
}

impl Ord for ScheduledEvent {
    fn cmp(&self, other: &ScheduledEvent) -> cmp::Ordering {
        self.for_time
            .cmp(&other.for_time)
            .then_with(|| self.id.cmp(&other.id))
            .reverse()
    }
}

impl PartialOrd for ScheduledEvent {
    fn partial_cmp(&self, other: &ScheduledEvent) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Eq for ScheduledEvent {}
impl PartialEq for ScheduledEvent {
    fn eq(&self, other: &ScheduledEvent) -> bool {
        self.id == other.id
    }
}

#[derive(Clone, Copy, Hash, MallocSizeOf, Eq, PartialEq, PartialOrd, Ord)]
pub struct TimerId(usize);

/// A queue of [`TimerEventRequest`]s that are stored in order of next-to-fire.
#[derive(Default, MallocSizeOf)]
pub struct TimerScheduler {
    /// A priority queue of future events, sorted by due time.
    queue: RefCell<BinaryHeap<ScheduledEvent>>,
    /// Cancelled ids are tombstoned and discarded lazily from the heap top.
    #[ignore_malloc_size_of = "Transient cancellation tombstones"]
    cancelled: RefCell<HashSet<TimerId>>,

    /// The current timer id, used to generate new ones.
    current_id: usize,
}

impl TimerScheduler {
    /// Schedule a new timer for on this [`TimerScheduler`].
    pub fn schedule_timer(&mut self, request: TimerEventRequest) -> TimerId {
        let for_time = Instant::now() + request.duration;

        let id = TimerId(self.current_id);
        self.current_id = self.current_id.wrapping_add(1);

        self.queue.borrow_mut().push(ScheduledEvent {
            id,
            request,
            for_time,
        });
        id
    }

    /// Cancel a timer with the given [`TimerId`]. The id is tombstoned and its
    /// callback is never dispatched; tombstones are reclaimed lazily or on
    /// compaction.
    pub fn cancel_timer(&mut self, id: TimerId) {
        self.cancelled.borrow_mut().insert(id);
        // Bound tombstone growth by compacting once cancelled ids are a large
        // fraction of the heap. A pure absolute cap would rebuild a very large
        // heap every ~1024 cancels; amortizing compaction over the cancelled
        // fraction keeps total work linear.
        let cancelled_len = self.cancelled.borrow().len();
        let queue_len = self.queue.borrow().len();
        if cancelled_len > 32 && cancelled_len * 2 > queue_len {
            let cancelled = std::mem::take(&mut *self.cancelled.borrow_mut());
            let mut queue = self.queue.borrow_mut();
            let remaining: Vec<_> = queue
                .drain()
                .filter(|event| !cancelled.contains(&event.id))
                .collect();
            *queue = BinaryHeap::from(remaining);
        }
    }

    fn discard_cancelled(&self) {
        let mut queue = self.queue.borrow_mut();
        let mut cancelled = self.cancelled.borrow_mut();
        loop {
            let Some(id) = queue.peek().map(|event| event.id) else {
                break;
            };
            if cancelled.remove(&id) {
                queue.pop();
            } else {
                break;
            }
        }
    }

    /// Get a [`Receiver<Instant>`] that receives a message after waiting for the next timer
    /// to fire. If there are no timers, the channel will *never* send a message.
    pub fn wait_channel(&self) -> Receiver<Instant> {
        self.discard_cancelled();
        self.queue
            .borrow()
            .peek()
            .map(|event| {
                let now = Instant::now();
                if event.for_time < now {
                    after(Duration::ZERO)
                } else {
                    after(event.for_time - now)
                }
            })
            .unwrap_or_else(never)
    }

    /// The deadline of the next scheduled timer, or `None` if the queue is empty.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.discard_cancelled();
        self.queue.borrow().peek().map(|event| event.for_time)
    }

    /// Dispatch any timer events from this [`TimerScheduler`]'s `queue` when `now` is
    /// past the due time of the event.
    pub fn dispatch_completed_timers(&mut self) {
        self.discard_cancelled();
        let now = Instant::now();
        loop {
            let event = {
                let mut queue = self.queue.borrow_mut();
                let mut cancelled = self.cancelled.borrow_mut();
                loop {
                    match queue.peek() {
                        Some(event) if event.for_time <= now => {
                            let id = event.id;
                            let event = queue.pop().expect("Expected request");
                            if cancelled.remove(&id) {
                                continue;
                            }
                            break Some(event);
                        },
                        _ => break None,
                    }
                }
            };
            let Some(event) = event else {
                break;
            };
            event.request.dispatch();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn request(counter: Arc<AtomicUsize>) -> TimerEventRequest {
        TimerEventRequest {
            callback: Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
            duration: Duration::ZERO,
        }
    }

    #[test]
    fn dispatch_skips_cancelled_events_not_at_the_heap_top() {
        let mut scheduler = TimerScheduler::default();
        let first = Arc::new(AtomicUsize::new(0));
        let second = Arc::new(AtomicUsize::new(0));
        let _first_id = scheduler.schedule_timer(request(first.clone()));
        let second_id = scheduler.schedule_timer(request(second.clone()));
        scheduler.cancel_timer(second_id);
        scheduler.dispatch_completed_timers();
        assert_eq!(first.load(Ordering::SeqCst), 1);
        assert_eq!(second.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cancel_before_dispatch_does_not_run_callback() {
        let mut scheduler = TimerScheduler::default();
        let counter = Arc::new(AtomicUsize::new(0));
        let id = scheduler.schedule_timer(request(counter.clone()));
        scheduler.cancel_timer(id);
        scheduler.dispatch_completed_timers();
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn equal_deadlines_dispatch_in_id_order() {
        let mut scheduler = TimerScheduler::default();
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deadline = Instant::now();
        for id in [2usize, 1] {
            let order = order.clone();
            scheduler.queue.borrow_mut().push(ScheduledEvent {
                id: TimerId(id),
                request: TimerEventRequest {
                    callback: Box::new(move || order.lock().unwrap().push(id)),
                    duration: Duration::ZERO,
                },
                for_time: deadline,
            });
        }
        scheduler.dispatch_completed_timers();
        assert_eq!(*order.lock().unwrap(), vec![1, 2]);
    }

    #[test]
    fn cancellation_compacts_tombstones_within_a_bounded_heap() {
        let mut scheduler = TimerScheduler::default();
        let counter = Arc::new(AtomicUsize::new(0));
        let ids: Vec<_> = (0..100)
            .map(|_| scheduler.schedule_timer(request(counter.clone())))
            .collect();
        for id in ids {
            scheduler.cancel_timer(id);
        }
        assert!(scheduler.queue.borrow().len() <= 32);
        scheduler.dispatch_completed_timers();
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }
}
