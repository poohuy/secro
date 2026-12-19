/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod engines;

use std::borrow::ToOwned;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::thread;

use log::{debug, error, trace, warn};
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use malloc_size_of_derive::MallocSizeOf;
use profile_traits::generic_callback::GenericCallback;
use profile_traits::mem::{
    ProcessReports, ProfilerChan as MemProfilerChan, Report, ReportKind, perform_memory_report,
};
use profile_traits::path;
use rusqlite::Error as RusqliteError;
use rustc_hash::{FxHashMap, FxHashSet};
use servo_base::generic_channel::{self, GenericReceiver, GenericSender, ReceiveError};
use servo_base::id::PipelineId;
use servo_base::threadpool::ThreadPool;
use storage_traits::client_storage::{
    ClientStorageThreadHandle, StorageIdentifier, StorageProxyMap,
};
use storage_traits::indexeddb::{
    AsyncOperation, AsyncSchemaOperation, BackendError, BackendResult, ConnectionMsg,
    CreateObjectResult, DatabaseInfo, DbResult, IndexedDBCommand, IndexedDBIndex,
    IndexedDBObjectStore, IndexedDBThreadMsg, IndexedDBTxnMode, KeyPath, SyncOperation,
    TxnCompleteMsg,
};
use storage_traits::webstorage_thread::WebStorageArea;
use uuid::Uuid;

use crate::indexeddb::engines::{KvsEngine, KvsOperation, KvsTransaction, SqliteEngine};
use crate::shared::is_sqlite_disk_full_error;

pub trait IndexedDBThreadFactory {
    fn new(
        client: ClientStorageThreadHandle,
        mem_profiler_chan: MemProfilerChan,
        reporter_name: String,
    ) -> Self;
}

impl IndexedDBThreadFactory for GenericSender<IndexedDBCommand> {
    fn new(
        client: ClientStorageThreadHandle,
        mem_profiler_chan: MemProfilerChan,
        reporter_name: String,
    ) -> GenericSender<IndexedDBCommand> {
        let (chan, port) = generic_channel::channel().unwrap();
        let chan2 = chan.clone();

        let manager_sender = chan.clone();

        thread::Builder::new()
            .name("IndexedDBManager".to_owned())
            .spawn(move || {
                mem_profiler_chan.run_with_memory_reporting(
                    || IndexedDBManager::new(port, manager_sender, client).start(),
                    reporter_name,
                    chan2,
                    IndexedDBCommand::CollectMemoryReport,
                );
            })
            .expect("Thread spawning failed");

        chan
    }
}

/// A key used to track databases.
#[derive(Clone, Debug, Eq, Hash, MallocSizeOf, PartialEq)]
pub struct IndexedDBDescription {
    pub origin: WebStorageArea,
    pub name: String,
}

#[derive(MallocSizeOf)]
struct KeyGeneratorSnapshot {
    // Mirrors IndexedDB's "key generator current number" for rollback on abort.
    // https://w3c.github.io/IndexedDB/#key-generator-current-number
    // Backed by i64 so we can represent the IndexedDB-mandated range.
    store_name: String,
    current_number: i64,
}

struct PendingCommitCallback {
    callback: GenericCallback<TxnCompleteMsg>,
    origin: WebStorageArea,
    db_name: String,
}

impl MallocSizeOf for PendingCommitCallback {
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        self.callback.size_of(ops) + self.origin.size_of(ops) + self.db_name.size_of(ops)
    }
}

#[derive(MallocSizeOf)]
struct TxnScopeStore {
    name: String,
    key_generator_snapshot: Option<KeyGeneratorSnapshot>,
}

#[derive(MallocSizeOf)]
struct TxnInfo {
    owner: PipelineId,
    /// Connection that created this transaction, when it is not an upgrade
    /// transaction. Used to wait for/abort a closing connection's transactions.
    connection: Option<Uuid>,
    created_seq: u64,
    mode: IndexedDBTxnMode,
    scope: Vec<TxnScopeStore>,
    scope_names: FxHashSet<String>,
    live: bool,
    /// The owning pipeline was revoked, so script will never send
    /// `TransactionFinished` for this transaction.
    owner_revoked: bool,
    /// Whether the backend has started processing this transaction's first batch.
    started: bool,
    /// Whether the backend committed this transaction successfully.
    committed: bool,
}

#[derive(MallocSizeOf)]
struct IndexedDBEnvironment<E: KvsEngine> {
    engine: E,
    manager_sender: GenericSender<IndexedDBCommand>,
    transactions: FxHashMap<u64, KvsTransaction>,
    next_created_seq: u64,
    txn_info: FxHashMap<u64, TxnInfo>,
    queued_readwrite: VecDeque<u64>,
    queued_readonly: VecDeque<u64>,
    // Fast membership checks + de-dup for queued_*.
    queued_readwrite_set: FxHashSet<u64>,
    queued_readonly_set: FxHashSet<u64>,
    running_readwrite: Option<u64>,
    running_readonly: HashSet<u64>,
    handled_next_unhandled_request_id: FxHashMap<u64, u64>,
    handled_pending: FxHashMap<u64, HashSet<u64>>,
    pending_commit_callbacks: FxHashMap<u64, Vec<PendingCommitCallback>>,
    pending_abort_callbacks: FxHashMap<u64, Vec<GenericCallback<TxnCompleteMsg>>>,
    /// Transactions paused after `CreateIndex` while script extracts index keys
    /// from existing records and sends a `PopulateIndex` operation.
    awaiting_index_backfill: FxHashSet<u64>,
    /// Write/versionchange transaction currently owning the open SQLite
    /// transaction. Other write transactions wait until it commits or aborts.
    active_write_txn: Option<u64>,
    /// Transactions whose `TransactionFinished` arrived while an engine batch
    /// was still running; cleaned up at `EngineTxnBatchComplete`.
    pending_finish_transactions: FxHashSet<u64>,
    /// Set when the manager is shutting down; prevents starting new batches.
    shutting_down: bool,
}

impl<E: KvsEngine> IndexedDBEnvironment<E> {
    fn new(engine: E, manager_sender: GenericSender<IndexedDBCommand>) -> IndexedDBEnvironment<E> {
        IndexedDBEnvironment {
            engine,
            manager_sender,
            transactions: FxHashMap::default(),
            next_created_seq: 0,
            txn_info: FxHashMap::default(),
            queued_readwrite: VecDeque::new(),
            queued_readonly: VecDeque::new(),
            queued_readwrite_set: FxHashSet::default(),
            queued_readonly_set: FxHashSet::default(),
            running_readwrite: None,
            running_readonly: HashSet::new(),
            handled_next_unhandled_request_id: FxHashMap::default(),
            handled_pending: FxHashMap::default(),
            pending_commit_callbacks: FxHashMap::default(),
            pending_abort_callbacks: FxHashMap::default(),
            awaiting_index_backfill: FxHashSet::default(),
            active_write_txn: None,
            pending_finish_transactions: FxHashSet::default(),
            shutting_down: false,
        }
    }

    fn register_transaction(
        &mut self,
        owner: PipelineId,
        txn: u64,
        mode: IndexedDBTxnMode,
        scope: Vec<String>,
    ) {
        if self.txn_info.contains_key(&txn) {
            return;
        }
        let scope_names: FxHashSet<String> = scope.into_iter().collect();
        let scope: Vec<TxnScopeStore> = scope_names
            .iter()
            .map(|store_name| {
                let key_generator_snapshot = if mode == IndexedDBTxnMode::Readwrite {
                    self.key_generator_current_number(store_name)
                        .map(|current_number| KeyGeneratorSnapshot {
                            store_name: store_name.clone(),
                            current_number,
                        })
                } else {
                    None
                };
                TxnScopeStore {
                    name: store_name.clone(),
                    key_generator_snapshot,
                }
            })
            .collect();
        let created_seq = self.next_created_seq;
        self.next_created_seq += 1;
        self.txn_info.insert(
            txn,
            TxnInfo {
                owner,
                connection: None,
                created_seq,
                mode: mode.clone(),
                scope,
                scope_names,
                live: true,
                owner_revoked: false,
                started: false,
                committed: false,
            },
        );
        self.transactions
            .entry(txn)
            .or_insert_with(|| KvsTransaction {
                txn_id: txn,
                requests: VecDeque::new(),
                mode,
            });
    }

    fn set_transaction_connection(&mut self, txn: u64, connection: Uuid) {
        if let Some(info) = self.txn_info.get_mut(&txn) {
            info.connection = Some(connection);
        }
    }

    fn connection_has_live_transactions(&self, connection: Uuid) -> bool {
        self.txn_info
            .values()
            .any(|info| info.connection == Some(connection))
    }

    fn scopes_overlap(a: &TxnInfo, b: &TxnInfo) -> bool {
        // From <https://w3c.github.io/IndexedDB/#upgrade-transaction-construct>
        // > An upgrade transaction is exclusive. The steps to open a database connection
        // > ensure that only one connection to the database is open when an upgrade
        // > transaction is live.
        //
        // This mean that versionupgrade transactions are always overlapping with others.
        // They are defined to contain all of the object stores in the database.
        if a.mode == IndexedDBTxnMode::Versionchange || b.mode == IndexedDBTxnMode::Versionchange {
            return true;
        }

        let (smaller, larger) = if a.scope_names.len() <= b.scope_names.len() {
            (&a.scope_names, &b.scope_names)
        } else {
            (&b.scope_names, &a.scope_names)
        };
        smaller.iter().any(|name| larger.contains(name))
    }

    fn earlier_overlapping_live_exists<F>(&self, transaction: u64, predicate: F) -> bool
    where
        F: Fn(&TxnInfo) -> bool,
    {
        let Some(current) = self.txn_info.get(&transaction) else {
            return false;
        };

        let comes_before = |other_transaction: &TxnInfo| {
            other_transaction.live && other_transaction.created_seq < current.created_seq
        };

        self.txn_info.iter().any(|(other_transaction, other)| {
            *other_transaction != transaction &&
                comes_before(other) &&
                Self::scopes_overlap(current, other) &&
                predicate(other)
        })
    }

    fn can_start_by_spec(&self, txn: u64) -> bool {
        let Some(info) = self.txn_info.get(&txn) else {
            return false;
        };
        match info.mode {
            IndexedDBTxnMode::Readonly => !self.earlier_overlapping_live_exists(txn, |other| {
                other.mode != IndexedDBTxnMode::Readonly
            }),
            IndexedDBTxnMode::Readwrite | IndexedDBTxnMode::Versionchange => {
                !self.earlier_overlapping_live_exists(txn, |_other| true)
            },
        }
    }

    fn enqueue_txn(&mut self, txn: u64, mode: &IndexedDBTxnMode) {
        match mode {
            IndexedDBTxnMode::Readonly => {
                if self.queued_readonly_set.insert(txn) {
                    self.queued_readonly.push_back(txn);
                }
            },
            _ => {
                if self.queued_readwrite_set.insert(txn) {
                    self.queued_readwrite.push_back(txn);
                }
            },
        }
    }

    fn queue_operation(
        &mut self,
        store_name: &str,
        serial_number: u64,
        mode: IndexedDBTxnMode,
        operation: AsyncOperation,
    ) {
        let backfill_final = match &operation {
            AsyncOperation::Schema(AsyncSchemaOperation::PopulateIndex {
                after_primary_key,
                ..
            }) => Some(after_primary_key.is_none()),
            _ => None,
        };
        let is_index_backfill = backfill_final.is_some();
        if backfill_final == Some(true) {
            self.awaiting_index_backfill.remove(&serial_number);
        }
        let mut enqueue_mode = None;
        let kvs_operation = KvsOperation {
            operation,
            store_name: String::from(store_name),
        };
        match self.transactions.entry(serial_number) {
            Entry::Occupied(mut entry) => {
                let transaction = entry.get_mut();
                let transaction_mode = transaction.mode.clone();
                let was_empty = transaction.requests.is_empty();
                if is_index_backfill {
                    // Backfill entries must run before requests queued after CreateIndex.
                    transaction.requests.push_front(kvs_operation);
                    enqueue_mode = Some(transaction_mode);
                } else {
                    transaction.requests.push_back(kvs_operation);
                    if was_empty {
                        // If the queue was empty and we just added work, we must enqueue the txn
                        // even if it is currently running a prior batch. The next batch will run
                        // after EngineTxnBatchComplete triggers scheduling again.
                        enqueue_mode = Some(transaction_mode);
                    }
                }
            },
            Entry::Vacant(_entry) => {
                // Never resurrect a finished/aborted transaction: a delayed
                // schema or PopulateIndex message must not open a new SQLite
                // transaction that nobody will commit or abort.
                warn!(
                    "Ignoring IndexedDB operation for unknown or finished {mode:?} transaction \
                    {serial_number}."
                );
                kvs_operation.operation.notify_error(BackendError::Abort);
                return;
            },
        };
        if let Some(mode) = enqueue_mode {
            self.enqueue_txn(serial_number, &mode);
        }
    }

    /// <https://w3c.github.io/IndexedDB/#transaction-scheduling>
    fn schedule_transactions(&mut self, origin: WebStorageArea, db_name: &str) {
        if self.shutting_down {
            return;
        }
        let readonly_len = self.queued_readonly.len();
        for _ in 0..readonly_len {
            let Some(txn) = self.queued_readonly.pop_front() else {
                break;
            };

            self.queued_readonly_set.remove(&txn);

            let Some(transaction) = self.transactions.get(&txn) else {
                continue;
            };
            if self.running_readonly.contains(&txn) {
                if !transaction.requests.is_empty() && self.queued_readonly_set.insert(txn) {
                    self.queued_readonly.push_back(txn);
                }
                continue;
            }
            if transaction.requests.is_empty() {
                continue;
            }
            if !self.can_start_by_spec(txn) {
                if self.queued_readonly_set.insert(txn) {
                    self.queued_readonly.push_back(txn);
                }
                continue;
            }

            // Mark running and start async.
            // DO NOT clear here; clear on EngineTxnBatchComplete.
            self.running_readonly.insert(txn);
            self.start_transaction(origin.clone(), db_name.to_string(), txn, None);
        }

        // Start at most one readwrite txn.
        if self.running_readwrite.is_some() {
            return;
        }
        let readwrite_len = self.queued_readwrite.len();
        for _ in 0..readwrite_len {
            let Some(txn) = self.queued_readwrite.pop_front() else {
                break;
            };

            self.queued_readwrite_set.remove(&txn);

            let Some(transaction) = self.transactions.get(&txn) else {
                continue;
            };

            if self.running_readwrite == Some(txn) {
                if !transaction.requests.is_empty() && self.queued_readwrite_set.insert(txn) {
                    self.queued_readwrite.push_back(txn);
                }
                continue;
            }

            if self.awaiting_index_backfill.contains(&txn) {
                let front_is_chunk = transaction.requests.front().is_some_and(|request| {
                    matches!(
                        &request.operation,
                        AsyncOperation::Schema(AsyncSchemaOperation::PopulateIndex {
                            after_primary_key: Some(_),
                            ..
                        })
                    )
                });
                if !front_is_chunk {
                    if self.queued_readwrite_set.insert(txn) {
                        self.queued_readwrite.push_back(txn);
                    }
                    continue;
                }
            }
            if let Some(active) = self.active_write_txn && active != txn {
                if self.queued_readwrite_set.insert(txn) {
                    self.queued_readwrite.push_back(txn);
                }
                continue;
            }

            if transaction.requests.is_empty() {
                continue;
            }
            if !self.can_start_by_spec(txn) {
                if self.queued_readwrite_set.insert(txn) {
                    self.queued_readwrite.push_back(txn);
                }
                continue;
            }

            // Mark running and start async.
            // DO NOT clear here; clear on EngineTxnBatchComplete.
            if self.active_write_txn.is_none() {
                self.active_write_txn = Some(txn);
            }
            self.running_readwrite = Some(txn);
            self.start_transaction(origin, db_name.to_string(), txn, None);
            return;
        }
    }

