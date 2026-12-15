/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A process-wide watchdog that requests SpiderMonkey interrupt callbacks
//! when a worker's bounded script execution window expires.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::runtime::script_runtime::ThreadSafeJSContext;

const REQUEST_RETRY_INTERVAL: Duration = Duration::from_millis(50);
const MAX_WAIT: Duration = Duration::from_secs(1);
const MAX_INTERRUPT_REQUESTS: u32 = 20;

struct WatchdogEntry {
    id: u64,
    next_request_at: Instant,
    requests: u32,
    context: ThreadSafeJSContext,
}

struct WatchdogState {
    entries: Vec<WatchdogEntry>,
    next_id: u64,
    generation: u64,
}

struct Watchdog {
    state: Mutex<WatchdogState>,
    condvar: Condvar,
}

pub(crate) struct ScriptTimeoutRegistration {
    id: u64,
}

impl ScriptTimeoutRegistration {
    pub(crate) fn new(deadline: Instant, context: ThreadSafeJSContext) -> Self {
        let watchdog = watchdog();
        let id = {
            let mut state = lock_state(&watchdog);
            let id = state.next_id;
            state.next_id = state.next_id.saturating_add(1);
            state.entries.push(WatchdogEntry {
                id,
                next_request_at: deadline,
                requests: 0,
                context,
            });
            state.generation = state.generation.wrapping_add(1);
            id
        };
        watchdog.condvar.notify_all();
        Self { id }
    }
}

impl Drop for ScriptTimeoutRegistration {
    fn drop(&mut self) {
        let watchdog = watchdog();
        {
            let mut state = lock_state(&watchdog);
            state.entries.retain(|entry| entry.id != self.id);
            state.generation = state.generation.wrapping_add(1);
        }
        watchdog.condvar.notify_all();
    }
}

fn lock_state(watchdog: &Watchdog) -> MutexGuard<'_, WatchdogState> {
    watchdog
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn watchdog() -> Arc<Watchdog> {
    static WATCHDOG: OnceLock<Arc<Watchdog>> = OnceLock::new();
    WATCHDOG
        .get_or_init(|| {
            let watchdog = Arc::new(Watchdog {
                state: Mutex::new(WatchdogState {
                    entries: Vec::new(),
                    next_id: 1,
                    generation: 0,
                }),
                condvar: Condvar::new(),
            });
            let thread_watchdog = Arc::clone(&watchdog);
            if let Err(error) = thread::Builder::new()
                .name("WorkerScriptWatchdog".to_owned())
                .spawn(move || watchdog_loop(thread_watchdog))
            {
                log::error!("Failed to start worker script watchdog: {error}");
            }
            watchdog
        })
        .clone()
}

fn watchdog_loop(watchdog: Arc<Watchdog>) {
    let mut state = lock_state(&watchdog);
    loop {
        if state.entries.is_empty() {
            state = watchdog
                .condvar
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
            continue;
        }

        let generation = state.generation;
        let now = Instant::now();
        let mut contexts = Vec::new();
        let mut exhausted = Vec::new();
        for entry in &mut state.entries {
            if entry.next_request_at > now {
                continue;
            }
            if entry.requests >= MAX_INTERRUPT_REQUESTS {
                exhausted.push(entry.id);
                continue;
            }
            contexts.push(entry.context.clone());
            entry.requests += 1;
            entry.next_request_at = now + REQUEST_RETRY_INTERVAL;
        }
        if !exhausted.is_empty() {
            log::warn!(
                "Stopped retrying script timeout interrupt requests for {} stuck worker(s)",
                exhausted.len()
            );
            state.entries.retain(|entry| !exhausted.contains(&entry.id));
        }
        let next_wake = state
            .entries
            .iter()
            .map(|entry| entry.next_request_at)
            .min();
        drop(state);

        for context in contexts {
            context.request_interrupt_callback();
        }

        state = lock_state(&watchdog);
        if state.generation != generation || state.entries.is_empty() {
            continue;
        }
        if let Some(next_wake) = next_wake {
            let now = Instant::now();
            let wait = next_wake
                .saturating_duration_since(now)
                .min(MAX_WAIT);
            if !wait.is_zero() {
                let (new_state, _) = watchdog
                    .condvar
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|error| error.into_inner());
                state = new_state;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_initializes_idle() {
        let watchdog = watchdog();
        assert!(lock_state(&watchdog).entries.is_empty());
    }
}
