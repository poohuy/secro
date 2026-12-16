/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A bounded worker pool for CPU-heavy WebCrypto operations.
//!
//! WebCrypto methods are specified to perform their work in parallel and settle
//! their promise on the crypto task source. Running an RSA, PBKDF2 or Argon2
//! operation on the script thread blocks unrelated tasks, so eligible work is
//! submitted here and the completion is posted back to the script thread.
//!
//! The pool is shared by every realm in the process. Queued, running, and
//! settling jobs all charge one bounded reservation budget. When the budget is
//! exhausted or a worker thread cannot be started, [`submit`] rejects the job
//! and drops it; callers must fail the operation asynchronously instead of
//! running it on the script thread.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use log::error;
use servo_base::panic_hook::PanicHookSuppressionGuard;

/// The maximum number of outstanding jobs, including queued, running, and jobs
/// waiting for their settlement task to run.
const MAX_OUTSTANDING_JOBS: usize = 64;

/// Upper bound on the total weighted cost retained by outstanding jobs. The
/// weight includes input buffers, key data, and estimated CPU/memory work.
/// Jobs whose weight exceeds this budget are rejected.
pub(crate) const MAX_JOB_BYTES: usize = 32 * 1024 * 1024;

/// A unit of work that runs on a WebCrypto worker thread.
///
/// The [`JobPermit`] keeps the reservation charged until the caller drops it
/// after settling the operation. A settlement task should capture the permit so
/// completed results cannot bypass the outstanding-job budget.
pub(crate) type Job = Box<dyn FnOnce(JobPermit) + Send + 'static>;

/// Reservation token for one queued or running WebCrypto job.
pub(crate) struct JobPermit {
    pool: Arc<WorkerPool>,
    weight: usize,
}

impl Drop for JobPermit {
    fn drop(&mut self) {
        let mut state = self
            .pool
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.outstanding_jobs = state.outstanding_jobs.saturating_sub(1);
        state.outstanding_bytes = state.outstanding_bytes.saturating_sub(self.weight);
    }
}

#[derive(Default)]
struct QueueState {
    queue: VecDeque<(Job, usize)>,
    outstanding_jobs: usize,
    outstanding_bytes: usize,
}

struct WorkerPool {
    queue: Mutex<QueueState>,
    available: Condvar,
}

static POOL: OnceLock<Option<Arc<WorkerPool>>> = OnceLock::new();
static NEXT_WORKER: AtomicUsize = AtomicUsize::new(0);

fn pool() -> Option<Arc<WorkerPool>> {
    POOL.get_or_init(|| {
        let worker_count = std::thread::available_parallelism()
            .map(|parallelism| parallelism.get())
            .unwrap_or(1)
            .clamp(1, 4);
        let pool = Arc::new(WorkerPool {
            queue: Mutex::new(QueueState::default()),
            available: Condvar::new(),
        });

        let mut started = 0;
        for _ in 0..worker_count {
            let worker_pool = pool.clone();
            let index = NEXT_WORKER.fetch_add(1, Ordering::Relaxed);
            let spawn = std::thread::Builder::new()
                .name(format!("servo-webcrypto-{index}"))
                .spawn(move || worker_loop(worker_pool));
            if spawn.is_ok() {
                started += 1;
            }
        }

        if started == 0 {
            None
        } else {
            Some(pool)
        }
    })
    .clone()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SubmitError {
    /// The single job's weight exceeds the entire byte budget.
    JobTooLarge,
    /// No worker thread could be started for the shared pool.
    PoolUnavailable,
    /// The maximum number of outstanding jobs is already reached.
    QueueFull,
    /// The outstanding byte budget cannot accommodate this job.
    BudgetExhausted,
}

/// Submit a job to the WebCrypto worker pool.
///
/// Returns `Ok(())` if the job was accepted and charged against the bounded
/// outstanding-job budget. If the pool is not available, the job is already
/// over budget, the bounded queue is full, or the byte budget is exhausted, the
/// job is dropped and an error describing why is returned. Callers must reject
/// the associated operation rather than running it inline on the script thread.
pub(crate) fn submit(job: Job, weight: usize) -> Result<(), SubmitError> {
    if weight > MAX_JOB_BYTES {
        return Err(SubmitError::JobTooLarge);
    }
    let Some(pool) = pool() else {
        return Err(SubmitError::PoolUnavailable);
    };

    let mut state = pool
        .queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.outstanding_jobs >= MAX_OUTSTANDING_JOBS {
        return Err(SubmitError::QueueFull);
    }
    if state.outstanding_bytes.saturating_add(weight) > MAX_JOB_BYTES {
        return Err(SubmitError::BudgetExhausted);
    }
    state.outstanding_jobs += 1;
    state.outstanding_bytes = state.outstanding_bytes.saturating_add(weight);
    state.queue.push_back((job, weight));
    drop(state);
    pool.available.notify_one();
    Ok(())
}

/// Extract a printable message from a panic payload.
pub(crate) fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "unknown panic payload"
    }
}

