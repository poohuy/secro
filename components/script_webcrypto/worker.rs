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
//! the queue is full or a worker cannot be started, [`submit`] hands the job
//! back to the caller so the caller can fall back to running it on the script
//! thread without blocking on the pool.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// The maximum number of jobs waiting for a worker. Running jobs are not
/// counted, so at most `MAX_QUEUED_JOBS + workers` jobs exist at once.
const MAX_QUEUED_JOBS: usize = 64;

/// A unit of work that runs on a WebCrypto worker thread.
pub(crate) type Job = Box<dyn FnOnce() + Send + 'static>;

struct WorkerPool {
    queue: Mutex<VecDeque<Job>>,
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
            queue: Mutex::new(VecDeque::new()),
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
/// available or its bounded queue is full, the job is returned to the caller,
/// which can then run it on the current thread.
pub(crate) fn submit(job: Job) -> Result<(), Job> {
    let Some(pool) = pool() else {
        return Err(job);
    };

    let mut queue = pool
        .queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if queue.len() >= MAX_QUEUED_JOBS {
        return Err(job);
    }
    queue.push_back(job);
    drop(queue);
    pool.available.notify_one();
    Ok(())
}

fn worker_loop(pool: Arc<WorkerPool>) {
    loop {
        let job = {
            let mut queue = pool
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if let Some(job) = queue.pop_front() {
                    break job;
                }
                queue = pool
                    .available
                    .wait(queue)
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
        if submit(Box::new(move || {
            sender
                .send(std::thread::current().name().map(str::to_owned))
                .unwrap();
        }))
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
        let mut rejected = false;
        for _ in 0..MAX_QUEUED_JOBS + 16 {
            let gate_receiver = gate_receiver.clone();
            let job: Job = Box::new(move || {
                let _ = gate_receiver.lock().unwrap().recv();
            });
            match submit(job) {
                Ok(()) => submitted += 1,
                Err(job) => {
                    // Rejected jobs are handed back so callers can run them.
                    drop(job);
                    rejected = true;
                    break;
                },
            }
        }
        drop(gate_sender);
        assert!(submitted == 0 || rejected);
    }
}
