/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use log::warn;
use net_traits::pub_domains::Site;
use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
use servo_base::id::{BrowsingContextId, WebViewId};
use servo_base::threadpool::ThreadPool;
use storage_traits::client_storage::{
    ClientStorageThreadHandle, ClientStorageThreadMessage, StorageKey, StorageProxyMap, StorageType,
};
use storage_traits::webstorage_thread::WebStorageArea;
use vedro::{ClientStorageError, RegistryEngine, Shed, SqliteEngine};

use crate::DataDirectory;

/// Maximum number of concurrent directory walks started by `estimate()`.
const MAX_ACTIVE_ESTIMATE_JOBS: usize = 4;

/// Upper bound on how long shutdown waits for in-flight estimate jobs.
const ESTIMATE_EXIT_TIMEOUT: Duration = Duration::from_secs(5);

pub trait ClientStorageThreadFactory {
    fn new(storage_directory: &DataDirectory) -> Self;
}

impl ClientStorageThreadFactory for ClientStorageThreadHandle {
    fn new(storage_directory: &DataDirectory) -> ClientStorageThreadHandle {
        let (generic_sender, generic_receiver) = generic_channel::channel().unwrap();
        let storage_directory = storage_directory.subdirectory("client-storage-v1");
        std::fs::create_dir_all(&storage_directory)
            .expect("Failed to create ClientStorage storage directory");
        let sender_clone = generic_sender.clone();
        thread::Builder::new()
            .name("ClientStorageThread".to_owned())
            .spawn(move || {
                let engine = SqliteEngine::new(storage_directory.clone()).unwrap_or_else(|error| {
                    warn!("Failed to initialize ClientStorage engine into storage dir: {error:?}");
                    SqliteEngine::memory(storage_directory).unwrap()
                });
                ClientStorageThread::new(sender_clone, generic_receiver, engine).start();
            })
            .expect("Thread spawning failed");

        ClientStorageThreadHandle::new(generic_sender)
    }
}

#[derive(Default)]
struct ActiveEstimateJobs {
    count: Mutex<usize>,
    done: Condvar,
}

impl ActiveEstimateJobs {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn try_guard(self: &Arc<Self>) -> Option<ActiveEstimateJobGuard> {
        let mut count = self.count.lock().unwrap_or_else(|error| error.into_inner());
        if *count >= MAX_ACTIVE_ESTIMATE_JOBS {
            return None;
        }
        *count += 1;
        Some(ActiveEstimateJobGuard(self.clone()))
    }

    fn wait_timeout(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut count = self.count.lock().unwrap_or_else(|error| error.into_inner());
        while *count > 0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, result) = self
                .done
                .wait_timeout(count, deadline - now)
                .unwrap_or_else(|error| error.into_inner());
            count = next;
            if result.timed_out() && *count > 0 {
                return false;
            }
        }
        true
    }
}

struct ActiveEstimateJobGuard(Arc<ActiveEstimateJobs>);

impl Drop for ActiveEstimateJobGuard {
    fn drop(&mut self) {
        let mut count = self.0.count.lock().unwrap_or_else(|error| error.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.0.done.notify_all();
        }
    }
}

struct ClientStorageThread<E: RegistryEngine> {
    receiver: GenericReceiver<ClientStorageThreadMessage>,
    sender: GenericSender<ClientStorageThreadMessage>,
    engine: E,
    worker_pool: Arc<ThreadPool>,
    active_estimates: Arc<ActiveEstimateJobs>,
}

/// <https://storage.spec.whatwg.org/#obtain-a-storage-bottle-map>
/// Steps 1-3: select the storage shed for `storage_type`.
fn storage_shed<E>(
    storage_type: StorageType,
    webview: Option<WebViewId>,
) -> Result<Shed, ClientStorageError<E>> {
    // Step 1. Let shed be null.
    match storage_type {
        // Step 2. If type is "local", then set shed to the user agent’s storage shed.
        StorageType::Local => Ok(Shed::Local),
        StorageType::Session => {
            // Step 3: Otherwise:
            // Step 3.1: Assert: type is "session".
            let Some(webview) = webview else {
                debug_assert!(false, "Session storage is only available on Window.");
                return Err(ClientStorageError::SessionStorageRequiresWindow);
            };

            // Step 3.2: Set shed to environment’s global object’s associated Document’s
            // node navigable’s traversable navigable’s storage shed.
            // Note: using the browsing context of the webview as the traversable navigable.
            Ok(Shed::Session(
                Into::<BrowsingContextId>::into(webview).to_string(),
            ))
        },
    }
}

