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
        self.for_time.cmp(&other.for_time).reverse()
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
        std::ptr::eq(self, other)
    }
}

#[derive(Clone, Copy, Hash, MallocSizeOf, Eq, PartialEq)]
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
        self.current_id += 1;

        self.queue.borrow_mut().push(ScheduledEvent {
            id,
            request,
            for_time,
        });
        id
    }

    /// Cancel a timer with the given [`TimerId`]. If a timer with that id is not
    /// currently waiting to fire, do nothing.
    pub fn cancel_timer(&mut self, id: TimerId) {
        self.cancelled.borrow_mut().insert(id);
        // Bound tombstone growth by compacting once cancelled ids are a large
        // fraction of the heap.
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
                match queue.peek() {
                    Some(event) if event.for_time <= now => queue.pop(),
                    _ => None,
                }
            };
            let Some(event) = event else {
                break;
            };
            event.request.dispatch();
        }
    }
}
