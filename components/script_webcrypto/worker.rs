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
//! The pool is shared by every realm in the process. Its queue is bounded; when
//! the queue is full or rejects a job, [`submit`] hands the job back to the
//! caller so the caller can fall back to running it on the script thread. Some
//! operations (notably key generation) still run on the script thread directly.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// The maximum number of jobs waiting for a worker. Running jobs are not
/// counted, so at most `MAX_QUEUED_JOBS + workers` jobs exist at once.
const MAX_QUEUED_JOBS: usize = 64;

/// Upper bound on the input bytes retained by queued jobs. A job whose weight
/// exceeds this budget is rejected; running jobs are not counted. Callers fall
/// back to the script thread when the queue rejects a job.
const MAX_QUEUED_JOB_BYTES: usize = 32 * 1024 * 1024;

/// A unit of work that runs on a WebCrypto worker thread.
pub(crate) type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct QueueState {
    queue: VecDeque<(Job, usize)>,
    queued_bytes: usize,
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

/// Submit a job to the WebCrypto worker pool.
///
/// Returns `Ok(())` if the job was queued for a worker. If the pool is not
/// available, `weight` exceeds the queued-input budget, or the bounded queue
/// (job count or queued-input bytes) is full, the job is returned to the
/// caller, which can then run it on the current thread.
pub(crate) fn submit(job: Job, weight: usize) -> Result<(), Job> {
    if weight > MAX_QUEUED_JOB_BYTES {
        return Err(job);
    }
    let Some(pool) = pool() else {
        return Err(job);
    };

    let mut state = pool
        .queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.queue.len() >= MAX_QUEUED_JOBS ||
        state.queued_bytes.saturating_add(weight) > MAX_QUEUED_JOB_BYTES
    {
        return Err(job);
    }
    state.queued_bytes = state.queued_bytes.saturating_add(weight);
    state.queue.push_back((job, weight));
    drop(state);
    pool.available.notify_one();
    Ok(())
}

fn worker_loop(pool: Arc<WorkerPool>) {
    loop {
        let job = {
            let mut state = pool
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if let Some((job, weight)) = state.queue.pop_front() {
                    state.queued_bytes = state.queued_bytes.saturating_sub(weight);
                    break job;
                }
                state = pool
                    .available
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };

        // Keep the worker alive even if one operation panics. The task that
        // submitted the job is responsible for settling its promise.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn job_runs_on_a_worker() {
        let (sender, receiver) = mpsc::channel();
        if submit(
            Box::new(move || {
                sender
                    .send(std::thread::current().name().map(str::to_owned))
                    .unwrap();
            }),
            0,
        )
        .is_err()
        {
            // A platform without worker threads falls back to the script thread.
            return;
        }
        let name = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(name.is_some_and(|name| name.starts_with("servo-webcrypto-")));
    }

    #[test]
    fn rejected_job_is_returned_to_caller() {
        // Fill the queue while workers are busy so a submission is rejected.
        // The test releases the workers before returning.
        let (gate_sender, gate_receiver) = mpsc::channel::<()>();
        let gate_receiver = Arc::new(Mutex::new(gate_receiver));
        let mut submitted = 0;
        for _ in 0..MAX_QUEUED_JOBS + 16 {
            let gate_receiver = gate_receiver.clone();
            let job: Job = Box::new(move || {
                let _ = gate_receiver.lock().unwrap().recv();
            });
            match submit(job, 0) {
                Ok(()) => submitted += 1,
                Err(_) => break,
            }
        }

        let (probe_sender, probe_receiver) = mpsc::channel();
        let probe_job: Job = Box::new(move || {
            let _ = probe_sender.send(());
        });
        if let Err(job) = submit(probe_job, 0) {
            // Rejected jobs are handed back so callers can run them.
            job();
            probe_receiver
                .recv_timeout(Duration::from_secs(1))
                .expect("returned job should be runnable by the caller");
        } else {
            assert_eq!(submitted, 0, "a full queue should reject the probe job");
        }
        drop(gate_sender);
    }

    #[test]
    fn job_over_byte_budget_is_rejected() {
        let job: Job = Box::new(|| {});
        assert!(submit(job, MAX_QUEUED_JOB_BYTES + 1).is_err());
    }
}