    // Executes all requests for a transaction (without committing)
    fn start_transaction(
        &mut self,
        origin: WebStorageArea,
        db_name: String,
        txn: u64,
        sender: Option<GenericSender<BackendResult<()>>>,
    ) {
        // https://w3c.github.io/IndexedDB/#transaction-lifetime
        // Take the current queued batch of requests for this txn.
        // If more requests arrive while the engine is running, they’ll be queued into
        // transaction.requests and scheduled in a later batch once we receive EngineTxnBatchComplete.
        let (mode, mut requests) = match self.transactions.get_mut(&txn) {
            Some(transaction) => {
                let mode = transaction.mode.clone();
                let requests = std::mem::take(&mut transaction.requests);
                (mode, requests)
            },
            None => {
                // If a manual starter is waiting, treat as "nothing to do".
                if let Some(sender) = sender {
                    let _ = sender.send(Ok(()));
                }
                return;
            },
        };

        if requests.is_empty() {
            if let Some(sender) = sender {
                let _ = sender.send(Ok(()));
            }
            // Important: if there was no work, do NOT send EngineTxnBatchComplete,
            // otherwise we can create a pointless reschedule loop.
            return;
        }

        // Capture key-generator snapshots when the first batch actually starts;
        // another overlapping write transaction may have committed since this
        // transaction was registered.
        let refresh_snapshots = self.txn_info.get(&txn).is_some_and(|info| {
            !info.started && info.mode == IndexedDBTxnMode::Readwrite
        });
        let refreshed_snapshots: Vec<(String, i64)> = if refresh_snapshots {
            self.txn_info
                .get(&txn)
                .map(|info| {
                    info.scope
                        .iter()
                        .filter_map(|store| {
                            if store.key_generator_snapshot.is_some() {
                                self.engine
                                    .key_generator_current_number(&store.name)
                                    .map(|current_number| (store.name.clone(), current_number))
                            } else {
                                None
                            }
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if let Some(info) = self.txn_info.get_mut(&txn) {
            if !info.started {
                info.started = true;
                for (store_name, current_number) in refreshed_snapshots {
                    if let Some(store) = info.scope.iter_mut().find(|store| store.name == store_name) &&
                        let Some(snapshot) = store.key_generator_snapshot.as_mut()
                    {
                        snapshot.current_number = current_number;
                    }
                }
            }
        }

        // While a chunked index backfill is in progress, run only the chunk
        // request and keep subsequent requests blocked behind it.
        let is_awaiting_chunk = self.awaiting_index_backfill.contains(&txn) &&
            requests.front().is_some_and(|request| {
                matches!(
                    &request.operation,
                    AsyncOperation::Schema(AsyncSchemaOperation::PopulateIndex {
                        after_primary_key: Some(_),
                        ..
                    })
                )
            });
        if is_awaiting_chunk {
            let suffix = requests.split_off(1);
            if let Some(transaction) = self.transactions.get_mut(&txn) {
                for request in suffix.into_iter().rev() {
                    transaction.requests.push_front(request);
                }
            }
        } else if let Some(split) = requests
            .iter()
            .position(|request| {
                matches!(
                    request.operation,
                    AsyncOperation::Schema(AsyncSchemaOperation::CreateIndex { .. })
                )
            })
            .map(|index| index + 1)
        {
            // Split the batch at CreateIndex: script must extract keys from
            // existing records and send PopulateIndex before later requests run.
            let suffix = requests.split_off(split);
            if let Some(transaction) = self.transactions.get_mut(&txn) {
                for request in suffix.into_iter().rev() {
                    transaction.requests.push_front(request);
                }
            }
            self.awaiting_index_backfill.insert(txn);
        }

        let manager_sender = self.manager_sender.clone();
        self.engine.process_transaction(
            KvsTransaction {
                txn_id: txn,
                mode,
                requests,
            },
            Box::new(move || {
                // Notify the manager thread when the engine finishes so it can:
                // - clear running_readonly / running_readwrite
                // - re-run scheduling (maybe start next queued txn or next batch)
                if let Err(err) = manager_sender.send(IndexedDBCommand::EngineTxnBatchComplete {
                    origin,
                    db_name,
                    txn,
                }) {
                    error!(
                        "Failed to send IndexedDBCommand::EngineTxnBatchComplete: {:?}",
                        err
                    );
                    // The manager defers Exit until active batches complete, so this
                    // only occurs if the manager port was disconnected unexpectedly
                    // (for example during process teardown).
                }

                // We have a sender if the transaction is started manually, and they
                // probably want to know when it is finished.
                if let Some(sender) = sender {
                    let _ = sender.send(Ok(()));
                }
            }),
        );
    }

    fn mark_request_handled(&mut self, txn: u64, request_id: u64) {
        let current = self
            .handled_next_unhandled_request_id
            .get(&txn)
            .copied()
            .unwrap_or(0);
        if request_id == current {
            let mut next = current + 1;
            if let Some(pending) = self.handled_pending.get_mut(&txn) {
                while pending.remove(&next) {
                    next += 1;
                }
                if pending.is_empty() {
                    self.handled_pending.remove(&txn);
                }
            }
            self.handled_next_unhandled_request_id.insert(txn, next);
        } else if request_id > current {
            self.handled_pending
                .entry(txn)
                .or_default()
                .insert(request_id);
        }
    }

    fn can_notify_txn_maybe_commit(&self, txn: u64) -> bool {
        if self.running_readwrite == Some(txn) || self.running_readonly.contains(&txn) {
            return false;
        }
        if self.awaiting_index_backfill.contains(&txn) {
            return false;
        }
        if self.txn_info.get(&txn).is_none_or(|info| info.committed) {
            return false;
        }
        // Avoid if the txn is still queued or has queued operations.
        if self.queued_readonly_set.contains(&txn) || self.queued_readwrite_set.contains(&txn) {
            return false;
        }
        match self.transactions.get(&txn) {
            Some(transaction) => transaction.requests.is_empty(),
            None => false,
        }
    }

    fn can_commit_now(&self, txn: u64) -> bool {
        self.can_start_by_spec(txn) && self.can_notify_txn_maybe_commit(txn)
    }

    fn queue_pending_commit_callback(
        &mut self,
        txn: u64,
        callback: GenericCallback<TxnCompleteMsg>,
        origin: WebStorageArea,
        db_name: String,
    ) {
        self.pending_commit_callbacks
            .entry(txn)
            .or_default()
            .push(PendingCommitCallback {
                callback,
                origin,
                db_name,
            });
    }

    fn take_pending_commit_callbacks(&mut self, txn: u64) -> Vec<PendingCommitCallback> {
        self.pending_commit_callbacks
            .remove(&txn)
            .unwrap_or_default()
    }

    fn pending_commit_candidates(&self) -> Vec<u64> {
        let mut candidates: Vec<(u64, u64)> = self
            .pending_commit_callbacks
            .keys()
            .filter_map(|txn| {
                let info = self.txn_info.get(txn)?;
                if !info.live || !self.can_commit_now(*txn) {
                    return None;
                }
                Some((*txn, info.created_seq))
            })
            .collect();
        candidates.sort_by_key(|(_, created_seq)| *created_seq);
        candidates.into_iter().map(|(txn, _)| txn).collect()
    }

    fn maybe_commit_candidates(&self) -> Vec<u64> {
        let mut candidates: Vec<(u64, u64)> = self
            .txn_info
            .iter()
            .filter_map(|(txn, info)| {
                if !info.live || !self.can_commit_now(*txn) {
                    return None;
                }
                Some((*txn, info.created_seq))
            })
            .collect();
        candidates.sort_by_key(|(_, created_seq)| *created_seq);
        candidates.into_iter().map(|(txn, _)| txn).collect()
    }

    fn finish_transaction(&mut self, txn: u64) {
        if self.running_readwrite == Some(txn) || self.running_readonly.contains(&txn) {
            // The engine batch is still running; defer cleanup until
            // EngineTxnBatchComplete while keeping pending abort callbacks so a
            // racing abort still rolls back when the batch finishes.
            self.pending_finish_transactions.insert(txn);
            if let Some(info) = self.txn_info.get_mut(&txn) {
                info.live = false;
            }
            if let Some(transaction) = self.transactions.get_mut(&txn) {
                for request in transaction.requests.drain(..) {
                    request.operation.notify_error(BackendError::Abort);
                }
            }
            self.queued_readonly.retain(|queued| *queued != txn);
            self.queued_readwrite.retain(|queued| *queued != txn);
            self.queued_readonly_set.remove(&txn);
            self.queued_readwrite_set.remove(&txn);
            self.awaiting_index_backfill.remove(&txn);
            return;
        }
        let committed = self.txn_info.get(&txn).is_some_and(|info| info.committed);
        if !committed && self.transactions.contains_key(&txn) {
            self.abort_transaction(txn);
        } else if let Err(error) = self.engine.abort_transaction(txn) {
            debug!("Failed to settle finished IndexedDB transaction {txn}: {error:?}");
        }
        self.pending_finish_transactions.remove(&txn);
        self.awaiting_index_backfill.remove(&txn);
        if self.active_write_txn == Some(txn) {
            self.active_write_txn = None;
        }
        if let Some(info) = self.txn_info.get_mut(&txn) {
            info.live = false;
        }
        self.txn_info.remove(&txn);
        self.transactions.remove(&txn);
        self.queued_readonly.retain(|queued| *queued != txn);
        self.queued_readwrite.retain(|queued| *queued != txn);
        self.queued_readonly_set.remove(&txn);
        self.queued_readwrite_set.remove(&txn);
        if self.running_readwrite == Some(txn) {
            self.running_readwrite = None;
        }
        self.running_readonly.remove(&txn);
        self.handled_next_unhandled_request_id.remove(&txn);
        self.handled_pending.remove(&txn);
        let commit_result = if committed {
            Ok(())
        } else {
            Err(BackendError::Abort)
        };
        for pending in self.pending_commit_callbacks.remove(&txn).unwrap_or_default() {
            let _ = pending.callback.send(TxnCompleteMsg {
                origin: pending.origin.origin,
                db_name: pending.db_name,
                txn,
                result: commit_result.clone(),
            });
        }
        self.pending_abort_callbacks.remove(&txn);
    }

    fn abort_transaction(&mut self, txn: u64) {
        // Aborting is idempotent: a transaction removed from `transactions` was
        // already aborted or finished, and restoring its stale key-generator
        // snapshot again could roll back later transactions' increments.
        if !self.transactions.contains_key(&txn) {
            return;
        }
        // A committed transaction must never be rolled back or have its key
        // generator restored by a late abort/revoke notification.
        if self.txn_info.get(&txn).is_some_and(|info| info.committed) {
            return;
        }
        // Roll back every write made by this transaction in the backend before
        // restoring key generator snapshots on the main connection.
        if let Err(error) = self.engine.abort_transaction(txn) {
            warn!("Failed to roll back IndexedDB transaction {txn}: {error:?}");
        }
        self.awaiting_index_backfill.remove(&txn);
        if self.active_write_txn == Some(txn) {
            self.active_write_txn = None;
        }

        let key_generator_snapshots = self
            .txn_info
            .get(&txn)
            .filter(|info| info.started && info.mode == IndexedDBTxnMode::Readwrite)
            .map(|info| {
                info.scope
                    .iter()
                    .filter_map(|store| store.key_generator_snapshot.as_ref())
                    .map(|snapshot| KeyGeneratorSnapshot {
                        store_name: snapshot.store_name.clone(),
                        current_number: snapshot.current_number,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // https://w3c.github.io/IndexedDB/#key-generator-construct
        // Likewise, if a transaction is aborted, the current number of the
        // key generator for each object store in the transaction’s scope is
        // reverted to the value it had before the transaction was started.
        if let Err(error) = self.restore_key_generators_after_abort(&key_generator_snapshots) {
            warn!("Failed to restore IndexedDB key generators after abort: {error:?}");
        }

        // Keep scheduling metadata until script reports TransactionFinished.
        // https://w3c.github.io/IndexedDB/#transaction-lifetime
        if let Some(transaction) = self.transactions.remove(&txn) {
            for request in transaction.requests {
                request.operation.notify_error(BackendError::Abort);
            }
        }
        self.queued_readonly.retain(|queued| *queued != txn);
        self.queued_readwrite.retain(|queued| *queued != txn);
        self.queued_readonly_set.remove(&txn);
        self.queued_readwrite_set.remove(&txn);
        if self.running_readwrite == Some(txn) {
            self.running_readwrite = None;
        }
        self.running_readonly.remove(&txn);
        self.handled_next_unhandled_request_id.remove(&txn);
        self.handled_pending.remove(&txn);
        for pending in self.pending_commit_callbacks.remove(&txn).unwrap_or_default() {
            let _ = pending.callback.send(TxnCompleteMsg {
                origin: pending.origin.origin,
                db_name: pending.db_name,
                txn,
                result: Err(BackendError::Abort),
            });
        }
    }

    fn commit_engine_transaction(&mut self, txn: u64) -> BackendResult<()> {
        if self.active_write_txn == Some(txn) {
            self.active_write_txn = None;
        }
        match self.engine.commit_transaction(txn) {
            Ok(()) => {
                if let Some(info) = self.txn_info.get_mut(&txn) {
                    info.committed = true;
                    for store in &mut info.scope {
                        store.key_generator_snapshot = None;
                    }
                }
                Ok(())
            }
            Err(error) => {
                let _ = self.engine.abort_transaction(txn);
                Err(BackendError::DbErr(format!("{error:?}")))
            },
        }
    }

    fn key_generator_current_number(&self, store_name: &str) -> Option<i64> {
        self.engine.key_generator_current_number(store_name)
    }

    fn set_key_generator_current_number(
        &self,
        store_name: &str,
        current_number: i64,
    ) -> DbResult<()> {
        self.engine
            .set_key_generator_current_number(store_name, current_number)
            .map_err(|err| format!("{err:?}"))
    }

    /// <https://w3c.github.io/IndexedDB/#key-generator-construct>
    fn restore_key_generators_after_abort(
        &self,
        key_generator_snapshots: &[KeyGeneratorSnapshot],
    ) -> DbResult<()> {
        // Likewise, if a transaction is aborted, the current number of the key
        // generator for each object store in the transaction’s scope is
        // reverted to the value it had before the transaction was started.
        for snapshot in key_generator_snapshots {
            self.set_key_generator_current_number(&snapshot.store_name, snapshot.current_number)?;
        }
        Ok(())
    }

    /// <https://w3c.github.io/IndexedDB/#key-generator-construct>
    fn object_store(&self, store_name: &str) -> DbResult<IndexedDBObjectStore> {
        // A key generator has a current number.
        let key_generator_current_number = self.key_generator_current_number(store_name);
        Ok(IndexedDBObjectStore {
            key_path: self.key_path(store_name),
            has_key_generator: key_generator_current_number.is_some(),
            key_generator_current_number,
            indexes: self.indexes(store_name)?,
            name: store_name.to_string(),
        })
    }

    fn object_stores(&self) -> DbResult<Vec<(i64, IndexedDBObjectStore)>> {
        self.object_store_ids()?
            .into_iter()
            .map(|(id, store_name)| Ok((id, self.object_store(&store_name)?)))
            .collect()
    }

    fn key_path(&self, store_name: &str) -> Option<KeyPath> {
        self.engine.key_path(store_name)
    }

    fn object_store_names(&self) -> DbResult<Vec<String>> {
        self.engine
            .object_store_names()
            .map_err(|err| format!("{err:?}"))
    }

    fn object_store_ids(&self) -> DbResult<Vec<(i64, String)>> {
        self.engine
            .object_store_ids()
            .map_err(|err| format!("{err:?}"))
    }

    fn indexes(&self, store_name: &str) -> DbResult<Vec<IndexedDBIndex>> {
        self.engine
            .indexes(store_name)
            .map_err(|err| format!("{err:?}"))
    }

    fn create_index(
        &self,
        store_name: &str,
        index_name: String,
        key_path: KeyPath,
        unique: bool,
        multi_entry: bool,
    ) -> DbResult<CreateObjectResult> {
        self.engine
            .create_index(store_name, index_name, key_path, unique, multi_entry)
            .map_err(|err| format!("{err:?}"))
    }

    fn delete_index(&self, store_name: &str, index_name: String) -> DbResult<()> {
        self.engine
            .delete_index(store_name, index_name)
            .map_err(|err| format!("{err:?}"))
    }

    fn create_object_store(
        &mut self,
        store_name: &str,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    ) -> DbResult<CreateObjectResult> {
        self.engine
            .create_store(store_name, key_path, auto_increment)
            .map_err(|err| format!("{err:?}"))
    }

    fn rename_object_store(&mut self, store_name: &str, new_name: &str) -> DbResult<()> {
        self.engine
            .rename_store(store_name, new_name)
            .map_err(|err| format!("{err:?}"))
    }

    fn delete_object_store(&mut self, store_name: &str) -> DbResult<()> {
        // https://www.w3.org/TR/IndexedDB-3/#dom-idbdatabase-deleteobjectstore
        // Step 7. Destroy store.
        let indexes = self
            .engine
            .indexes(store_name)
            .map_err(|err| format!("{err:?}"))?;
        for index in indexes {
            self.engine
                .delete_index(store_name, index.name)
                .map_err(|err| format!("{err:?}"))?;
        }
        self.engine
            .delete_store(store_name)
            .map_err(|err| format!("{err:?}"))
    }

    /// Restores the object-store metadata snapshot captured before an aborted
    /// upgrade: remove stores/indexes created during the aborted upgrade, revert
    /// renamed stores, create stores/indexes that existed before it, and reset
    /// key-generator current numbers for stores that use key generators.
    fn restore_object_stores(
        &mut self,
        object_stores: &[(i64, IndexedDBObjectStore)],
    ) -> DbResult<()> {
        let expected_store_names: HashMap<i64, &str> = object_stores
            .iter()
            .map(|(id, store)| (*id, store.name.as_str()))
            .collect();

        let mut current_store_names = HashSet::new();
        let mut renamed_stores = Vec::new();
        for (id, store_name) in self.object_store_ids()? {
            match expected_store_names.get(&id) {
                None => self.delete_object_store(&store_name)?,
                Some(&expected_name) if expected_name != store_name => {
                    renamed_stores.push((store_name, expected_name))
                },
                Some(_) => {
                    current_store_names.insert(store_name);
                },
            }
        }

        // Move renamed stores to unused names first, so that stores whose names
        // were swapped during the upgrade don't collide while being restored.
        let mut taken_names: HashSet<String> = current_store_names
            .iter()
            .cloned()
            .chain(renamed_stores.iter().map(|(name, _)| name.clone()))
            .chain(expected_store_names.values().map(|name| name.to_string()))
            .collect();
        let mut moved_stores = Vec::with_capacity(renamed_stores.len());
        for (store_name, expected_name) in renamed_stores {
            let temporary_name = (0..)
                .map(|n| format!("{store_name}-{n}"))
                .find(|name| !taken_names.contains(name))
                .expect("There should always be an unused name");
            self.rename_object_store(&store_name, &temporary_name)?;
            taken_names.insert(temporary_name.clone());
            moved_stores.push((temporary_name, expected_name));
        }
        for (temporary_name, expected_name) in moved_stores {
            self.rename_object_store(&temporary_name, expected_name)?;
            current_store_names.insert(expected_name.to_string());
        }

        for (_, store) in object_stores {
            if !current_store_names.contains(&store.name) {
                // https://w3c.github.io/IndexedDB/#key-generator-construct
                // The initial value of a key generator’s current number is 1,
                // set when the associated object store is created.
                self.create_object_store(
                    &store.name,
                    store.key_path.clone(),
                    store.has_key_generator,
                )?;
                current_store_names.insert(store.name.clone());
            }

            if let Some(current_number) = store.key_generator_current_number {
                // https://w3c.github.io/IndexedDB/#key-generator-construct
                // Modifying a key generator’s current number is considered part
                // of a database operation. This means that if the operation
                // fails and the operation is reverted, the current number is
                // reverted to the value it had before the operation started.
                // Likewise, if a transaction is aborted, the current number of
                // the key generator for each object store in the transaction’s
                // scope is reverted to the value it had before the transaction
                // was started.
                self.set_key_generator_current_number(&store.name, current_number)?;
            }

            let mut current_index_names: HashSet<String> = self
                .indexes(&store.name)?
                .into_iter()
                .map(|index| index.name)
                .collect();
            let expected_index_names: HashSet<String> = store
                .indexes
                .iter()
                .map(|index| index.name.clone())
                .collect();

            for index_name in current_index_names.clone() {
                if !expected_index_names.contains(&index_name) {
                    self.delete_index(&store.name, index_name.clone())?;
                    current_index_names.remove(&index_name);
                }
            }

            for index in &store.indexes {
                if !current_index_names.contains(&index.name) {
                    self.create_index(
                        &store.name,
                        index.name.clone(),
                        index.key_path.clone(),
                        index.unique,
                        index.multi_entry,
                    )?;
                }
            }
        }

        Ok(())
    }

    fn version(&self) -> Result<u64, E::Error> {
        self.engine.version()
    }

    fn set_version(&mut self, version: u64) -> DbResult<()> {
        self.engine
            .set_version(version)
            .map_err(|err| format!("{err:?}"))
    }

    /// <https://w3c.github.io/IndexedDB/#abort-a-transaction>
    ///
    /// > When a transaction is aborted the implementation must undo (roll back) any changes that
    /// > were made to the database during that transaction.
    ///
    /// This only aborts the transaction if one was previously queued by adding an abort
    /// callback to [`Self::pending_abort_callbacks`]. Writes are rolled back through the
    /// engine's persistent SQLite transaction.
    fn abort(&mut self, origin: &WebStorageArea, database_name: &str, transaction: u64) -> bool {
        let message = || TxnCompleteMsg {
            origin: origin.origin.clone(),
            db_name: database_name.into(),
            txn: transaction,
            result: Err(BackendError::Abort),
        };

        let Some(abort_callbacks) = self.pending_abort_callbacks.remove(&transaction) else {
            return false;
        };
        let owner_revoked = self
            .txn_info
            .get(&transaction)
            .is_some_and(|info| info.owner_revoked);

        for pending in self.take_pending_commit_callbacks(transaction) {
            let message = TxnCompleteMsg {
                origin: pending.origin.origin,
                db_name: pending.db_name,
                txn: transaction,
                result: Err(BackendError::Abort),
            };
            if pending.callback.send(message).is_err() {
                if owner_revoked {
                    debug!(
                        "Dropping deferred abort completion for revoked \
                        database '{database_name}' transaction {transaction}.",
                    );
                } else {
                    error!(
                        "Failed to send deferred abort completion for \
                        database '{database_name}' transaction {transaction}.",
                    );
                }
            }
        }
        for callback in abort_callbacks {
            if callback.send(message()).is_err() {
                if owner_revoked {
                    debug!(
                        "Dropping deferred abort completion for revoked \
                        database '{database_name}' transaction {transaction}.",
                    );
                } else {
                    error!(
                        "Failed to send deferred abort completion for \
                        database '{database_name}' transaction {transaction}.",
                    );
                }
            }
        }

        self.abort_transaction(transaction);
        // A revoked owner will never report TransactionFinished, so clear the
        // scheduling metadata here (engine work for this txn is already done).
        if owner_revoked {
            self.finish_transaction(transaction);
        }
        self.schedule_transactions(origin.clone(), database_name);
        true
    }

    /// Aborts and cleans up every transaction owned by a revoked pipeline.
    fn revoke_owner_transactions(
        &mut self,
        owner: PipelineId,
        origin: &WebStorageArea,
        database_name: &str,
    ) {
        let txns: Vec<_> = self
            .txn_info
            .iter()
            .filter(|(_, info)| info.owner == owner)
            .map(|(txn, _)| *txn)
            .collect();
        if txns.is_empty() {
            return;
        }
        for txn in &txns {
            if let Some(info) = self.txn_info.get_mut(txn) {
                info.owner_revoked = true;
            }
        }
        for txn in txns {
            if self.txn_info.get(&txn).is_some_and(|info| info.committed) {
                // Already committed; only finish metadata cleanup, never roll
                // back or restore key generators.
                self.finish_transaction(txn);
                continue;
            }
            let running =
                self.running_readwrite == Some(txn) || self.running_readonly.contains(&txn);
            if !self.transactions.contains_key(&txn) && !running {
                // Already aborted earlier; script died before TransactionFinished.
                self.finish_transaction(txn);
                continue;
            }
            self.pending_abort_callbacks.entry(txn).or_default();
            if !running {
                self.abort(origin, database_name, txn);
            }
            // Running transactions are aborted from EngineTxnBatchComplete,
            // which keeps their `txn_info` barrier until the engine batch ends.
        }
        self.schedule_transactions(origin.clone(), database_name);
    }
}

fn backend_error_from_sqlite_error(err: RusqliteError) -> BackendError {
    if is_sqlite_disk_full_error(&err) {
        BackendError::QuotaExceeded
    } else {
        BackendError::DbErr(format!("{err:?}"))
    }
}

/// <https://w3c.github.io/IndexedDB/#request-open-request>
/// Used here to implement the
/// <https://w3c.github.io/IndexedDB/#connection-queue>
#[derive(MallocSizeOf)]
enum OpenRequest {
    Open {
        owner: PipelineId,
        /// The callback used to send a result to script.
        sender: GenericCallback<ConnectionMsg>,

        /// The name of the database.
        db_name: String,

        /// Optionnaly, a requested db version.
        /// Note: when the open algorithm starts, this will be mutated and set to something as per the algo.
        version: Option<u64>,

        /// <https://w3c.github.io/IndexedDB/#request-processed-flag>
        processed: bool,

        /// Optionally, a version pending upgrade.
        pending_upgrade: Option<VersionUpgrade>,

        /// This request is pending on these connections to close.
        pending_close: HashSet<Uuid>,

        /// This request is pending on these connections to fire a versionchange event.
        /// Note: This starts as equal to `pending_close`, but when all events have fired,
        /// not all connections need to have closed, in which case the `blocked` event
        /// is fired on this request.
        pending_versionchange: HashSet<Uuid>,

        id: Uuid,

        /// <https://storage.spec.whatwg.org/#storage-proxy-map>
        proxy_map: StorageProxyMap,
    },
    Delete {
        owner: PipelineId,
        /// The callback used to send results and events to script.
        sender: GenericCallback<ConnectionMsg>,

        _origin: WebStorageArea,

        /// The name of the database.
        db_name: String,

        /// <https://w3c.github.io/IndexedDB/#request-processed-flag>
        processed: bool,

        /// Whether versionchange(null) events were already queued for open connections.
        connections_notified: bool,
        /// Whether the blocked event was already dispatched for this request.
        blocked_sent: bool,
        /// Connections that must close before deletion can proceed.
        pending_close: HashSet<Uuid>,
        /// Connections whose versionchange event has not finished firing yet.
        pending_versionchange: HashSet<Uuid>,

        id: Uuid,

        /// <https://storage.spec.whatwg.org/#storage-proxy-map>
        proxy_map: StorageProxyMap,
    },
}

impl OpenRequest {
    fn owner(&self) -> PipelineId {
        match self {
            Self::Open { owner, .. } | Self::Delete { owner, .. } => *owner,
        }
    }

    fn get_id(&self) -> Uuid {
        let id = match self {
            OpenRequest::Open {
                owner: _,
                sender: _,
                db_name: _,
                version: _,
                processed: _,
                pending_upgrade: _,
                pending_close: _,
                pending_versionchange: _,
                id,
                proxy_map: _,
            } => id,
            OpenRequest::Delete { id, .. } => id,
        };
        *id
    }

    fn is_open(&self) -> bool {
        match self {
            OpenRequest::Open {
                owner: _,
                sender: _,
                db_name: _,
                version: _,
                processed: _,
                pending_upgrade: _,
                pending_close: _,
                pending_versionchange: _,
                id: _,
                proxy_map: _,
            } => true,
            OpenRequest::Delete { .. } => false,
        }
    }

    /// An open request remains pending until it has been processed,
    /// and while waiting on upgrade completion or other connections.
    fn is_pending(&self) -> bool {
        match self {
            OpenRequest::Open {
                owner: _,
                sender: _,
                db_name: _,
                version: _,
                processed,
                pending_upgrade,
                pending_close,
                pending_versionchange,
                id: _,
                proxy_map: _,
            } => {
                !processed ||
                    pending_upgrade.is_some() ||
                    !pending_close.is_empty() ||
                    !pending_versionchange.is_empty()
            },
            OpenRequest::Delete {
                processed,
                pending_close,
                pending_versionchange,
                ..
            } => !processed || !pending_close.is_empty() || !pending_versionchange.is_empty(),
        }
    }

    /// Abort the open request,
    /// optionally returning a version to revert to.
    fn abort(&self) -> Option<VersionUpgrade> {
        match self {
            OpenRequest::Open {
                owner: _,
                sender,
                db_name,
                version: _,
                processed: _,
                pending_close: _,
                pending_versionchange: _,
                pending_upgrade,
                id,
                proxy_map: _,
            } => {
                if sender
                    .send(ConnectionMsg::AbortError {
                        name: db_name.clone(),
                        id: *id,
                    })
                    .is_err()
                {
                    error!("Failed to send ConnectionMsg::Connection to script.");
                };
                pending_upgrade.clone()
            },
            OpenRequest::Delete {
                owner: _,
                sender,
                _origin: _,
                db_name,
                processed: _,
                id,
                ..
            } => {
                if sender
                    .send(ConnectionMsg::DatabaseError {
                        name: db_name.clone(),
                        id: *id,
                        error: BackendError::DbNotFound,
                    })
                    .is_err()
                {
                    error!("Failed to send result of database delete to script.");
                };
                None
            },
        }
    }
}

#[derive(Clone, MallocSizeOf)]
struct VersionUpgrade {
    old: u64,
    new: u64,
    transaction: u64,
    object_stores: Vec<(i64, IndexedDBObjectStore)>,
}

/// <https://w3c.github.io/IndexedDB/#connection>
#[derive(MallocSizeOf)]
struct Connection {
    owner: PipelineId,
    /// <https://w3c.github.io/IndexedDB/#connection-close-pending-flag>
    close_pending: bool,
    /// Whether a forced close must fire a `close` event once transactions end.
    forced_close: bool,

    /// The callback used to send a result to script.
    sender: GenericCallback<ConnectionMsg>,
}

struct IndexedDBManager {
    client: ClientStorageThreadHandle,
    port: GenericReceiver<IndexedDBCommand>,
    manager_sender: GenericSender<IndexedDBCommand>,
    databases: HashMap<IndexedDBDescription, IndexedDBEnvironment<SqliteEngine>>,
    thread_pool: Arc<ThreadPool>,

    /// A global monotonic counter for unique transaction ids. Ids are never
    /// reused across databases, closed connections, or deleted/recreated
    /// databases, so a stale command can never alias a newer transaction.
    serial_number_counter: u64,

    /// <https://w3c.github.io/IndexedDB/#connection-queue>
    connection_queues: HashMap<IndexedDBDescription, VecDeque<OpenRequest>>,

    /// <https://w3c.github.io/IndexedDB/#connection>
    connections: HashMap<IndexedDBDescription, HashMap<Uuid, Connection>>,

    /// Exit acknowledgements deferred until active engine batches finish, so
    /// their completion notifications are delivered before the manager stops.
    pending_exits: Vec<GenericSender<()>>,

    /// Upgrade aborts waiting for the upgrade transaction's engine batch to end
    /// before restoring the previous version/object stores (or deleting a
    /// newly-created database).
    pending_upgrade_reverts: HashMap<IndexedDBDescription, (VersionUpgrade, StorageProxyMap)>,
}

impl IndexedDBManager {
    fn new(
        port: GenericReceiver<IndexedDBCommand>,
        manager_sender: GenericSender<IndexedDBCommand>,
        client: ClientStorageThreadHandle,
    ) -> IndexedDBManager {
        debug!("New indexedDBManager");

        IndexedDBManager {
            client,
            port,
            manager_sender,
            databases: HashMap::new(),
            thread_pool: ThreadPool::global(),
            serial_number_counter: 0,
            connection_queues: Default::default(),
            connections: Default::default(),
            pending_exits: Vec::new(),
            pending_upgrade_reverts: Default::default(),
        }
    }

    fn has_active_batches(&self) -> bool {
        self.databases.values().any(|db| {
            db.running_readwrite.is_some() || !db.running_readonly.is_empty()
        })
    }
}

impl IndexedDBManager {
    fn start(&mut self) {
        loop {
            if !self.pending_exits.is_empty() && !self.has_active_batches() {
                for sender in self.pending_exits.drain(..) {
                    let _ = sender.send(());
                }
                break;
            }
            // `Disconnected` means all senders were dropped; this is the normal
            // shutdown path for the storage thread.
            let message = match self.port.recv() {
                Ok(msg) => msg,
                Err(ReceiveError::Disconnected) => {
                    break;
                },
                Err(e) => {
                    warn!("Error in IndexedDB thread: {e:?}");
                    continue;
                },
            };
            trace!("got message: {:?}", message);
            match message {
                IndexedDBCommand::Revoke(owner) => self.revoke_document(owner),
                IndexedDBCommand::Exit(sender) => {
                    if self.has_active_batches() {
                        for db in self.databases.values_mut() {
                            db.shutting_down = true;
                        }
                        self.pending_exits.push(sender);
                    } else {
                        let _ = sender.send(());
                        break;
                    }
                },
                IndexedDBCommand::Document(owner, request)
                    if !self.owns_request(owner, &request) =>
                {
                    request.reject()
                },
                IndexedDBCommand::Document(owner, IndexedDBThreadMsg::Sync(operation)) => {
                    self.handle_sync_operation(owner, operation);
                },
                IndexedDBCommand::Document(
                    _,
                    IndexedDBThreadMsg::Async(
                        origin,
                        db_name,
                        store_name,
                        txn,
                        _request_id,
                        mode,
                        operation,
                    ),
                ) => {
                    if let Some(db) = self.get_database_mut(origin.clone(), db_name.clone()) {
                        // Queues an operation for a transaction without starting it
                        db.queue_operation(&store_name, txn, mode, operation);
                        db.schedule_transactions(origin, &db_name);
                    }
                },
                IndexedDBCommand::EngineTxnBatchComplete {
                    origin,
                    db_name,
                    txn,
                } => {
                    let shutting_down = !self.pending_exits.is_empty();
                    let should_notify = self
                        .get_database_mut(origin.clone(), db_name.clone())
                        .is_some_and(|db| {
                            // Decide which running flag to clear based on txn mode.
                            let mode = db.transactions.get(&txn).map(|t| t.mode.clone());

                            match mode {
                                Some(IndexedDBTxnMode::Readonly) => {
                                    db.running_readonly.remove(&txn);
                                },
                                Some(_) if db.running_readwrite == Some(txn) => {
                                    db.running_readwrite = None;
                                },
                                Some(_) => {},
                                None => {
                                    // txn might have been aborted/removed; nothing to clear
                                },
                            }

                            let pending_finish = db.pending_finish_transactions.remove(&txn);
                            if db.abort(&origin, &db_name, txn) {
                                if pending_finish {
                                    db.finish_transaction(txn);
                                }
                                return false;
                            }
                            if pending_finish {
                                db.finish_transaction(txn);
                            }

                            // If more requests were queued while this batch was running,
                            // schedule again now, unless the manager is shutting down.
                            if !shutting_down {
                                db.schedule_transactions(origin.clone(), &db_name);
                            }
                            !pending_finish && db.can_notify_txn_maybe_commit(txn)
                        });

                    if should_notify {
                        self.handle_txn_maybe_commit(origin.clone(), db_name.clone(), txn);
                    }
                    let key = IndexedDBDescription {
                        origin,
                        name: db_name,
                    };
                    self.maybe_resume_pending_upgrade_reverts(&key);
                    self.maybe_close_pending_connections(&key);
                    self.maybe_resume_pending_upgrade(key.clone());
                    self.maybe_resume_pending_delete(key.clone());
                    self.resume_pending_commits(&key);
                    if !self.pending_exits.is_empty() && !self.has_active_batches() {
                        for sender in self.pending_exits.drain(..) {
                            let _ = sender.send(());
                        }
                        break;
                    }
                },
                IndexedDBCommand::CollectMemoryReport(sender) => {
                    let reports = self.collect_memory_reports();
                    sender.send(ProcessReports::new(reports));
                },
                IndexedDBCommand::Document(
                    _,
                    IndexedDBThreadMsg::AsyncSchemaOperation {
                        origin,
                        database_name,
                        store_name,
                        operation,
                        transaction_serial_number,
                    },
                ) => {
                    if let Some(database) =
                        self.get_database_mut(origin.clone(), database_name.clone())
                    {
                        // Queues an operation for a transaction without starting it
                        database.queue_operation(
                            &store_name,
                            transaction_serial_number,
                            IndexedDBTxnMode::Versionchange,
                            AsyncOperation::Schema(operation),
                        );
                        database.schedule_transactions(origin, &database_name);
                    } else {
                        operation.notify_error(BackendError::DbNotFound);
                    }
                },
            }
        }
    }

    fn dispatch_txn_maybe_commit(&self, origin: WebStorageArea, db_name: String, txn: u64) {
        let key = IndexedDBDescription {
            origin,
            name: db_name.clone(),
        };
        let Some(connections) = self.connections.get(&key) else {
            return;
        };
        for connection in connections.values() {
            // Existing transactions on a close-pending connection may still
            // commit; their completion is required before the connection closes.
            let _ = connection.sender.send(ConnectionMsg::TxnMaybeCommit {
                db_name: db_name.clone(),
                txn,
            });
        }
    }

    fn handle_txn_maybe_commit(&mut self, origin: WebStorageArea, db_name: String, txn: u64) {
        let key = IndexedDBDescription {
            origin: origin.clone(),
            name: db_name.clone(),
        };
        let callbacks = {
            let Some(db) = self.databases.get_mut(&key) else {
                return;
            };
            if !db.can_commit_now(txn) {
                return;
            }
            db.take_pending_commit_callbacks(txn)
        };

        if callbacks.is_empty() {
            self.dispatch_txn_maybe_commit(origin, db_name, txn);
            return;
        }

        let result = {
            let Some(db) = self.databases.get_mut(&key) else {
                return;
            };
            let result = db.commit_engine_transaction(txn);
            if result.is_err() {
                db.abort_transaction(txn);
            }
            result
        };
        for pending in callbacks {
            if pending
                .callback
                .send(TxnCompleteMsg {
                    origin: pending.origin.origin,
                    db_name: pending.db_name,
                    txn,
                    result: result.clone(),
                })
                .is_err()
            {
                error!(
                    "Failed to send deferred commit completion for db '{}' txn {}.",
                    db_name, txn
                );
            }
        }
        if let Some(db) = self.databases.get_mut(&key) {
            db.schedule_transactions(origin, &db_name);
        }
    }

    /// Handle when an upgrade transaction finishes in script.
    fn handle_upgrade_transaction_finished(
        &mut self,
        name: String,
        origin: WebStorageArea,
        txn: u64,
        committed: bool,
    ) {
        let key = IndexedDBDescription {
            name: name.clone(),
            origin: origin.clone(),
        };

        if committed {
            let Some(queue) = self.connection_queues.get_mut(&key) else {
                return debug_assert!(false, "A connection queue should exist.");
            };
            let Some(front) = queue.front() else {
                return debug_assert!(false, "A pending open request should exist.");
            };
            let OpenRequest::Open {
                owner: _,
                pending_upgrade: Some(pending_upgrade),
                ..
            } = front
            else {
                return;
            };
            if pending_upgrade.transaction != txn {
                return;
            }

            let Some(open_request) = queue.pop_front() else {
                return;
            };
            let OpenRequest::Open {
                owner: _,
                sender,
                db_name,
                version: _,
                processed: _,
                pending_upgrade: Some(pending_upgrade),
                pending_close: _,
                pending_versionchange: _,
                id,
                proxy_map: _,
            } = open_request
            else {
                return;
            };
            let VersionUpgrade { new, .. } = pending_upgrade;
            let object_store_names = self
                .databases
                .get(&key)
                .and_then(|db| db.object_store_names().ok())
                .unwrap_or_default();
            if sender
                .send(ConnectionMsg::Connection {
                    id,
                    name: db_name,
                    version: new,
                    upgraded: true,
                    object_store_names,
                })
                .is_err()
            {
                error!("Failed to send ConnectionMsg::Connection to script.");
            };
            if let Some(db) = self.databases.get_mut(&key) {
                db.finish_transaction(txn);
            }
            self.maybe_close_pending_connections(&key);
            self.resume_pending_commits(&key);

            self.advance_connection_queue(key);
            return;
        }

        let (request_id, proxy_map) = {
            let Some(queue) = self.connection_queues.get_mut(&key) else {
                return debug_assert!(false, "A connection queue should exist.");
            };
            let Some(front) = queue.front() else {
                return debug_assert!(false, "A pending open request should exist.");
            };
            let OpenRequest::Open {
                owner: _,
                pending_upgrade: Some(pending_upgrade),
                id,
                proxy_map,
                ..
            } = front
            else {
                return;
            };
            if pending_upgrade.transaction != txn {
                return;
            }
            (*id, (*proxy_map).clone())
        };

        self.abort_pending_upgrade(name, request_id, origin, &proxy_map);
        if let Some(db) = self.databases.get_mut(&key) {
            db.finish_transaction(txn);
        }
        self.maybe_resume_pending_upgrade_reverts(&key);
        self.resume_pending_commits(&key);
    }

    /// Run the next open request in the queue.
    fn advance_connection_queue(&mut self, key: IndexedDBDescription) {
        loop {
            // Wait for a deferred aborted-upgrade rollback to finish before
            // processing the next request for this database.
            if self.pending_upgrade_reverts.contains_key(&key) {
                return;
            }
            let (front_id, is_open) = {
                let Some(queue) = self.connection_queues.get_mut(&key) else {
                    return;
                };
                if queue.is_empty() {
                    return;
                }
                let front = queue.front().expect("Queue is not empty.");
                (front.get_id(), front.is_open())
            };

            if is_open {
                self.open_database(key.clone());
            } else {
                self.delete_database(key.clone());
            }

            // `open_database`/`delete_database` may prune the front and re-enter
            // this method to advance to the next request. In that case this frame
            // must not prune again: the nested advance already owns the queue
            // (and may have stopped at the deferred-upgrade guard).
            let front_unchanged = self
                .connection_queues
                .get(&key)
                .and_then(|queue| queue.front())
                .is_some_and(|request| request.get_id() == front_id);
            if !front_unchanged {
                break;
            }

            let was_pruned = self.maybe_remove_front_from_queue(&key);

            if !was_pruned {
                // Note: requests to delete a database are, at this point in the implementation,
                // done in one step; so we can continue on to the next request.
                // Request to open a connection consists of multiple async steps, so we must break if
                // it is still pending.
                break;
            }
        }
    }

    /// Remove the record at the front if it is not pending.
    fn maybe_remove_front_from_queue(&mut self, key: &IndexedDBDescription) -> bool {
        let (is_empty, was_pruned) = {
            let Some(queue) = self.connection_queues.get_mut(key) else {
                debug_assert!(false, "A connection queue should exist.");
                return false;
            };
            let mut pruned = false;
            let front_is_pending = queue.front().map(|record| record.is_pending());
            if let Some(is_pending) = front_is_pending &&
                !is_pending
            {
                queue.pop_front().expect("Queue has a non-pending item.");
                pruned = true
            }
            (queue.is_empty(), pruned)
        };
        if is_empty {
            self.connection_queues.remove(key);
        }
        was_pruned
    }

    fn remove_connection(&mut self, key: &IndexedDBDescription, id: &Uuid) {
        let is_empty = {
            let Some(connections) = self.connections.get_mut(key) else {
                return debug!("Connection already removed.");
            };
            connections.remove(id);
            connections.is_empty()
        };

        if is_empty {
            self.connections.remove(key);
        }
    }

    /// Revert the backing database state after aborting an upgrade transaction.
    ///
    /// <https://w3c.github.io/IndexedDB/#abort-an-upgrade-transaction>
    /// IndexedDB §5.8 step 3 restores the previous version, or `0` if the database
    /// was newly created. Step 4 restores the previous object store set, or the
    /// empty set if the database was newly created. Servo eagerly creates the
    /// backing database with version `0` and no stores during open, so aborting
    /// that first upgrade must roll back to the pre-creation state by deleting the
    /// placeholder backing store entirely.
    ///
    /// Related: <https://github.com/servo/servo/pull/42998>
    fn revert_aborted_upgrade(
        &mut self,
        key: &IndexedDBDescription,
        upgrade: &VersionUpgrade,
        proxy_map: &StorageProxyMap,
    ) {
        if let Some(db) = self.databases.get_mut(key) {
            db.finish_transaction(upgrade.transaction);
        }
        if self.database_has_live_transactions(key) {
            // The upgrade transaction's engine batch is still running; defer
            // version/store restoration until the batch finishes.
            self.pending_upgrade_reverts
                .entry(key.clone())
                .or_insert_with(|| (upgrade.clone(), proxy_map.clone()));
            return;
        }
        self.apply_aborted_upgrade_revert(key, upgrade, proxy_map);
    }

    fn apply_aborted_upgrade_revert(
        &mut self,
        key: &IndexedDBDescription,
        upgrade: &VersionUpgrade,
        proxy_map: &StorageProxyMap,
    ) {
        if upgrade.old == 0 {
            if let Some(db) = self.databases.remove(key) {
                // Note: ensure db is dropped before deleting directory,
                // to get around windows file locks.
                drop(db);
                let response = proxy_map
                    .handle
                    .delete_database(proxy_map.bottle_id, key.name.clone())
                    .recv();
                if response.is_err() {
                    error!("Failed to communicate with client storage.");
                    return;
                }
                if response.unwrap().is_err() {
                    error!("Failed to delete database {:?}", key.name);
                }
            }
            return;
        }

        let Some(db) = self.databases.get_mut(key) else {
            return debug_assert!(false, "Db should have been created");
        };
        let res = db.set_version(upgrade.old);
        debug_assert!(res.is_ok(), "Setting a db version should not fail.");

        // Step 4. Set connection’s object store set to the set of object stores
        // in database if database previously existed, or the empty set if
        // database was newly created.
        let res = db.restore_object_stores(&upgrade.object_stores);
        debug_assert!(res.is_ok(), "Restoring object stores should not fail.");
    }

    fn maybe_resume_pending_upgrade_reverts(&mut self, key: &IndexedDBDescription) {
        if !self.pending_upgrade_reverts.contains_key(key) ||
            self.database_has_live_transactions(key)
        {
            return;
        }
        if let Some((upgrade, proxy_map)) = self.pending_upgrade_reverts.remove(key) {
            self.apply_aborted_upgrade_revert(key, &upgrade, &proxy_map);
            self.advance_connection_queue(key.clone());
        }
    }

    fn resume_pending_commits(&mut self, key: &IndexedDBDescription) {
        let candidates = self
            .databases
            .get(key)
            .map(|db| db.pending_commit_candidates())
            .unwrap_or_default();
        for txn in candidates {
            self.handle_txn_maybe_commit(key.origin.clone(), key.name.clone(), txn);
        }
    }

    /// Aborting the current upgrade for an origin.
    /// <https://w3c.github.io/IndexedDB/#abort-an-upgrade-transaction>
    fn abort_pending_upgrade(
        &mut self,
        name: String,
        id: Uuid,
        origin: WebStorageArea,
        proxy_map: &StorageProxyMap,
    ) {
        let key = IndexedDBDescription { name, origin };
        let upgrade = {
            let Some(queue) = self.connection_queues.get_mut(&key) else {
                return debug_assert!(
                    false,
                    "There should be a connection queue for the aborted upgrade."
                );
            };
            let Some(open_request) = queue.pop_front() else {
                return debug_assert!(false, "There should be an open request to upgrade.");
            };
            if open_request.get_id() != id {
                return debug_assert!(
                    false,
                    "Open request to abort should be at the head of the queue."
                );
            }
            open_request.abort()
        };
        if let Some(upgrade) = upgrade {
            self.revert_aborted_upgrade(&key, &upgrade, proxy_map);
        }

        self.remove_connection(&key, &id);

        self.advance_connection_queue(key);
    }

    /// Aborting all upgrades for an origin
    // https://w3c.github.io/IndexedDB/#abort-an-upgrade-transaction
    /// Note: this only reverts the version at this point.
    fn abort_pending_upgrades(
        &mut self,
        pending_upgrades: HashMap<String, HashSet<Uuid>>,
        origin: WebStorageArea,
        proxy_map: StorageProxyMap,
    ) {
        for (name, ids) in pending_upgrades.into_iter() {
            let mut upgrade_to_revert: Option<VersionUpgrade> = None;
            let key = IndexedDBDescription {
                name: name.clone(),
                origin: origin.clone(),
            };
            let mut aborted_request_ids = Vec::new();
            let (front_removed, queue_has_remaining) = {
                let Some(queue) = self.connection_queues.get_mut(&key) else {
                    continue;
                };
                let front_removed = queue
                    .front()
                    .is_some_and(|open_request| ids.contains(&open_request.get_id()));
                queue.retain_mut(|open_request| {
                    if ids.contains(&open_request.get_id()) {
                        aborted_request_ids.push(open_request.get_id());
                        let upgrade = open_request.abort();
                        if upgrade_to_revert.is_none() &&
                            let Some(upgrade) = upgrade
                        {
                            upgrade_to_revert = Some(upgrade);
                        }
                        false
                    } else {
                        true
                    }
                });
                let is_empty = queue.is_empty();
                if is_empty {
                    self.connection_queues.remove(&key);
                }
                (front_removed, !is_empty)
            };
            // Only remove connections for requests that were actually aborted
            // here; established connections wait for their own CloseDatabase.
            for id in aborted_request_ids {
                self.remove_connection(&key, &id);
            }
            if let Some(upgrade) = upgrade_to_revert {
                self.revert_aborted_upgrade(&key, &upgrade, &proxy_map);
            }
            self.resume_pending_commits(&key);
            if front_removed && queue_has_remaining {
                self.advance_connection_queue(key);
            }
        }
    }

    /// <https://w3c.github.io/IndexedDB/#open-a-database-connection>
    fn open_a_database_connection(
        &mut self,
        owner: PipelineId,
        sender: GenericCallback<ConnectionMsg>,
        key: IndexedDBDescription,
        version: Option<u64>,
        id: Uuid,
        proxy_map: StorageProxyMap,
    ) {
        let open_request = OpenRequest::Open {
            owner,
            sender,
            db_name: key.name.clone(),
            version,
            processed: false,
            pending_close: Default::default(),
            pending_versionchange: Default::default(),
            pending_upgrade: None,
            id,
            proxy_map,
        };
        let should_continue = {
            // Step 1: Let queue be the connection queue for storageKey and name.
            let queue = self.connection_queues.entry(key.clone()).or_default();

            // Step 2: Add request to queue.
            queue.push_back(open_request);
            queue.len() == 1
        };

        // Step 3: Wait until all previous requests in queue have been processed.
        if should_continue {
            self.advance_connection_queue(key.clone());
        }
    }

    fn get_database(
        &self,
        origin: WebStorageArea,
        db_name: String,
    ) -> Option<&IndexedDBEnvironment<SqliteEngine>> {
        let idb_description = IndexedDBDescription {
            origin,
            name: db_name,
        };

        self.databases.get(&idb_description)
    }

    fn get_database_mut(
        &mut self,
        origin: WebStorageArea,
        db_name: String,
    ) -> Option<&mut IndexedDBEnvironment<SqliteEngine>> {
        let idb_description = IndexedDBDescription {
            origin,
            name: db_name,
        };

        self.databases.get_mut(&idb_description)
    }

    /// <https://w3c.github.io/IndexedDB/#upgrade-a-database>
    /// To upgrade a database with connection (a connection),
    /// a new version, and a request, run these steps:
    fn upgrade_database(&mut self, key: IndexedDBDescription, new_version: u64) {
        let Some(queue) = self.connection_queues.get_mut(&key) else {
            return debug_assert!(false, "A connection queue should exist.");
        };
        let Some(open_request) = queue.front_mut() else {
            return debug_assert!(false, "An open request should be in the queue.");
        };
        let OpenRequest::Open {
            owner,
            sender,
            db_name,
            version: _,
            processed,
            id,
            pending_close: _,
            pending_versionchange: _,
            pending_upgrade,
            proxy_map: _,
        } = open_request
        else {
            return;
        };

        // Step 1: Let db be connection’s database.
        let db = self
            .databases
            .get_mut(&key)
            .expect("Db should have been opened.");

        // Step 2: Let transaction be a new upgrade transaction with connection used as connection.
        let transaction = self.serial_number_counter;
        self.serial_number_counter += 1;

        // Step 3: Set transaction’s scope to connection’s object store set.
        let scope = match db.object_store_names() {
            Ok(scope) => scope,
            Err(error) => {
                if sender
                    .send(ConnectionMsg::DatabaseError {
                        name: db_name.clone(),
                        id: *id,
                        error: BackendError::DbErr(error),
                    })
                    .is_err()
                {
                    debug!("Script exit during indexeddb database open");
                }
                *processed = true;
                return;
            },
        };

        // Step 4: Set db’s upgrade transaction to transaction.
        // Backend tracks the active upgrade transaction in `pending_upgrade` below.
        db.register_transaction(
            *owner,
            transaction,
            IndexedDBTxnMode::Versionchange,
            scope.clone(),
        );
        db.set_transaction_connection(transaction, *id);

        // Step 5: Set transaction’s state to inactive.
        // Step 6: Start transaction.
        // Backend transactions are started by the scheduler when requests are queued;
        // newly created upgrade transactions are therefore initially inactive.

        // Step 7: Let old version be db’s version.
        let old_version = match db.version() {
            Ok(version) => version,
            Err(error) => {
                db.finish_transaction(transaction);
                if sender
                    .send(ConnectionMsg::DatabaseError {
                        name: db_name.clone(),
                        id: *id,
                        error: backend_error_from_sqlite_error(error),
                    })
                    .is_err()
                {
                    debug!("Script exit during indexeddb database open");
                }
                *processed = true;
                return;
            },
        };
        let object_stores = match db.object_stores() {
            Ok(object_stores) => object_stores,
            Err(error) => {
                db.finish_transaction(transaction);
                if sender
                    .send(ConnectionMsg::DatabaseError {
                        name: db_name.clone(),
                        id: *id,
                        error: BackendError::DbErr(error),
                    })
                    .is_err()
                {
                    debug!("Script exit during indexeddb database open");
                }
                *processed = true;
                return;
            },
        };

        // Step 8: Set db’s version to version. This change is considered part of the
        // transaction, and so if the transaction is aborted, this change is reverted.
        if let Err(error) = db.set_version(new_version) {
            db.finish_transaction(transaction);
            if sender
                .send(ConnectionMsg::DatabaseError {
                    name: db_name.clone(),
                    id: *id,
                    error: BackendError::DbErr(error),
                })
                .is_err()
            {
                debug!("Script exit during indexeddb database open");
            }
            *processed = true;
            return;
        }

        // Step 9: Set request’s processed flag to true.
        *processed = true;
        let _ = pending_upgrade.insert(VersionUpgrade {
            old: old_version,
            new: new_version,
            transaction,
            object_stores,
        });

        // Step 10: Queue a database task to run these steps.
        if sender
            .send(ConnectionMsg::Upgrade {
                id: *id,
                name: db_name.clone(),
                version: new_version,
                old_version,
                transaction,
                object_store_names: scope,
            })
            .is_err()
        {
            error!("Couldn't queue task for indexeddb upgrade event.");
        }

        // Step 11: Wait for transaction to finish.
        // Queue progression remains blocked while `pending_upgrade` is set.
    }

    /// <https://w3c.github.io/IndexedDB/#open-a-database-connection>
    fn handle_version_change_done(
        &mut self,
        name: String,
        from_id: Uuid,
        old_version: u64,
        origin: WebStorageArea,
    ) {
        let key = IndexedDBDescription {
            name: name.clone(),
            origin,
        };
        let mut can_upgrade = false;
        let mut upgrade_version = None;
        let mut maybe_delete = false;
        {
            let Some(queue) = self.connection_queues.get_mut(&key) else {
                return debug_assert!(false, "A connection queue should exist.");
            };
            let Some(open_request) = queue.front_mut() else {
                return debug_assert!(false, "An open request should be in the queue.");
            };
            match open_request {
                OpenRequest::Delete {
                    sender,
                    processed,
                    pending_close,
                    pending_versionchange,
                    blocked_sent,
                    id,
                    ..
                } => {
                    if *processed || !pending_versionchange.remove(&from_id) {
                        return;
                    }
                    // Step 7: Wait for all versionchange events to be fired.
                    if !pending_versionchange.is_empty() {
                        return;
                    }
                    // Step 8: If connections are still open, fire blocked with null
                    // newVersion once.
                    if !pending_close.is_empty() {
                        if !*blocked_sent {
                            *blocked_sent = true;
                            if sender
                                .send(ConnectionMsg::Blocked {
                                    name,
                                    id: *id,
                                    version: None,
                                    old_version,
                                })
                                .is_err()
                            {
                                debug!("Script exit during indexeddb database delete");
                            }
                        }
                        return;
                    }
                    maybe_delete = true;
                },
                OpenRequest::Open {
                    sender,
                    version,
                    id,
                    pending_versionchange,
                    pending_close,
                    ..
                } => {
                    debug_assert!(
                        pending_versionchange.contains(&from_id),
                        "The open request should be pending on the versionchange event for the connection sending the message."
                    );
                    if !pending_versionchange.remove(&from_id) {
                        return;
                    }
                    // Step 10.3: Wait for all of the events to be fired.
                    if !pending_versionchange.is_empty() {
                        return;
                    }
                    let Some(version) = *version else {
                        return debug_assert!(
                            false,
                            "An upgrade version should have been determined by now."
                        );
                    };
                    // Step 10.4: Fire blocked while connections are still open.
                    if !pending_close.is_empty() {
                        if sender
                            .send(ConnectionMsg::Blocked {
                                name,
                                id: *id,
                                version: Some(version),
                                old_version,
                            })
                            .is_err()
                        {
                            debug!("Script exit during indexeddb database open");
                        }
                        return;
                    }
                    can_upgrade = true;
                    upgrade_version = Some(version);
                },
            }
        }
        if maybe_delete {
            self.maybe_resume_pending_delete(key);
            return;
        }
        // Step 10.5: Wait until all connections in openConnections are closed.
        // Note: if we still need to wait, the algorithm will continue in the handling of the close message.
        if can_upgrade && !self.database_has_live_transactions(&key) {
            // Step 10.6: Run upgrade a database using connection, version and request.
            let Some(version) = upgrade_version else {
                return;
            };
            self.upgrade_database(key.clone(), version);
            let was_pruned = self.maybe_remove_front_from_queue(&key);
            if was_pruned {
                self.advance_connection_queue(key);
            }
        }
    }

    /// <https://w3c.github.io/IndexedDB/#open-a-database-connection>
    /// The part where the open request is ready for processing.
    fn open_database(&mut self, key: IndexedDBDescription) {
        let Some(queue) = self.connection_queues.get_mut(&key) else {
            return debug_assert!(false, "A connection queue should exist.");
        };
        let Some(open_request) = queue.front_mut() else {
            return debug_assert!(false, "An open request should be in the queue.");
        };
        let OpenRequest::Open {
            owner,
            sender,
            db_name,
            version,
            id,
            processed,
            pending_upgrade: _pending_upgrade,
            pending_close,
            pending_versionchange,
            proxy_map,
        } = open_request
        else {
            return debug_assert!(
                false,
                "An request to open a connection should be in the queue."
            );
        };

        let requested_version = *version;

        // Step 4: Let db be the database named name in origin, or null otherwise.
        let db_version = match self.databases.entry(key.clone()) {
            Entry::Vacant(e) => {
                // Step 5: If version is undefined, let version be 1 if db is null, or db’s version otherwise.
                // Note: done below with the zero as first tuple item.

                // https://www.w3.org/TR/IndexedDB/#open-a-database-connection
                // Step 6: If db is null, let db be a new database
                // with name name, version 0 (zero), and with no object stores.
                // If this fails for any reason, return an appropriate error
                // (e.g. a "QuotaExceededError" or "UnknownError" DOMException).
                let Ok(response) = proxy_map
                    .handle
                    .create_database(proxy_map.bottle_id, db_name.clone())
                    .recv()
                else {
                    if let Err(e) = sender.send(ConnectionMsg::DatabaseError {
                        id: *id,
                        name: db_name.clone(),
                        error: BackendError::DbErr(
                            "Failed to communicate with client storage.".to_string(),
                        ),
                    }) {
                        debug!("Script exit during indexeddb database open {:?}", e);
                    }
                    *processed = true;
                    return;
                };
                let (path, created) = match response {
                    Ok((path, created)) => (path, created),
                    Err(err) => {
                        if let Err(e) = sender.send(ConnectionMsg::DatabaseError {
                            id: *id,
                            name: db_name.clone(),
                            error: BackendError::DbErr(format!("{err:?}")),
                        }) {
                            debug!("Script exit during indexeddb database open {:?}", e);
                        }
                        *processed = true;
                        return;
                    },
                };
                let engine = match SqliteEngine::new(path, created, &key, self.thread_pool.clone())
                {
                    Ok(engine) => engine,
                    Err(err) => {
                        let error = backend_error_from_sqlite_error(err);
                        if let Err(e) = sender.send(ConnectionMsg::DatabaseError {
                            id: *id,
                            name: db_name.clone(),
                            error,
                        }) {
                            debug!("Script exit during indexeddb database open {:?}", e);
                        }
                        *processed = true;
                        return;
                    },
                };
                let created_db_path = engine.created_db_path();
                let shutting_down = !self.pending_exits.is_empty();
                let mut db = IndexedDBEnvironment::new(engine, self.manager_sender.clone());
                db.shutting_down = shutting_down;
                let db_version = match db.version() {
                    Ok(version) => version,
                    Err(err) => {
                        let error = backend_error_from_sqlite_error(err);
                        if let Err(e) = sender.send(ConnectionMsg::DatabaseError {
                            id: *id,
                            name: db_name.clone(),
                            error,
                        }) {
                            debug!("Script exit during indexeddb database open {:?}", e);
                        }
                        *processed = true;
                        return;
                    },
                };

                *version = if created_db_path {
                    Some(requested_version.unwrap_or(1))
                } else {
                    Some(requested_version.unwrap_or(db_version))
                };

                e.insert(db);
                db_version
            },
            Entry::Occupied(db) => {
                let db_version = match db.get().version() {
                    Ok(version) => version,
                    Err(err) => {
                        let error = backend_error_from_sqlite_error(err);
                        if let Err(e) = sender.send(ConnectionMsg::DatabaseError {
                            id: *id,
                            name: db_name.clone(),
                            error,
                        }) {
                            debug!("Script exit during indexeddb database open {:?}", e);
                        }
                        *processed = true;
                        return;
                    },
                };
                // Step 5: If version is undefined, let version be 1 if db is null, or db’s version otherwise.
                *version = Some(requested_version.unwrap_or(db_version));
                db_version
            },
        };

        let Some(version) = *version else {
            return debug_assert!(
                false,
                "An upgrade version should have been determined by now."
            );
        };

        // Step 7: If db’s version is greater than version,
        // return a newly created "VersionError" DOMException
        // and abort these steps.
        if version < db_version {
            if sender
                .send(ConnectionMsg::VersionError {
                    name: db_name.clone(),
                    id: *id,
                })
                .is_err()
            {
                debug!("Script exit during indexeddb database open");
            }
            *processed = true;
            return;
        }

        // Step 8: Let connection be a new connection to db.
        // Step 9: Set connection’s version to version.
        let connection = Connection {
            owner: *owner,
            close_pending: false,
            forced_close: false,
            sender: sender.clone(),
        };
        let entry = self.connections.entry(key.clone()).or_default();
        entry.insert(*id, connection);

        // Step 10: If db’s version is less than version, then:
        if db_version < version {
            // Step 10.1: Let openConnections be the set of all connections,
            // except connection, associated with db.
            let open_connections = entry
                .iter_mut()
                .filter(|(other_id, _conn)| *other_id != id);
            let mut dead_connections = Vec::new();
            for (id_to_close, conn) in open_connections {
                if !conn.close_pending {
                    // Step 10.2: For each entry of openConnections
                    // queue a database task to fire a version change event
                    // named versionchange at entry with db’s version and version.
                    if conn
                        .sender
                        .send(ConnectionMsg::VersionChange {
                            name: db_name.clone(),
                            id: *id_to_close,
                            version: Some(version),
                            old_version: db_version,
                        })
                        .is_err()
                    {
                        error!("Failed to send ConnectionMsg::VersionChange to script.");
                        dead_connections.push(*id_to_close);
                        continue;
                    }
                    pending_versionchange.insert(*id_to_close);
                }
                pending_close.insert(*id_to_close);
            }
            for dead_id in dead_connections {
                entry.remove(&dead_id);
            }
            if !pending_close.is_empty() {
                // Step 10.3: Wait for all of the events to be fired.
                return;
            }

            // Step 10.6: Run upgrade a database using connection, version and request.
            if !self.database_has_live_transactions(&key) {
                self.upgrade_database(key, version);
            }
            return;
        }

        // Step 11:
        let object_store_names = self
            .databases
            .get(&key)
            .and_then(|db| db.object_store_names().ok())
            .unwrap_or_default();
        *processed = true;
        if sender
            .send(ConnectionMsg::Connection {
                name: db_name.clone(),
                id: *id,
                version: db_version,
                upgraded: false,
                object_store_names,
            })
            .is_err()
        {
            error!("Failed to send ConnectionMsg::Connection to script.");
        };
    }

    /// <https://www.w3.org/TR/IndexedDB/#delete-a-database>
    /// The part adding the request to the connection queue.
    fn start_delete_database(
        &mut self,
        owner: PipelineId,
        key: IndexedDBDescription,
        id: Uuid,
        proxy_map: StorageProxyMap,
        sender: GenericCallback<ConnectionMsg>,
    ) {
        let open_request = OpenRequest::Delete {
            owner,
            sender,
            _origin: key.origin.clone(),
            db_name: key.name.clone(),
            processed: false,
            connections_notified: false,
            blocked_sent: false,
            pending_close: Default::default(),
            pending_versionchange: Default::default(),
            proxy_map,
            id,
        };

        let should_continue = {
            // Step 1: Let queue be the connection queue for storageKey and name.
            let queue = self.connection_queues.entry(key.clone()).or_default();

            // Step 2: Add request to queue.
            queue.push_back(open_request);
            queue.len() == 1
        };

        // Step 3: Wait until all previous requests in queue have been processed.
        if should_continue {
            self.advance_connection_queue(key.clone());
        }
    }

    /// <https://www.w3.org/TR/IndexedDB/#delete-a-database>
    fn delete_database(&mut self, key: IndexedDBDescription) {
        let (
            request_id,
            request_sender,
            notified,
            pending_close_empty,
            pending_versionchange_empty,
            db_name,
        ) = {
            let Some(queue) = self.connection_queues.get_mut(&key) else {
                return debug_assert!(false, "A connection queue should exist.");
            };
            let Some(open_request) = queue.front_mut() else {
                return debug_assert!(false, "An open request should be in the queue.");
            };
            let OpenRequest::Delete {
                sender,
                db_name,
                processed,
                connections_notified,
                pending_close,
                pending_versionchange,
                id,
                ..
            } = open_request
            else {
                return debug_assert!(
                    false,
                    "An request to open a connection should be in the queue."
                );
            };
            if *processed {
                return;
            }
            (
                *id,
                sender.clone(),
                *connections_notified,
                pending_close.is_empty(),
                pending_versionchange.is_empty(),
                db_name.clone(),
            )
        };

        if !notified {
            // Step 4: Let db be the database named name in storageKey.
            // Step 5/6: Notify all open connections with versionchange(null).
            let db_version = match self.databases.get(&key) {
                Some(db) => match db.version() {
                    Ok(version) => version,
                    Err(error) => {
                        if let Some(queue) = self.connection_queues.get_mut(&key) &&
                            let Some(OpenRequest::Delete { processed, .. }) = queue.front_mut()
                        {
                            *processed = true;
                        }
                        let _ = request_sender.send(ConnectionMsg::DatabaseError {
                            name: db_name,
                            id: request_id,
                            error: backend_error_from_sqlite_error(error),
                        });
                        return;
                    },
                },
                None => 0,
            };

            let connections: Vec<(Uuid, bool, GenericCallback<ConnectionMsg>)> = self
                .connections
                .get(&key)
                .map(|connections| {
                    connections
                        .iter()
                        .map(|(id, connection)| {
                            (*id, connection.close_pending, connection.sender.clone())
                        })
                        .collect()
                })
                .unwrap_or_default();

            let mut pending_close = HashSet::new();
            let mut pending_versionchange = HashSet::new();
            for (connection_id, close_pending, connection_sender) in connections {
                if !close_pending {
                    if connection_sender
                        .send(ConnectionMsg::VersionChange {
                            name: key.name.clone(),
                            id: connection_id,
                            version: None,
                            old_version: db_version,
                        })
                        .is_err()
                    {
                        // Script is gone; treat this connection as closed.
                        self.remove_connection(&key, &connection_id);
                        continue;
                    }
                    pending_versionchange.insert(connection_id);
                }
                pending_close.insert(connection_id);
            }

            let blocked_now = pending_versionchange.is_empty() && !pending_close.is_empty();
            if let Some(queue) = self.connection_queues.get_mut(&key) &&
                let Some(OpenRequest::Delete {
                    connections_notified,
                    blocked_sent,
                    pending_close: request_pending_close,
                    pending_versionchange: request_pending_versionchange,
                    ..
                }) = queue.front_mut()
            {
                *connections_notified = true;
                *request_pending_close = pending_close.clone();
                *request_pending_versionchange = pending_versionchange.clone();
                if blocked_now {
                    *blocked_sent = true;
                }
            }

            // Step 8: Fire blocked once if no versionchange event remains pending
            // but connections are still open.
            if blocked_now &&
                request_sender
                    .send(ConnectionMsg::Blocked {
                        name: key.name.clone(),
                        id: request_id,
                        version: None,
                        old_version: db_version,
                    })
                    .is_err()
            {
                debug!("Script went away during pending database delete.");
            }

            // Step 9: Wait until all connections are closed; finish now when none
            // need to be waited on.
            if pending_close.is_empty() && pending_versionchange.is_empty() {
                self.finish_delete_database(key);
            }
            return;
        }

        if pending_close_empty && pending_versionchange_empty {
            self.finish_delete_database(key);
        }
    }

    fn finish_delete_database(&mut self, key: IndexedDBDescription) {
        if self.database_has_live_transactions(&key) {
            return;
        }
        let (sender, db_name, request_id, proxy_map) = {
            let Some(queue) = self.connection_queues.get_mut(&key) else {
                return debug_assert!(false, "A connection queue should exist.");
            };
            let Some(front) = queue.front_mut() else {
                return debug_assert!(false, "An open request should be in the queue.");
            };
            let OpenRequest::Delete {
                sender,
                db_name,
                processed,
                connections_notified,
                pending_close,
                pending_versionchange,
                proxy_map,
                id,
                ..
            } = front
            else {
                return debug_assert!(
                    false,
                    "An request to open a connection should be in the queue."
                );
            };
            if *processed ||
                !*connections_notified ||
                !pending_close.is_empty() ||
                !pending_versionchange.is_empty()
            {
                return;
            }
            *processed = true;
            (sender.clone(), db_name.clone(), *id, proxy_map.clone())
        };

        // Step 10: Let version be db’s version.
        // Step 11: Delete db.
        let version = if let Some(db) = self.databases.remove(&key) {
            let version = match db.version() {
                Ok(version) => version,
                Err(error) => {
                    let _ = sender.send(ConnectionMsg::DatabaseError {
                        name: db_name,
                        id: request_id,
                        error: backend_error_from_sqlite_error(error),
                    });
                    return;
                },
            };
            // Ensure db is dropped before deleting its directory (Windows file locks).
            drop(db);
            let response = proxy_map
                .handle
                .delete_database(proxy_map.bottle_id, db_name.clone())
                .recv();
            match response {
                Ok(Ok(())) => version,
                Ok(Err(err)) => {
                    let _ = sender.send(ConnectionMsg::DatabaseError {
                        name: db_name,
                        id: request_id,
                        error: BackendError::DbErr(format!("Client storage error: {err:?}")),
                    });
                    return;
                },
                Err(_) => {
                    let _ = sender.send(ConnectionMsg::DatabaseError {
                        name: db_name,
                        id: request_id,
                        error: BackendError::DbErr(
                            "Failed to communicate with client storage.".to_string(),
                        ),
                    });
                    return;
                },
            }
        } else {
            0
        };

        // Step 12: Return version.
        if sender
            .send(ConnectionMsg::DeleteSuccess {
                name: db_name,
                id: request_id,
                version,
            })
            .is_err()
        {
            debug!("Script went away during pending database delete.");
        }
    }

    fn maybe_resume_pending_delete(&mut self, key: IndexedDBDescription) {
        let ready = {
            let Some(queue) = self.connection_queues.get(&key) else {
                return;
            };
            matches!(
                queue.front(),
                Some(OpenRequest::Delete {
                    processed: false,
                    connections_notified: true,
                    pending_close,
                    pending_versionchange,
                    ..
                }) if pending_close.is_empty() && pending_versionchange.is_empty()
            )
        };
        if !ready {
            return;
        }
        self.finish_delete_database(key.clone());
        let was_pruned = self.maybe_remove_front_from_queue(&key);
        if was_pruned {
            self.advance_connection_queue(key);
        }
    }

    /// Close connections whose close-pending transactions have all completed.
    fn maybe_close_pending_connections(&mut self, key: &IndexedDBDescription) {
        let closable: Vec<(Uuid, bool, GenericCallback<ConnectionMsg>)> = self
            .connections
            .get(key)
            .map(|connections| {
                let db = self.databases.get(key);
                connections
                    .iter()
                    .filter(|(id, connection)| {
                        connection.close_pending &&
                            !db.is_some_and(|db| db.connection_has_live_transactions(**id))
                    })
                    .map(|(id, connection)| {
                        (*id, connection.forced_close, connection.sender.clone())
                    })
                    .collect()
            })
            .unwrap_or_default();

        if closable.is_empty() {
            return;
        }

        for (id, forced, sender) in closable {
            self.remove_connection(key, &id);
            if let Some(queue) = self.connection_queues.get_mut(key) &&
                let Some(front) = queue.front_mut()
            {
                match front {
                    OpenRequest::Open {
                        pending_close,
                        pending_versionchange,
                        ..
                    } |
                    OpenRequest::Delete {
                        pending_close,
                        pending_versionchange,
                        ..
                    } => {
                        pending_close.remove(&id);
                        pending_versionchange.remove(&id);
                    },
                }
            }
            let _ = sender.send(ConnectionMsg::Close {
                name: key.name.clone(),
                id,
                forced,
            });
        }

        self.maybe_resume_pending_upgrade(key.clone());
        self.maybe_resume_pending_delete(key.clone());
    }

    /// Abort every live transaction created on a forcibly closed connection.
    fn abort_connection_transactions(&mut self, key: &IndexedDBDescription, connection: Uuid) {
        let Some(db) = self.databases.get_mut(key) else {
            return;
        };
        let txns: Vec<u64> = db
            .txn_info
            .iter()
            .filter(|(_, info)| info.connection == Some(connection))
            .map(|(txn, _)| *txn)
            .collect();
        if txns.is_empty() {
            return;
        }
        // Script will not send TransactionFinished for transactions aborted by
        // a forced close; reuse the revoked-owner cleanup path.
        for txn in &txns {
            if let Some(info) = db.txn_info.get_mut(txn) {
                info.owner_revoked = true;
            }
        }
        for txn in txns {
            if db.txn_info.get(&txn).is_some_and(|info| info.committed) {
                db.finish_transaction(txn);
                continue;
            }
            let running =
                db.running_readwrite == Some(txn) || db.running_readonly.contains(&txn);
            if !db.transactions.contains_key(&txn) && !running {
                db.finish_transaction(txn);
                continue;
            }
            db.pending_abort_callbacks.entry(txn).or_default();
            if !running {
                db.abort(&key.origin, &key.name, txn);
            }
        }
        db.schedule_transactions(key.origin.clone(), &key.name);
    }

    /// Whether any transaction on this database is still live and may own an
    /// open SQLite transaction. An upgrade must not touch the database
    /// connection while one of these is active.
    fn database_has_live_transactions(&self, key: &IndexedDBDescription) -> bool {
        self.databases.get(key).is_some_and(|db| {
            !db.transactions.is_empty() ||
                !db.txn_info.is_empty() ||
                db.active_write_txn.is_some() ||
                !db.awaiting_index_backfill.is_empty()
        })
    }

    /// Resume an upgrade that was waiting for transactions from a closed
    /// connection to finish.
    fn maybe_resume_pending_upgrade(&mut self, key: IndexedDBDescription) {
        if self.database_has_live_transactions(&key) {
            return;
        }
        let target_version = {
            let Some(queue) = self.connection_queues.get(&key) else {
                return;
            };
            let Some(OpenRequest::Open {
                version,
                pending_upgrade: None,
                pending_close,
                pending_versionchange,
                ..
            }) = queue.front()
            else {
                return;
            };
            if !pending_close.is_empty() || !pending_versionchange.is_empty() {
                return;
            }
            *version
        };
        let Some(target_version) = target_version else {
            return;
        };
        let Some(current_version) = self.databases.get(&key).and_then(|db| db.version().ok()) else {
            return;
        };
        if current_version >= target_version {
            return;
        }
        self.upgrade_database(key.clone(), target_version);
        let was_pruned = self.maybe_remove_front_from_queue(&key);
        if was_pruned {
            self.advance_connection_queue(key);
        }
    }

    /// <https://w3c.github.io/IndexedDB/#closing-connection>
    fn close_database(&mut self, origin: WebStorageArea, id: Uuid, name: String, forced: bool) {
        let key = IndexedDBDescription { origin, name };

        // Step 1: Set connection’s close pending flag to true.
        let Some(connection) = self
            .connections
            .get_mut(&key)
            .and_then(|connections| connections.get_mut(&id))
        else {
            // The connection may already have been closed by revocation or
            // upgrade abort handling; still abort transactions for a forced close.
            if forced {
                self.abort_connection_transactions(&key, id);
            }
            self.maybe_resume_pending_upgrade_reverts(&key);
            self.maybe_close_pending_connections(&key);
            self.resume_pending_commits(&key);
            return debug!("Connection already removed.");
        };
        connection.close_pending = true;
        connection.forced_close |= forced;

        // Step 2: If the forced flag is true, abort every transaction created
        // using this connection.
        if forced {
            self.abort_connection_transactions(&key, id);
        }

        // Step 3/4: Wait for this connection's transactions to finish, then close
        // it and fire `close` if the close was forced. Also resume any queued
        // upgrade or delete operation that was waiting on this connection.
        self.maybe_resume_pending_upgrade_reverts(&key);
        self.maybe_close_pending_connections(&key);
        self.resume_pending_commits(&key);
    }

    fn owns_request(
        &self,
        owner: PipelineId,
        request: &IndexedDBThreadMsg<WebStorageArea>,
    ) -> bool {
        use SyncOperation as Op;
        let key = |origin: &WebStorageArea, name: &str| IndexedDBDescription {
            origin: origin.clone(),
            name: name.into(),
        };
        let transaction = |origin, name: &str, txn: &u64| {
            self.databases
                .get(&key(origin, name))
                .and_then(|db| db.txn_info.get(txn))
                .filter(|info| info.owner == owner)
        };
        let owns_connection = |origin, name: &str, id: &Uuid| {
            self.connections
                .get(&key(origin, name))
                .and_then(|connections| connections.get(id))
                .is_some_and(|connection| connection.owner == owner)
        };
        match request {
            IndexedDBThreadMsg::Async(origin, name, store, txn, _, mode, op) => {
                transaction(origin, name, txn).is_some_and(|info| {
                    let upgrade = info.mode == IndexedDBTxnMode::Versionchange;
                    let in_scope = upgrade || info.scope.iter().any(|item| &item.name == store);
                    let allowed_operation = match op {
                        AsyncOperation::ReadOnly(_) => true,
                        AsyncOperation::ReadWrite(_) => info.mode != IndexedDBTxnMode::Readonly,
                        AsyncOperation::Schema(_) => upgrade,
                    };
                    &info.mode == mode && in_scope && allowed_operation
                })
            },
            IndexedDBThreadMsg::AsyncSchemaOperation {
                origin, database_name, transaction_serial_number, ..
            } => {
                transaction(origin, database_name, transaction_serial_number)
                    .is_some_and(|info| info.mode == IndexedDBTxnMode::Versionchange)
            },
            IndexedDBThreadMsg::Sync(op) => match op {
                Op::Commit(_, origin, name, txn) |
                Op::Abort(_, origin, name, txn) |
                Op::TransactionFinished {origin, db_name: name, txn} |
                Op::RequestHandled {origin, db_name: name, txn, ..} => {
                    transaction(origin, name, txn).is_some()
                },
                Op::UpgradeTransactionFinished { origin, db_name, txn, .. } => {
                    self.connection_queues.get(&key(origin, db_name))
                        .and_then(|queue| queue.front())
                        .is_some_and(|request| matches!(request,
                            OpenRequest::Open {owner: opened_by, pending_upgrade: Some(upgrade), ..}
                            if *opened_by == owner && upgrade.transaction == *txn))
                },
                Op::CloseDatabase(origin, id, name, _) => owns_connection(origin, name, id),
                Op::NotifyEndOfVersionChange {origin, id, name, ..} => {
                    owns_connection(origin, name, id) && self.connection_queues.get(&key(origin, name))
                        .and_then(|queue| queue.front())
                        .is_some_and(|request| match request {
                            OpenRequest::Open {pending_versionchange, .. } |
                            OpenRequest::Delete {pending_versionchange, .. } => {
                                pending_versionchange.contains(id)
                            },
                        })
                },
                Op::CreateTransaction {connection, origin, db_name, mode, ..} => {
                    *mode != IndexedDBTxnMode::Versionchange && owns_connection(origin, db_name, connection)
                },
                Op::AbortPendingUpgrades { origin, pending_upgrades } => {
                    // Ignore ids that no longer exist (the script-side request map
                    // may be stale), but never allow aborting another owner's
                    // connection or queued request.
                    pending_upgrades.iter().all(|(name, ids)| {
                        let db_key = key(origin, name);
                        let queue = self.connection_queues.get(&db_key);
                        ids.iter().all(|id| {
                            let connection_ok = self
                                .connections
                                .get(&db_key)
                                .and_then(|connections| connections.get(id))
                                .is_none_or(|connection| connection.owner == owner);
                            let request_ok = queue
                                .and_then(|requests| {
                                    requests.iter().find(|request| request.get_id() == *id)
                                })
                                .is_none_or(|request| request.owner() == owner);
                            connection_ok && request_ok
                        })
                    })
                },
                Op::OpenDatabase(_, origin, name, _, id) | Op::DeleteDatabase(_, origin, name, id) => {
                    let db = key(origin, name);
                    !self.connections.get(&db).is_some_and(|connections| connections.contains_key(id)) &&
                        !self.connection_queues.get(&db).is_some_and(|queue| queue.iter().any(|r| r.get_id() == *id))
                },
                Op::GetDatabases(..) | Op::GetObjectStore(..) => true,
            },
        }
    }

    fn revoke_document(&mut self, owner: PipelineId) {
        let mut requests = Vec::new();
        for (key, queue) in &self.connection_queues {
            let ids: HashSet<_> = queue
                .iter()
                .filter(|r| r.owner() == owner)
                .map(OpenRequest::get_id)
                .collect();
            if !ids.is_empty() {
                requests.push((key.clone(), ids));
            }
        }
        for (key, ids) in requests {
            if let Ok(proxy) = self
                .client
                .local_bottle(StorageIdentifier::IndexedDB, &key.origin)
            {
                self.abort_pending_upgrades(HashMap::from([(key.name, ids)]), key.origin, proxy);
            }
        }
        let open: Vec<_> = self
            .connections
            .iter()
            .flat_map(|(key, connections)| {
                connections
                    .iter()
                    .filter(move |(_, connection)| connection.owner == owner)
                    .map(move |(id, _)| (key.clone(), *id))
            })
            .collect();
        for (key, id) in open {
            self.close_database(key.origin, id, key.name, false);
        }
        for (key, db) in &mut self.databases {
            db.revoke_owner_transactions(owner, &key.origin, &key.name);
        }
        let mut keys: Vec<IndexedDBDescription> = self.databases.keys().cloned().collect();
        for key in self.connections.keys() {
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        for key in keys {
            self.maybe_resume_pending_upgrade_reverts(&key);
            self.maybe_close_pending_connections(&key);
            self.maybe_resume_pending_upgrade(key.clone());
            self.maybe_resume_pending_delete(key.clone());
            self.resume_pending_commits(&key);
        }
    }

    fn handle_sync_operation(
        &mut self,
        owner: PipelineId,
        operation: SyncOperation<WebStorageArea>,
    ) {
        match operation {
            SyncOperation::GetDatabases(sender, origin) => {
                // The in-parallel steps of https://www.w3.org/TR/IndexedDB/#dom-idbfactory-databases

                // Step 4.1 Let databases be the set of databases in storageKey.
                // If this cannot be determined for any reason,
                // then queue a database task to reject p with an appropriate error
                // (e.g. an "UnknownError" DOMException) and terminate these steps.
                let result = self
                    .client
                    .local_bottle(StorageIdentifier::IndexedDB, &origin)
                    .and_then(|bottle| bottle.databases())
                    .map_err(|_| BackendError::Abort)
                    .and_then(|entries| {
                        let mut databases = Vec::new();
                        for (name, path) in entries {
                            let key = IndexedDBDescription {
                                origin: origin.clone(),
                                name: name.clone(),
                            };
                            // An upgrade is only visible once its transaction commits.
                            let version = if let Some(queue) = self.connection_queues.get(&key) &&
                                let Some(OpenRequest::Open {
                                    pending_upgrade: Some(VersionUpgrade { old, .. }),
                                    ..
                                }) = queue.front()
                            {
                                *old
                            } else if let Some(database) = self.databases.get(&key) {
                                // Reuse the already-open connection instead of opening a
                                // second SQLite connection just to read the version.
                                database.version().map_err(|_| BackendError::Abort)?
                            } else {
                                SqliteEngine::stored_version(&path)
                                    .map_err(|_| BackendError::Abort)?
                            };
                            if version > 0 {
                                databases.push(DatabaseInfo { name, version });
                            }
                        }
                        Ok(databases)
                    });
                // Step 4.4: Queue a database task to resolve p with result.
                if sender.send(result).is_err() {
                    debug!("Couldn't send SyncOperation::GetDatabases reply.");
                }
            },
            SyncOperation::CloseDatabase(origin, id, db_name, forced) => {
                self.close_database(origin, id, db_name, forced);
            },
            SyncOperation::OpenDatabase(sender, origin, db_name, version, id) => {
                let proxy_map = match self
                    .client
                    .local_bottle(StorageIdentifier::IndexedDB, &origin)
                {
                    Ok(map) => map,
                    Err(e) => {
                        let _ = sender.send(ConnectionMsg::DatabaseError {
                            name: db_name,
                            id,
                            error: e.into(),
                        });
                        return;
                    },
                };
                self.open_a_database_connection(
                    owner,
                    sender,
                    IndexedDBDescription {
                        origin,
                        name: db_name,
                    },
                    version,
                    id,
                    proxy_map,
                );
            },
            SyncOperation::AbortPendingUpgrades {
                pending_upgrades,
                origin,
            } => {
                if pending_upgrades.is_empty() {
                    return;
                }
                let Ok(proxy_map) = self
                    .client
                    .local_bottle(StorageIdentifier::IndexedDB, &origin)
                else {
                    return;
                };
                self.abort_pending_upgrades(pending_upgrades, origin, proxy_map);
            },
            SyncOperation::DeleteDatabase(callback, origin, db_name, id) => {
                let proxy_map = match self
                    .client
                    .local_bottle(StorageIdentifier::IndexedDB, &origin)
                {
                    Ok(map) => map,
                    Err(e) => {
                        let _ = callback.send(ConnectionMsg::DatabaseError {
                            name: db_name,
                            id,
                            error: e.into(),
                        });
                        return;
                    },
                };
                let idb_description = IndexedDBDescription {
                    origin,
                    name: db_name,
                };
                self.start_delete_database(owner, idb_description, id, proxy_map, callback);
            },
            SyncOperation::GetObjectStore(sender, origin, db_name, store_name) => {
                let result = self
                    .get_database(origin, db_name)
                    .ok_or(BackendError::DbNotFound)
                    .and_then(|db| {
                        let store_names = db
                            .object_store_names()
                            .map_err(BackendError::DbErr)?;
                        if !store_names.iter().any(|name| name == &store_name) {
                            return Err(BackendError::StoreNotFound);
                        }
                        let indexes = db
                            .indexes(&store_name)
                            .map_err(BackendError::DbErr)?;
                        let key_generator_current_number =
                            db.key_generator_current_number(&store_name);
                        Ok(IndexedDBObjectStore {
                            key_path: db.key_path(&store_name),
                            has_key_generator: key_generator_current_number.is_some(),
                            key_generator_current_number,
                            indexes,
                            name: store_name,
                        })
                    });
                let _ = sender.send(result);
            },
            SyncOperation::Commit(callback, origin, db_name, txn) => {
                // https://w3c.github.io/IndexedDB/#commit-a-transaction
                if let Some(db) = self.get_database_mut(origin.clone(), db_name.clone()) {
                    if db.can_commit_now(txn) {
                        let result = db.commit_engine_transaction(txn);
                        if result.is_err() {
                            db.abort_transaction(txn);
                        }
                        if callback
                            .send(TxnCompleteMsg {
                                origin: origin.origin.clone(),
                                db_name: db_name.clone(),
                                txn,
                                result,
                            })
                            .is_err()
                        {
                            error!(
                                "Failed to send immediate commit completion for db '{}' txn {}.",
                                db_name, txn
                            );
                        }
                    } else {
                        db.queue_pending_commit_callback(
                            txn,
                            callback,
                            origin.clone(),
                            db_name.clone(),
                        );
                    }
                    db.schedule_transactions(origin, &db_name);
                } else if callback
                    .send(TxnCompleteMsg {
                        origin: origin.origin,
                        db_name: db_name.clone(),
                        txn,
                        // If the database entry has already been removed, treat commit as a
                        // no-op success so script side completion does not spuriously abort.
                        result: Ok(()),
                    })
                    .is_err()
                {
                    error!(
                        "Failed to send commit completion for missing db '{}' txn {}.",
                        db_name, txn
                    );
                }
            },
            SyncOperation::Abort(abort_callback, origin, db_name, txn) => {
                self.handle_abort(abort_callback, origin, db_name, txn);
            },
            SyncOperation::UpgradeTransactionFinished {
                origin,
                db_name,
                txn,
                committed,
            } => {
                self.handle_upgrade_transaction_finished(db_name, origin, txn, committed);
            },
            SyncOperation::RequestHandled {
                origin,
                db_name,
                txn,
                request_id,
            } => {
                // https://w3c.github.io/IndexedDB/#transaction-lifecycl
                // The implementation must attempt to commit an inactive transaction
                // when all requests placed against the transaction have completed
                // and their returned results handled, no new requests have been
                // placed against the transaction, and the transaction has not been aborted

                let should_notify =
                    if let Some(db) = self.get_database_mut(origin.clone(), db_name.clone()) {
                        db.mark_request_handled(txn, request_id);
                        db.can_notify_txn_maybe_commit(txn)
                    } else {
                        false
                    };
                if should_notify {
                    self.handle_txn_maybe_commit(origin, db_name, txn);
                }
            },
            SyncOperation::TransactionFinished {
                origin,
                db_name,
                txn,
            } => {
                let maybe_commit_txns =
                    if let Some(db) = self.get_database_mut(origin.clone(), db_name.clone()) {
                        db.finish_transaction(txn);
                        db.schedule_transactions(origin.clone(), &db_name);
                        db.maybe_commit_candidates()
                    } else {
                        Vec::new()
                    };
                for candidate in maybe_commit_txns {
                    self.handle_txn_maybe_commit(origin.clone(), db_name.clone(), candidate);
                }
                let key = IndexedDBDescription {
                    origin,
                    name: db_name,
                };
                self.maybe_resume_pending_upgrade_reverts(&key);
                self.maybe_close_pending_connections(&key);
                self.maybe_resume_pending_upgrade(key.clone());
                self.maybe_resume_pending_delete(key.clone());
                self.resume_pending_commits(&key);
            },
            SyncOperation::CreateTransaction {
                connection,
                sender,
                origin,
                db_name,
                mode,
                scope,
            } => {
                let key = IndexedDBDescription {
                    origin: origin.clone(),
                    name: db_name.clone(),
                };
                // A close-pending connection cannot create new transactions.
                let close_pending = self
                    .connections
                    .get(&key)
                    .and_then(|connections| connections.get(&connection))
                    .is_none_or(|connection| connection.close_pending);
                if close_pending {
                    let _ = sender.send(Err(BackendError::Abort));
                    return;
                }
                if let Some(db) = self.databases.get_mut(&key) {
                    let transaction_id = self.serial_number_counter;
                    self.serial_number_counter += 1;
                    db.register_transaction(owner, transaction_id, mode, scope);
                    db.set_transaction_connection(transaction_id, connection);
                    db.schedule_transactions(origin, &db_name);
                    let _ = sender.send(Ok(transaction_id));
                } else {
                    let _ = sender.send(Err(BackendError::DbNotFound));
                }
            },
            SyncOperation::NotifyEndOfVersionChange {
                name,
                id,
                old_version,
                origin,
            } => {
                self.handle_version_change_done(name, id, old_version, origin);
            },
        }
    }

    /// Handling for the `Abort` message which will call [`Self::abort`] if the transaction
    /// being aborted is not ongoing. If the transaction is in process, abort is delayed until
    /// the batch finishes.
    fn handle_abort(
        &mut self,
        abort_callback: GenericCallback<TxnCompleteMsg>,
        origin: WebStorageArea,
        database_name: String,
        transaction: u64,
    ) {
        let message = || TxnCompleteMsg {
            origin: origin.origin.clone(),
            db_name: database_name.clone(),
            txn: transaction,
            result: Err(BackendError::Abort),
        };

        let Some(database) = self.get_database_mut(origin.clone(), database_name.clone()) else {
            // We didn't find the database, so just treat the transaction as aborted.
            if abort_callback.send(message()).is_err() {
                error!(
                    "Failed to send abort completion for database \
                    '{database_name}' transaction {transaction}.",
                );
            }
            return;
        };

        database
            .pending_abort_callbacks
            .entry(transaction)
            .or_default()
            .push(abort_callback);

        // If the transaction is running wait to abort until after it finishes to actually
        // abort.
        if database.running_readwrite == Some(transaction) ||
            database.running_readonly.contains(&transaction)
        {
            return;
        }

        database.abort(&origin, &database_name, transaction);
    }

    fn collect_memory_reports(&self) -> Vec<Report> {
        let mut reports = vec![];
        perform_memory_report(|ops| {
            reports.push(Report {
                path: path!["indexeddb"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: self.connections.size_of(ops) +
                    self.databases.size_of(ops) +
                    self.connection_queues.size_of(ops),
            });
        });
        reports
    }
}

#[cfg(test)]
mod tests {
    use profile_traits::generic_callback::GenericCallback;
    use serde::{Deserialize, Serialize};
    use servo_base::generic_channel::{self, GenericReceiver};
    use servo_base::threadpool::ThreadPool;
    use servo_url::ImmutableOrigin;
    use storage_traits::indexeddb::{
        AsyncOperation, AsyncReadWriteOperation, AsyncSchemaOperation, BackendError, BackendResult,
        IndexBackfillChunk, IndexedDBCommand, IndexedDBKeyType, IndexedDBTxnMode, KeyPath,
        PutItemResult, TxnCompleteMsg,
    };
    use url::Host;

    use super::{IndexedDBDescription, IndexedDBEnvironment, WebStorageArea};
    use crate::indexeddb::engines::SqliteEngine;

    fn test_origin() -> ImmutableOrigin {
        ImmutableOrigin::Tuple(
            "test_origin".to_string(),
            Host::Domain("localhost".to_string()),
            80,
        )
    }

    #[test]
    fn test_restore_object_stores_removes_created_store_and_indexes() {
        let base_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let thread_pool = ThreadPool::global();
        let description = IndexedDBDescription {
            name: "test_db".to_string(),
            origin: test_origin().into(),
        };
        let engine = SqliteEngine::new(
            base_dir.path().canonicalize().unwrap(),
            true,
            &description,
            thread_pool,
        )
        .unwrap();
        let (sender, _receiver) = generic_channel::channel().unwrap();
        let mut env = IndexedDBEnvironment::new(engine, sender);

        let object_stores = env.object_stores().unwrap();
        assert!(object_stores.is_empty());

        env.create_object_store("not_books", None, false).unwrap();
        env.create_index(
            "not_books",
            "not_by_author".to_string(),
            KeyPath::String("author".to_string()),
            false,
            false,
        )
        .unwrap();

        env.restore_object_stores(&object_stores).unwrap();

        assert_eq!(env.object_store_names().unwrap(), Vec::<String>::new());
    }

    #[test]
    fn test_abort_transaction_restores_readwrite_key_generator_current_number() {
        let base_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let thread_pool = ThreadPool::global();
        let description = IndexedDBDescription {
            name: "test_db".to_string(),
            origin: test_origin().into(),
        };
        let engine = SqliteEngine::new(
            base_dir.path().canonicalize().unwrap(),
            true,
            &description,
            thread_pool,
        )
        .unwrap();
        let (sender, _receiver) = generic_channel::channel().unwrap();
        let mut env = IndexedDBEnvironment::new(engine, sender);

        env.create_object_store("books", None, true).unwrap();
        assert_eq!(env.key_generator_current_number("books"), Some(1));

        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        env.txn_info.get_mut(&1).unwrap().started = true;
        env.set_key_generator_current_number("books", 345680)
            .unwrap();

        env.abort_transaction(1);

        assert_eq!(env.key_generator_current_number("books"), Some(1));
    }

    fn callback_channel<T>() -> (GenericReceiver<T>, GenericCallback<T>)
    where
        T: for<'de> Deserialize<'de> + Serialize + Send + Sync,
    {
        let (sender, receiver) = generic_channel::channel().unwrap();
        let callback = GenericCallback::new(move |result| {
            let _ = sender.send(result.unwrap());
        })
        .unwrap();
        (receiver, callback)
    }

    fn environment_for_cleanup_test() -> (
        IndexedDBEnvironment<SqliteEngine>,
        WebStorageArea,
        tempfile::TempDir,
    ) {
        let base_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let thread_pool = ThreadPool::global();
        let description = IndexedDBDescription {
            name: "test_db".to_string(),
            origin: test_origin().into(),
        };
        let origin = description.origin.clone();
        let engine = SqliteEngine::new(
            base_dir.path().canonicalize().unwrap(),
            true,
            &description,
            thread_pool,
        )
        .unwrap();
        let (sender, _receiver) = generic_channel::channel().unwrap();
        let env = IndexedDBEnvironment::new(engine, sender);
        (env, origin, base_dir)
    }

    #[test]
    fn test_revoke_owner_transactions_cleans_scheduling_metadata() {
        let (mut env, origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, false).unwrap();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            2,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        assert!(!env.can_start_by_spec(2));

        env.revoke_owner_transactions(
            servo_base::id::TEST_PIPELINE_ID,
            &origin,
            "test_db",
        );

        assert!(env.txn_info.is_empty());
        assert!(env.transactions.is_empty());
        assert!(env.queued_readonly.is_empty());
        assert!(env.queued_readwrite.is_empty());
        assert!(env.pending_abort_callbacks.is_empty());

        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            3,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        assert!(env.can_start_by_spec(3));
    }

    #[test]
    fn test_abort_keeps_metadata_until_transaction_finished_for_live_owner() {
        let (mut env, origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, false).unwrap();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        env.pending_abort_callbacks.entry(1).or_default();
        assert!(env.abort(&origin, "test_db", 1));
        assert!(env.txn_info.get(&1).is_some_and(|info| info.live));

        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            2,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        assert!(!env.can_start_by_spec(2));

        env.finish_transaction(1);
        assert!(!env.txn_info.contains_key(&1));
        assert!(env.can_start_by_spec(2));
    }

    #[test]
    fn test_abort_transaction_is_idempotent_for_key_generator() {
        let (mut env, _origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, true).unwrap();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        env.txn_info.get_mut(&1).unwrap().started = true;
        env.set_key_generator_current_number("books", 100).unwrap();
        env.abort_transaction(1);
        assert_eq!(env.key_generator_current_number("books"), Some(1));

        env.set_key_generator_current_number("books", 50).unwrap();
        env.abort_transaction(1);
        assert_eq!(env.key_generator_current_number("books"), Some(50));
    }

    #[test]
    fn test_abort_before_start_does_not_restore_stale_key_generator_snapshot() {
        let (mut env, _origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, true).unwrap();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        // Simulate another transaction committing a key generator increment
        // before this transaction ever starts a backend batch.
        env.set_key_generator_current_number("books", 7).unwrap();
        env.abort_transaction(1);
        assert_eq!(env.key_generator_current_number("books"), Some(7));
    }

    #[test]
    fn test_revoke_after_abort_cleans_metadata_without_keygen_rollback() {
        let (mut env, origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, true).unwrap();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        env.txn_info.get_mut(&1).unwrap().started = true;
        env.set_key_generator_current_number("books", 100).unwrap();
        env.abort_transaction(1);
        assert_eq!(env.key_generator_current_number("books"), Some(1));
        assert!(env.txn_info.contains_key(&1));

        env.set_key_generator_current_number("books", 50).unwrap();
        env.revoke_owner_transactions(
            servo_base::id::TEST_PIPELINE_ID,
            &origin,
            "test_db",
        );
        assert_eq!(env.key_generator_current_number("books"), Some(50));
        assert!(!env.txn_info.contains_key(&1));
    }

    #[test]
    fn test_committed_transaction_is_not_rolled_back_by_late_abort_or_revoke() {
        let (mut env, origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, true).unwrap();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        env.txn_info.get_mut(&1).unwrap().started = true;
        env.set_key_generator_current_number("books", 50).unwrap();
        env.commit_engine_transaction(1).unwrap();
        assert!(env.txn_info.get(&1).is_some_and(|info| info.committed));
        assert!(!env.can_notify_txn_maybe_commit(1));

        env.abort_transaction(1);
        assert_eq!(env.key_generator_current_number("books"), Some(50));
        env.revoke_owner_transactions(
            servo_base::id::TEST_PIPELINE_ID,
            &origin,
            "test_db",
        );
        assert_eq!(env.key_generator_current_number("books"), Some(50));
        assert!(!env.txn_info.contains_key(&1));
    }

    #[test]
    fn test_aborted_transaction_does_not_notify_maybe_commit() {
        let (mut env, origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, false).unwrap();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        env.pending_abort_callbacks.entry(1).or_default();
        assert!(env.abort(&origin, "test_db", 1));
        assert!(!env.can_notify_txn_maybe_commit(1));
        env.finish_transaction(1);
    }

    #[test]
    fn test_transaction_tracks_connection_for_close_lifecycle() {
        let (mut env, _origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, false).unwrap();
        let connection = uuid::Uuid::new_v4();
        let other_connection = uuid::Uuid::new_v4();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        env.set_transaction_connection(1, connection);
        assert!(env.connection_has_live_transactions(connection));
        assert!(!env.connection_has_live_transactions(other_connection));
        env.finish_transaction(1);
        assert!(!env.connection_has_live_transactions(connection));
    }

    #[test]
    fn test_finish_transaction_rolls_back_uncommitted_transaction() {
        let (mut env, _origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, true).unwrap();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        env.txn_info.get_mut(&1).unwrap().started = true;
        env.set_key_generator_current_number("books", 99).unwrap();
        env.finish_transaction(1);
        assert_eq!(env.key_generator_current_number("books"), Some(1));
        assert!(env.transactions.is_empty());
        assert!(env.txn_info.is_empty());
    }

    #[test]
    fn test_create_index_backfill_barrier_and_batch_order() {
        let base_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let description = IndexedDBDescription {
            name: "test_db".to_string(),
            origin: test_origin().into(),
        };
        let origin = description.origin.clone();
        let engine = SqliteEngine::new(
            base_dir.path().canonicalize().unwrap(),
            true,
            &description,
            ThreadPool::global(),
        )
        .unwrap();
        let (sender, receiver) = generic_channel::channel().unwrap();
        let mut env = IndexedDBEnvironment::new(engine, sender);
        env.create_object_store("books", None, false).unwrap();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Versionchange,
            vec!["books".to_string()],
        );

        let put_operation = |callback| {
            AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                callback,
                key: Some(IndexedDBKeyType::Number(1.0)),
                value: vec![1, 2, 3],
                should_overwrite: false,
                key_generator_current_number: None,
                index_keys: vec![],
            })
        };
        let (put1_rx, put1_callback) = callback_channel::<BackendResult<PutItemResult>>();
        env.queue_operation("books", 1, IndexedDBTxnMode::Versionchange, put_operation(put1_callback));
        let (create_rx, create_callback) =
            callback_channel::<BackendResult<Option<IndexBackfillChunk>>>();
        env.queue_operation(
            "books",
            1,
            IndexedDBTxnMode::Versionchange,
            AsyncOperation::Schema(AsyncSchemaOperation::CreateIndex {
                callback: create_callback,
                index_name: "idx".to_string(),
                key_path: KeyPath::String("x".to_string()),
                unique: false,
                multi_entry: false,
            }),
        );
        let (put2_rx, put2_callback) = callback_channel::<BackendResult<PutItemResult>>();
        env.queue_operation("books", 1, IndexedDBTxnMode::Versionchange, put_operation(put2_callback));

        env.schedule_transactions(origin.clone(), "test_db");
        let chunk = create_rx.recv().unwrap().unwrap().unwrap();
        assert_eq!(chunk.records.len(), 1);
        assert_eq!(chunk.records[0].primary_key, IndexedDBKeyType::Number(1.0));
        assert!(chunk.next_after.is_none());
        match receiver.recv().unwrap() {
            IndexedDBCommand::EngineTxnBatchComplete { txn, .. } => assert_eq!(txn, 1),
            other => panic!("Unexpected manager message: {other:?}"),
        }
        // Manager-side batch completion clears the running flag and reschedules.
        env.running_readwrite = None;
        env.schedule_transactions(origin.clone(), "test_db");
        assert!(env.awaiting_index_backfill.contains(&1));
        match put1_rx.try_recv() {
            Ok(result) => assert!(result.is_ok()),
            Err(_) => panic!("put before CreateIndex should have completed"),
        }
        // The request queued after CreateIndex must not run until PopulateIndex.
        assert!(put2_rx.try_recv().is_err());
        assert_eq!(
            env.transactions.get(&1).map(|transaction| transaction.requests.len()),
            Some(1)
        );

        let (populate_rx, populate_callback) =
            callback_channel::<BackendResult<Option<IndexBackfillChunk>>>();
        env.queue_operation(
            "books",
            1,
            IndexedDBTxnMode::Versionchange,
            AsyncOperation::Schema(AsyncSchemaOperation::PopulateIndex {
                callback: populate_callback,
                index_name: "idx".to_string(),
                entries: vec![],
                after_primary_key: None,
            }),
        );
        env.schedule_transactions(origin.clone(), "test_db");
        match receiver.recv().unwrap() {
            IndexedDBCommand::EngineTxnBatchComplete { txn, .. } => assert_eq!(txn, 1),
            other => panic!("Unexpected manager message: {other:?}"),
        }
        env.running_readwrite = None;
        match put2_rx.try_recv() {
            Ok(result) => assert!(result.is_ok()),
            Err(_) => panic!("put after CreateIndex should complete after PopulateIndex"),
        }
        assert!(populate_rx.try_recv().is_err());
        assert!(!env.awaiting_index_backfill.contains(&1));
        env.commit_engine_transaction(1).unwrap();
        env.finish_transaction(1);
        assert_eq!(env.active_write_txn, None);
    }

    #[test]
    fn test_abort_transaction_sends_abort_to_pending_commit_callbacks() {
        let (mut env, origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, false).unwrap();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        let (rx, callback) = callback_channel::<TxnCompleteMsg>();
        env.queue_pending_commit_callback(1, callback, origin.clone(), "test_db".to_string());
        env.abort_transaction(1);
        let message = rx.recv().unwrap();
        assert_eq!(message.txn, 1);
        assert_eq!(message.db_name, "test_db");
        assert_eq!(message.origin, origin.origin);
        assert_eq!(message.result, Err(BackendError::Abort));
        assert!(env.pending_commit_callbacks.is_empty());
    }

    #[test]
    fn test_finish_transaction_sends_ok_to_pending_commit_callbacks_when_committed() {
        let (mut env, origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, false).unwrap();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        let (rx, callback) = callback_channel::<TxnCompleteMsg>();
        env.queue_pending_commit_callback(1, callback, origin.clone(), "test_db".to_string());
        env.commit_engine_transaction(1).unwrap();
        env.finish_transaction(1);
        let message = rx.recv().unwrap();
        assert_eq!(message.txn, 1);
        assert_eq!(message.db_name, "test_db");
        assert_eq!(message.origin, origin.origin);
        assert!(message.result.is_ok());
        assert!(env.pending_commit_callbacks.is_empty());
        assert!(env.txn_info.is_empty());
        assert!(env.transactions.is_empty());
    }

    #[test]
    fn test_deferred_abort_drains_pending_commit_callbacks_once() {
        let (mut env, origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, false).unwrap();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        env.pending_abort_callbacks.entry(1).or_default();
        let (rx, callback) = callback_channel::<TxnCompleteMsg>();
        env.queue_pending_commit_callback(1, callback, origin.clone(), "test_db".to_string());
        assert!(env.abort(&origin, "test_db", 1));
        let message = rx.recv().unwrap();
        assert_eq!(message.txn, 1);
        assert_eq!(message.result, Err(BackendError::Abort));
        assert!(rx.try_recv().is_err());
        assert!(env.pending_commit_callbacks.is_empty());
    }

    #[test]
    fn test_close_lifecycle_waits_for_aborted_transaction_finish() {
        let (mut env, _origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, false).unwrap();
        let connection = uuid::Uuid::new_v4();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        env.set_transaction_connection(1, connection);
        env.abort_transaction(1);
        assert!(env.connection_has_live_transactions(connection));
        env.finish_transaction(1);
        assert!(!env.connection_has_live_transactions(connection));

        // Transactions without a connection (upgrade transactions) must not be
        // attributed to arbitrary connections.
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            2,
            IndexedDBTxnMode::Versionchange,
            vec!["books".to_string()],
        );
        assert!(!env.connection_has_live_transactions(uuid::Uuid::new_v4()));
        env.finish_transaction(2);
    }

    #[test]
    fn test_running_transaction_finish_defers_close_cleanup() {
        let (mut env, _origin, _dir) = environment_for_cleanup_test();
        env.create_object_store("books", None, false).unwrap();
        let connection = uuid::Uuid::new_v4();
        env.register_transaction(
            servo_base::id::TEST_PIPELINE_ID,
            1,
            IndexedDBTxnMode::Readwrite,
            vec!["books".to_string()],
        );
        env.set_transaction_connection(1, connection);
        env.running_readwrite = Some(1);
        env.finish_transaction(1);
        assert!(env.pending_finish_transactions.contains(&1));
        assert!(env.txn_info.get(&1).is_some_and(|info| !info.live));
        assert!(env.connection_has_live_transactions(connection));
        assert!(!env.can_notify_txn_maybe_commit(1));

        env.running_readwrite = None;
        env.finish_transaction(1);
        assert!(!env.connection_has_live_transactions(connection));
        assert!(env.txn_info.is_empty());
        assert!(env.transactions.is_empty());
    }
}
