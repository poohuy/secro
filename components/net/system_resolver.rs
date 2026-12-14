/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Run the platform resolver in a child that can be stopped independently of the browser.

use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use servo_system_resolver::{Answer, MAX_FRAME, WireAnswer, WorkerRequest};
pub use servo_system_resolver::{WORKER_ARGUMENT, run_worker};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{OwnedSemaphorePermit, SemaphorePermit, oneshot};

const MAX_IDLE_WORKERS: usize = 4;
const IDLE_TIMEOUT: Duration = Duration::from_secs(15);

static ENABLED: AtomicBool = AtomicBool::new(false);
static IDLE: Mutex<Vec<oneshot::Sender<Query>>> = Mutex::new(Vec::new());

/// Call only from an executable which dispatches [`WORKER_ARGUMENT`] to [`run_worker`].
pub fn enable_for_current_executable() {
    ENABLED.store(true, Ordering::Relaxed);
}

pub(super) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

type LookupPermits = (OwnedSemaphorePermit, SemaphorePermit<'static>);

struct Query {
    request: WorkerRequest,
    port: u16,
    reply: oneshot::Sender<io::Result<Answer>>,
    permits: LookupPermits,
}

struct Worker {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
}

impl Worker {
    fn start(mut command: Command) -> io::Result<Self> {
        #[cfg(windows)]
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        let mut child = command
            .arg(WORKER_ARGUMENT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let input = child.stdin.take().expect("piped resolver stdin");
        let output = child.stdout.take().expect("piped resolver stdout");
        Ok(Self {
            child,
            input,
            output,
        })
    }

    async fn query(&mut self, request: &WorkerRequest) -> io::Result<Option<WireAnswer>> {
        self.input.write_all(&request.encode()).await?;
        self.input.flush().await?;
        let length = self.output.read_u16().await? as usize;
        let mut buffer = [0; MAX_FRAME];
        let frame = buffer
            .get_mut(..length)
            .ok_or_else(|| io::Error::other("invalid resolver reply length"))?;
        self.output.read_exact(frame).await?;
        let (answer, remaining) = postcard::take_from_bytes(frame).map_err(io::Error::other)?;
        if !remaining.is_empty() {
            return Err(io::Error::other("invalid resolver reply"));
        }
        Ok(answer)
    }

    async fn reap(mut self) {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}

async fn serve(mut query: Query, command: io::Result<Command>) {
    if query.reply.is_closed() {
        return;
    }
    let mut worker = match command.and_then(Worker::start) {
        Ok(worker) => worker,
        Err(error) => {
            let _ = query.reply.send(Err(error));
            return;
        },
    };
    loop {
        let result = tokio::select! {
            biased;
            _ = query.reply.closed() => { worker.reap().await; return; },
            result = worker.query(&query.request) => result,
        };
        let answer = match result {
            Ok(Some(answer)) => answer.into_answer(query.port),
            Ok(None) => Err(io::Error::other("system address lookup failed")),
            Err(error) => {
                worker.reap().await;
                let _ = query.reply.send(Err(error));
                return;
            },
        };
        let _ = query.reply.send(answer);
        drop(query.request);
        let (next, mut pending) = oneshot::channel();
        let reusable = {
            let mut idle = IDLE.lock();
            idle.retain(|entry| !entry.is_closed());
            if idle.len() < MAX_IDLE_WORKERS {
                idle.push(next);
                true
            } else {
                false
            }
        };
        if !reusable {
            worker.reap().await;
            return;
        }
        drop(query.permits);
        if let Ok(Ok(next)) = tokio::time::timeout(IDLE_TIMEOUT, &mut pending).await {
            query = next;
            continue;
        }
        pending.close();
        if let Ok(next) = pending.try_recv() {
            query = next;
            continue;
        }
        worker.reap().await;
        return;
    }
}

pub(super) async fn lookup(host: String, port: u16, permits: LookupPermits) -> io::Result<Answer> {
    let request = WorkerRequest::new(host)?;
    let (reply, answer) = oneshot::channel();
    let mut query = Query {
        request,
        port,
        reply,
        permits,
    };
    loop {
        let available = IDLE.lock().pop();
        if let Some(worker) = available {
            match worker.send(query) {
                Ok(()) => break,
                Err(unsent) => {
                    query = unsent;
                    continue;
                },
            }
        }
        #[cfg(target_os = "linux")]
        let executable = Ok(PathBuf::from("/proc/self/exe"));
        #[cfg(not(target_os = "linux"))]
        let executable: io::Result<PathBuf> = std::env::current_exe();
        tokio::spawn(serve(query, executable.map(Command::new)));
        break;
    }
    answer.await.map_err(io::Error::other)?
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_reaps_a_stalled_resolver_before_releasing_its_permits() {
        use std::sync::Arc;

        use tokio::sync::Semaphore;

        static GLOBAL: Semaphore = Semaphore::const_new(1);
        let view = Arc::new(Semaphore::new(1));
        let permits = (
            view.clone().acquire_owned().await.unwrap(),
            GLOBAL.acquire().await.unwrap(),
        );
        let (reply, answer) = oneshot::channel();
        let query = Query {
            request: WorkerRequest::new("localhost".into()).unwrap(),
            port: 443,
            reply,
            permits,
        };
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let mut stalled = Command::new("/bin/sh");
        stalled
            .args(["-c", r#"printf '%s' "$$" > "$0"; exec /bin/sleep 30"#])
            .arg(&marker);
        let supervisor = tokio::spawn(serve(query, Ok(stalled)));
        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(s) = tokio::fs::read_to_string(&marker).await
                    && let Ok(pid) = s.parse::<libc::pid_t>()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(view.available_permits(), 0);
        assert_eq!(GLOBAL.available_permits(), 0);
        drop(answer);
        tokio::time::timeout(Duration::from_secs(5), supervisor)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(view.available_permits(), 1);
        assert_eq!(GLOBAL.available_permits(), 1);
        #[expect(unsafe_code)]
        // SAFETY: this queries only the child PID just recorded; a null status is permitted.
        let waited = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(waited, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}