fn worker_loop(pool: Arc<WorkerPool>) {
    // A panic inside a crypto operation is caught by
    // `SubtleCrypto::run_worker_operation` and turned into a rejected promise.
    // This outer catch keeps the worker thread alive if a job panics outside
    // that inner boundary (for example while queueing its settlement task); the
    // panic is logged, the permit is released during unwinding, but the promise
    // may remain unsettled. Suppress the embedder's hard-fail panic hook on this
    // thread so the process is not aborted while unwinding.
    let _panic_hook_guard = PanicHookSuppressionGuard::new();
    loop {
        let (job, weight) = {
            let mut state = pool
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if let Some(entry) = state.queue.pop_front() {
                    break entry;
                }
                state = pool
                    .available
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };

        let permit = JobPermit {
            pool: pool.clone(),
            weight,
        };
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || job(permit)))
        {
            error!(
                "WebCrypto worker job panicked outside promise settlement: {}",
                panic_payload_message(&*payload)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
        let guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        wait_for_pool_idle();
        guard
    }

    fn wait_for_pool_idle() {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let idle = pool().is_none_or(|pool| {
                let state = pool
                    .queue
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.outstanding_jobs == 0 && state.queue.is_empty()
            });
            if idle {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("WebCrypto worker pool did not become idle");
    }

    #[test]
    fn job_runs_on_a_worker() {
        let _guard = lock_tests();
        let (sender, receiver) = mpsc::channel();
        if submit(
            Box::new(move |_permit| {
                sender
                    .send(std::thread::current().name().map(str::to_owned))
                    .unwrap();
            }),
            0,
        )
        .is_err()
        {
            // A platform without worker threads rejects the job.
            return;
        }
        let name = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(name.is_some_and(|name| name.starts_with("servo-webcrypto-")));
        wait_for_pool_idle();
    }

    #[test]
    fn oversized_job_is_rejected_without_running() {
        let _guard = lock_tests();
        let ran = Arc::new(AtomicBool::new(false));
        let ran_for_job = ran.clone();
        let job: Job = Box::new(move |_permit| {
            ran_for_job.store(true, Ordering::SeqCst);
        });
        assert_eq!(submit(job, MAX_JOB_BYTES + 1), Err(SubmitError::JobTooLarge));
        assert!(!ran.load(Ordering::SeqCst));
    }

    #[test]
    fn saturated_weight_is_rejected() {
        let _guard = lock_tests();
        assert_eq!(
            submit(Box::new(|_permit| {}), usize::MAX),
            Err(SubmitError::JobTooLarge)
        );
    }

    #[test]
    fn jobs_run_with_panic_hook_suppression() {
        let _guard = lock_tests();
        let (sender, receiver) = mpsc::channel();
        let job: Job = Box::new(move |_permit| {
            let _ = sender.send(servo_base::panic_hook::should_panic_hook_suppress_termination());
        });
        if submit(job, 0).is_err() {
            // Worker threads are unavailable on this platform.
            return;
        }
        assert!(receiver.recv_timeout(Duration::from_secs(5)).unwrap());
        assert!(!servo_base::panic_hook::should_panic_hook_suppress_termination());
        wait_for_pool_idle();
    }

    #[test]
    fn full_queue_rejects_job_without_running_it() {
        let _guard = lock_tests();
        // Fill the queue while workers are busy so a submission is rejected.
        // The test releases the workers before returning.
        let (gate_sender, gate_receiver) = mpsc::channel::<()>();
        let gate_receiver = Arc::new(Mutex::new(gate_receiver));
        let mut submitted = 0;
        for _ in 0..MAX_OUTSTANDING_JOBS + 16 {
            let gate_receiver = gate_receiver.clone();
            let job: Job = Box::new(move |_permit| {
                let _ = gate_receiver.lock().unwrap().recv();
            });
            match submit(job, 0) {
                Ok(()) => submitted += 1,
                Err(_) => break,
            }
        }
        if submitted == 0 {
            // Worker threads are unavailable; submit already rejected safely.
            return;
        }

        let (probe_sender, probe_receiver) = mpsc::channel();
        let probe_job: Job = Box::new(move |_permit| {
            let _ = probe_sender.send(());
        });
        assert_eq!(submit(probe_job, 0), Err(SubmitError::QueueFull));
        assert_eq!(submitted, MAX_OUTSTANDING_JOBS);
        assert!(probe_receiver.try_recv().is_err());
        drop(gate_sender);
        wait_for_pool_idle();
    }

    #[test]
    fn permit_keeps_reservation_charged_until_dropped() {
        let _guard = lock_tests();
        let (ready_sender, ready_receiver) = mpsc::channel();
        let held = Arc::new(Mutex::new(None::<JobPermit>));
        let held_for_job = held.clone();
        let job: Job = Box::new(move |permit| {
            *held_for_job.lock().unwrap() = Some(permit);
            let _ = ready_sender.send(());
        });
        if submit(job, MAX_JOB_BYTES).is_err() {
            return;
        }
        ready_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("permit-holding job should run");

        // The worker job has returned, but its settlement reservation is still
        // charged because the permit has not been dropped.
        assert_eq!(
            submit(Box::new(|_permit| {}), 1),
            Err(SubmitError::BudgetExhausted)
        );

        drop(held.lock().unwrap().take());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut released = false;
        while Instant::now() < deadline {
            if submit(Box::new(|_permit| {}), 1).is_ok() {
                released = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(released, "dropping a permit must release its reservation");
        wait_for_pool_idle();
    }

    #[test]
    fn panic_payload_message_extracts_text() {
        let static_message: Box<dyn std::any::Any + Send> = Box::new("static panic");
        let owned_message: Box<dyn std::any::Any + Send> = Box::new(String::from("owned panic"));
        let other_message: Box<dyn std::any::Any + Send> = Box::new(42usize);
        assert_eq!(panic_payload_message(&*static_message), "static panic");
        assert_eq!(panic_payload_message(&*owned_message), "owned panic");
        assert_eq!(panic_payload_message(&*other_message), "unknown panic payload");
    }

    #[test]
    fn panicking_job_releases_reservation() {
        let _guard = lock_tests();
        let job: Job = Box::new(move |_permit| {
            panic!("intentional WebCrypto worker panic");
        });
        if submit(job, MAX_JOB_BYTES).is_err() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut released = false;
        while Instant::now() < deadline {
            if submit(Box::new(|_permit| {}), 1).is_ok() {
                released = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(released, "panicking job must release its reservation");
        wait_for_pool_idle();
    }
}