/// The origin used by the registry engine for "obtain a local storage shelf".
///
/// Storage is unavailable for opaque origins, see
/// <https://storage.spec.whatwg.org/#obtain-a-storage-key>.
fn local_storage_origin(area: &WebStorageArea) -> Result<String, String> {
    let origin = StorageKey::new(area.origin.clone())
        .ok_or_else(|| "Storage is unavailable for opaque origins".to_owned())?
        .serialize();
    match &area.top_level_site {
        // Preserve the shelf names of existing first-party profiles.
        None => Ok(origin),
        Some(Site::Tuple { scheme, host }) => Ok(format!("partition {scheme}://{host} {origin}")),
        Some(Site::Opaque(_)) => {
            Err("An opaque top-level site has no persistent storage key".into())
        },
    }
}

impl<E> ClientStorageThread<E>
where
    E: RegistryEngine,
{
    pub fn new(
        sender: GenericSender<ClientStorageThreadMessage>,
        receiver: GenericReceiver<ClientStorageThreadMessage>,
        engine: E,
    ) -> ClientStorageThread<E> {
        ClientStorageThread {
            sender,
            receiver,
            engine,
            worker_pool: ThreadPool::global(),
            active_estimates: ActiveEstimateJobs::new(),
        }
    }

    pub fn start(mut self) {
        let exit_sender = loop {
            let Ok(message) = self.receiver.recv() else {
                if !self.active_estimates.wait_timeout(ESTIMATE_EXIT_TIMEOUT) {
                    warn!("Timed out waiting for client storage estimate jobs");
                }
                break None;
            };
            match message {
                ClientStorageThreadMessage::ObtainBottleMap {
                    storage_type,
                    storage_identifier,
                    webview,
                    origin,
                    sender,
                } => {
                    let result = local_storage_origin(&origin).and_then(|key| {
                        storage_shed(storage_type, webview)
                            .and_then(|shed| {
                                self.engine.obtain_a_storage_bottle_map(
                                    shed,
                                    storage_identifier,
                                    &key,
                                )
                            })
                            // <https://storage.spec.whatwg.org/#obtain-a-storage-bottle-map>
                            // Step 8. Let proxyMap be a new storage proxy map whose backing map is
                            // bottle’s map.
                            // Step 9. Append proxyMap to bottle’s proxy map reference set.
                            // Step 10. Return proxyMap.
                            .map(|bottle_id| StorageProxyMap {
                                bottle_id,
                                handle: ClientStorageThreadHandle::new(self.sender.clone()),
                            })
                            .map_err(|e| format!("{e:?}"))
                    });
                    let _ = sender.send(result);
                },
                ClientStorageThreadMessage::ListDatabases { bottle_id, sender } => {
                    let _ = sender.send(
                        self.engine
                            .databases(bottle_id)
                            .map_err(|e| format!("{e:?}")),
                    );
                },
                ClientStorageThreadMessage::CreateDatabase {
                    bottle_id,
                    name,
                    sender,
                } => {
                    let result = self.engine.create_database(bottle_id, name);
                    let _ = sender.send(result.map_err(|e| format!("{:?}", e)));
                },
                ClientStorageThreadMessage::DeleteDatabase {
                    bottle_id,
                    name,
                    sender,
                } => {
                    let result = self.engine.delete_database(bottle_id, name);
                    let _ = sender.send(result.map_err(|e| format!("{:?}", e)));
                },
                ClientStorageThreadMessage::Persisted { origin, sender } => {
                    let result = local_storage_origin(&origin)
                        .and_then(|origin| self.engine.persisted(&origin));
                    let _ = sender.send(result);
                },
                ClientStorageThreadMessage::Persist {
                    origin,
                    permission_granted,
                    sender,
                } => {
                    let result = local_storage_origin(&origin)
                        .and_then(|origin| self.engine.persist(&origin, permission_granted));
                    let _ = sender.send(result);
                },
                ClientStorageThreadMessage::Estimate { origin, sender } => {
                    let prepared = local_storage_origin(&origin)
                        .and_then(|origin| self.engine.prepare_estimate(&origin));
                    match prepared {
                        Ok((job, quota)) => {
                            // Directory traversal can involve many files; keep it
                            // off the storage message loop while the snapshot of
                            // database ids and quota stays coherent. Limit
                            // concurrent walks and bound shutdown waits so a slow
                            // or malicious origin cannot exhaust the process or
                            // block shutdown indefinitely.
                            let Some(guard) = self.active_estimates.try_guard() else {
                                let _ = sender.send(Err(
                                    "Too many concurrent storage estimate jobs".to_owned(),
                                ));
                                continue;
                            };
                            self.worker_pool.spawn(move || {
                                let _guard = guard;
                                let result = job.usage().map(|usage| (usage, quota));
                                let _ = sender.send(result);
                            });
                        },
                        Err(error) => {
                            let _ = sender.send(Err(error));
                        },
                    }
                },
                ClientStorageThreadMessage::Exit(sender) => {
                    if !self.active_estimates.wait_timeout(ESTIMATE_EXIT_TIMEOUT) {
                        warn!("Timed out waiting for client storage estimate jobs");
                    }
                    break Some(sender);
                },
            }
        };
        // Drop the engine and its open SQLite handles before acknowledging
        // shutdown, so callers can remove the storage directory immediately.
        drop(self);
        if let Some(sender) = exit_sender {
            let _ = sender.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use servo_base::generic_channel;

    use super::{
        ActiveEstimateJobs, ClientStorageThreadFactory, ClientStorageThreadHandle,
        ClientStorageThreadMessage, MAX_ACTIVE_ESTIMATE_JOBS,
    };
    use crate::DataDirectory;

    /// <https://github.com/servo/servo/issues/49656>
    #[test]
    fn test_temporary_storage_directory_removed_on_drop() {
        let storage_directory = DataDirectory::temporary_with_fallback(None);
        let directory = storage_directory.path();
        let handle =
            <ClientStorageThreadHandle as ClientStorageThreadFactory>::new(&storage_directory);

        // Shut the thread down the way the constellation does before Servo
        // drops its data directories: send Exit and wait for the reply.
        // Dropping the handle alone doesn't stop the thread, which keeps a
        // sender of its own, so it could still be creating its files.
        let (sender, receiver) = generic_channel::channel().unwrap();
        handle
            .send(ClientStorageThreadMessage::Exit(sender))
            .unwrap();
        assert!(
            receiver
                .try_recv_timeout(std::time::Duration::from_secs(10))
                .is_ok(),
            "client storage thread did not exit"
        );

        drop(storage_directory);
        assert!(matches!(fs::read_dir(directory), std::io::Result::Err(_)));
    }

    #[test]
    fn exit_wait_tracks_active_estimate_jobs() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let active = ActiveEstimateJobs::new();
        let guard = active.try_guard().unwrap();
        let active_for_waiter = active.clone();
        let finished = std::sync::Arc::new(AtomicBool::new(false));
        let finished_for_waiter = finished.clone();
        let (started_sender, started_receiver) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            started_sender.send(()).unwrap();
            assert!(active_for_waiter.wait_timeout(std::time::Duration::from_secs(5)));
            finished_for_waiter.store(true, Ordering::SeqCst);
        });

        started_receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(!finished.load(Ordering::SeqCst));
        drop(guard);
        waiter.join().unwrap();
        assert!(finished.load(Ordering::SeqCst));
    }

    #[test]
    fn estimate_jobs_over_limit_are_rejected() {
        let active = ActiveEstimateJobs::new();
        let guards: Vec<_> = (0..MAX_ACTIVE_ESTIMATE_JOBS)
            .map(|_| active.try_guard().expect("guard under limit"))
            .collect();
        assert!(active.try_guard().is_none());
        drop(guards);
        assert!(active.try_guard().is_some());
    }

    #[test]
    fn exit_wait_timeout_reports_stalled_estimate() {
        let active = ActiveEstimateJobs::new();
        let _guard = active.try_guard().unwrap();
        assert!(!active.wait_timeout(std::time::Duration::from_millis(50)));
    }
}
