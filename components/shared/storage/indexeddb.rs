/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cmp::{Ordering, PartialEq, PartialOrd};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt::{Debug, Display, Formatter};

use malloc_size_of_derive::MallocSizeOf;
use profile_traits::generic_callback::GenericCallback;
use profile_traits::mem::ReportsChan;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::GenericSender;
use servo_url::origin::ImmutableOrigin;
use uuid::Uuid;

use crate::webstorage_thread::WebStorageArea;

/// Serialized backend error string. `Box<dyn Error>` is neither cloneable nor
/// serializable across the storage IPC boundary, so backend errors are
/// converted to strings before being sent to script.
pub type DbError = String;
/// A DbResult wraps any part of a call that has to reach into the backend (in this case sqlite.rs)
/// These errors could be anything, depending on the backend
pub type DbResult<T> = Result<T, DbError>;

/// Any error from the backend, a super-set of [`DbError`]
#[derive(Clone, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum BackendError {
    /// The requested database does not exist
    DbNotFound,
    /// The requested object store does not exist
    StoreNotFound,
    /// The storage quota was exceeded
    QuotaExceeded,
    /// A unique index constraint was violated
    ConstraintError,
    /// The transaction was aborted
    Abort,

    DbErr(DbError),
}

impl From<DbError> for BackendError {
    fn from(value: DbError) -> Self {
        BackendError::DbErr(value)
    }
}

impl Display for BackendError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendError::DbNotFound => write!(f, "DbNotFound"),
            BackendError::StoreNotFound => write!(f, "StoreNotFound"),
            BackendError::QuotaExceeded => write!(f, "QuotaExceeded"),
            BackendError::ConstraintError => write!(f, "ConstraintError"),
            BackendError::Abort => write!(f, "Abort"),
            BackendError::DbErr(err) => write!(f, "{err}"),
        }
    }
}

impl Error for BackendError {}

pub type BackendResult<T> = Result<T, BackendError>;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, MallocSizeOf, Serialize)]
pub enum KeyPath {
    String(String),
    Sequence(Vec<String>),
}

// https://www.w3.org/TR/IndexedDB-3/#enumdef-idbtransactionmode
#[derive(Clone, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum IndexedDBTxnMode {
    Readonly,
    Readwrite,
    Versionchange,
}

/// <https://www.w3.org/TR/IndexedDB-3/#key-type>
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum IndexedDBKeyType {
    Number(f64),
    String(String),
    /// Binary key bytes. Script converts these to and from `ArrayBuffer`
    /// values according to the IndexedDB key conversion algorithm.
    Binary(Vec<u8>),
    Date(f64),
    Array(Vec<IndexedDBKeyType>),
}

/// <https://www.w3.org/TR/IndexedDB-3/#compare-two-keys>
impl PartialOrd for IndexedDBKeyType {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        // 1. Let ta be the type of a.
        // 2. Let tb be the type of b.

        match (self, other) {
            // Step 3: If ta is array and tb is binary, string, date or number, return 1.
            (
                IndexedDBKeyType::Array(_),
                IndexedDBKeyType::Binary(_) |
                IndexedDBKeyType::Date(_) |
                IndexedDBKeyType::Number(_) |
                IndexedDBKeyType::String(_),
            ) => Some(Ordering::Greater),
            // Step 4: If tb is array and ta is binary, string, date or number, return -1.
            (
                IndexedDBKeyType::Binary(_) |
                IndexedDBKeyType::Date(_) |
                IndexedDBKeyType::Number(_) |
                IndexedDBKeyType::String(_),
                IndexedDBKeyType::Array(_),
            ) => Some(Ordering::Less),
            // Step 5: If ta is binary and tb is string, date or number, return 1.
            (
                IndexedDBKeyType::Binary(_),
                IndexedDBKeyType::String(_) |
                IndexedDBKeyType::Date(_) |
                IndexedDBKeyType::Number(_),
            ) => Some(Ordering::Greater),
            // Step 6: If tb is binary and ta is string, date or number, return -1.
            (
                IndexedDBKeyType::String(_) |
                IndexedDBKeyType::Date(_) |
                IndexedDBKeyType::Number(_),
                IndexedDBKeyType::Binary(_),
            ) => Some(Ordering::Less),
            // Step 7: If ta is string and tb is date or number, return 1.
            (
                IndexedDBKeyType::String(_),
                IndexedDBKeyType::Date(_) | IndexedDBKeyType::Number(_),
            ) => Some(Ordering::Greater),
            // Step 8: If tb is string and ta is date or number, return -1.
            (
                IndexedDBKeyType::Date(_) | IndexedDBKeyType::Number(_),
                IndexedDBKeyType::String(_),
            ) => Some(Ordering::Less),
            // Step 9: If ta is date and tb is number, return 1.
            (IndexedDBKeyType::Date(_), IndexedDBKeyType::Number(_)) => Some(Ordering::Greater),
            // Step 10: If tb is date and ta is number, return -1.
            (IndexedDBKeyType::Number(_), IndexedDBKeyType::Date(_)) => Some(Ordering::Less),
            // ECMAScript numeric comparison: valid keys never contain NaN,
            // and `partial_cmp` treats -0.0 and 0.0 as equal.
            (IndexedDBKeyType::Number(a), IndexedDBKeyType::Number(b)) |
            (IndexedDBKeyType::Date(a), IndexedDBKeyType::Date(b)) => a.partial_cmp(b),
            // ECMAScript string comparison compares UTF-16 code units, which
            // differs from Rust's UTF-8 code point ordering for supplementary
            // characters (e.g. U+10000 < U+E000 in UTF-16, but not by code point).
            (IndexedDBKeyType::String(a), IndexedDBKeyType::String(b)) => {
                Some(a.encode_utf16().cmp(b.encode_utf16()))
            },
            // Binary keys are compared lexicographically by byte.
            (IndexedDBKeyType::Binary(a), IndexedDBKeyType::Binary(b)) => {
                Some(a.as_slice().cmp(b.as_slice()))
            },
            // Arrays are compared lexicographically; if all shared elements are
            // equal, the shorter array is less than the longer one.
            (IndexedDBKeyType::Array(a), IndexedDBKeyType::Array(b)) => {
                for (left, right) in a.iter().zip(b.iter()) {
                    match left.partial_cmp(right) {
                        Some(Ordering::Equal) => {},
                        other => return other,
                    }
                }
                Some(a.len().cmp(&b.len()))
            },
            // No catch-all is used, rust ensures that all variants are handled
        }
    }
}

impl PartialEq for IndexedDBKeyType {
    fn eq(&self, other: &Self) -> bool {
        let cmp = self.partial_cmp(other);
        match cmp {
            Some(Ordering::Equal) => true,
            Some(Ordering::Less) | Some(Ordering::Greater) => false,
            None => {
                // If we can't compare the two keys, we assume they are not equal.
                false
            },
        }
    }
}

/// <https://www.w3.org/TR/IndexedDB-3/#key-range>
#[derive(Clone, Debug, Default, Deserialize, MallocSizeOf, Serialize)]
pub struct IndexedDBKeyRange {
    pub lower: Option<IndexedDBKeyType>,
    pub upper: Option<IndexedDBKeyType>,
    pub lower_open: bool,
    pub upper_open: bool,
}

impl From<IndexedDBKeyType> for IndexedDBKeyRange {
    fn from(key: IndexedDBKeyType) -> Self {
        IndexedDBKeyRange {
            lower: Some(key.clone()),
            upper: Some(key),
            ..Default::default()
        }
    }
}

impl IndexedDBKeyRange {
    pub fn only(key: IndexedDBKeyType) -> Self {
        Self::from(key)
    }

    pub fn new(
        lower: Option<IndexedDBKeyType>,
        upper: Option<IndexedDBKeyType>,
        lower_open: bool,
        upper_open: bool,
    ) -> Self {
        IndexedDBKeyRange {
            lower,
            upper,
            lower_open,
            upper_open,
        }
    }

    pub fn lower_bound(key: IndexedDBKeyType, open: bool) -> Self {
        IndexedDBKeyRange {
            lower: Some(key),
            upper: None,
            lower_open: open,
            upper_open: true,
        }
    }

    pub fn upper_bound(key: IndexedDBKeyType, open: bool) -> Self {
        IndexedDBKeyRange {
            lower: None,
            upper: Some(key),
            lower_open: true,
            upper_open: open,
        }
    }

    // <https://www.w3.org/TR/IndexedDB-3/#in>
    pub fn contains(&self, key: &IndexedDBKeyType) -> bool {
        // A key is in a key range if both of the following conditions are fulfilled:
        // The lower bound is null, or it is less than key,
        // or it is both equal to key and the lower open flag is unset.
        // The upper bound is null, or it is greater than key,
        // or it is both equal to key and the upper open flag is unset
        let lower_bound_condition = self
            .lower
            .as_ref()
            .is_none_or(|lower| lower < key || (!self.lower_open && lower == key));
        let upper_bound_condition = self
            .upper
            .as_ref()
            .is_none_or(|upper| key < upper || (!self.upper_open && key == upper));
        lower_bound_condition && upper_bound_condition
    }

    pub fn is_singleton(&self) -> bool {
        self.lower.is_some() && self.lower == self.upper && !self.lower_open && !self.upper_open
    }

    pub fn as_singleton(&self) -> Option<&IndexedDBKeyType> {
        if self.is_singleton() {
            return Some(self.lower.as_ref().unwrap());
        }
        None
    }
}

/// <https://w3c.github.io/IndexedDB/#record-snapshot>
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct IndexedDBRecord {
    pub key: IndexedDBKeyType,
    pub primary_key: IndexedDBKeyType,
    pub value: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum CursorDirection {
    Next,
    NextUnique,
    Prev,
    PrevUnique,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum IterateSource {
    ObjectStore,
    Index { name: String },
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CursorPosition {
    pub key: IndexedDBKeyType,
    pub primary_key: Option<IndexedDBKeyType>,
}

/// Index keys extracted in script for a stored object-store record.
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct IndexKeys {
    pub index_name: String,
    pub keys: Vec<IndexedDBKeyType>,
}

/// Index keys extracted in script for an existing record during index creation.
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct IndexEntry {
    pub primary_key: IndexedDBKeyType,
    pub keys: Vec<IndexedDBKeyType>,
}

/// Chunk of existing object-store records returned while backfilling an index.
/// `next_after` is the primary key of the last record in the chunk when more
/// records remain in the object store.
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct IndexBackfillChunk {
    pub records: Vec<IndexedDBRecord>,
    pub next_after: Option<IndexedDBKeyType>,
}

/// Result of an `Iterate` operation; `None` means the cursor is exhausted.
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct IterateResult(pub Option<IndexedDBRecord>);

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct IndexedDBIndex {
    pub name: String,
    pub key_path: KeyPath,
    pub multi_entry: bool,
    pub unique: bool,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct IndexedDBObjectStore {
    pub name: String,
    pub key_path: Option<KeyPath>,
    pub has_key_generator: bool,
    pub key_generator_current_number: Option<i64>,
    pub indexes: Vec<IndexedDBIndex>,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum PutItemResult {
    Key(IndexedDBKeyType),
    CannotOverwrite,
    ConstraintError,
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum AsyncReadOnlyOperation {
    /// Gets the value associated with the given key in the associated idb data
    GetKey {
        callback: GenericCallback<BackendResult<Option<IndexedDBKeyType>>>,
        key_range: IndexedDBKeyRange,
    },
    GetItem {
        callback: GenericCallback<BackendResult<Option<Vec<u8>>>>,
        key_range: IndexedDBKeyRange,
    },

    GetAllKeys {
        callback: GenericCallback<BackendResult<Vec<IndexedDBKeyType>>>,
        key_range: IndexedDBKeyRange,
        count: Option<u32>,
    },
    GetAllItems {
        callback: GenericCallback<BackendResult<Vec<Vec<u8>>>>,
        key_range: IndexedDBKeyRange,
        count: Option<u32>,
    },

    Count {
        callback: GenericCallback<BackendResult<u64>>,
        key_range: IndexedDBKeyRange,
    },
    Iterate {
        callback: GenericCallback<BackendResult<IterateResult>>,
        source: IterateSource,
        key_range: IndexedDBKeyRange,
        direction: CursorDirection,
        position: Option<CursorPosition>,
        key: Option<IndexedDBKeyType>,
        primary_key: Option<IndexedDBKeyType>,
        count: u32,
        key_only: bool,
    },
}

impl AsyncReadOnlyOperation {
    fn notify_error(&self, error: BackendError) {
        let _ = match self {
            Self::GetKey { callback, .. } => callback.send(Err(error)),
            Self::GetItem { callback, .. } => callback.send(Err(error)),
            Self::GetAllKeys { callback, .. } => callback.send(Err(error)),
            Self::GetAllItems { callback, .. } => callback.send(Err(error)),
            Self::Count { callback, .. } => callback.send(Err(error)),
            Self::Iterate { callback, .. } => callback.send(Err(error)),
        };
    }
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum AsyncReadWriteOperation {
    /// Sets the value of the given key in the associated idb data
    PutItem {
        callback: GenericCallback<BackendResult<PutItemResult>>,
        key: Option<IndexedDBKeyType>,
        value: Vec<u8>,
        should_overwrite: bool,
        /// New object store key generator current number to persist if the put succeeds.
        key_generator_current_number: Option<i64>,
        /// Index keys extracted from the value in script.
        index_keys: Vec<IndexKeys>,
    },

    /// Removes the key/value pair for the given key in the associated idb data
    RemoveItem {
        callback: GenericCallback<BackendResult<()>>,
        key_range: IndexedDBKeyRange,
    },
    /// Clears all key/value pairs in the associated idb data
    Clear(GenericCallback<BackendResult<()>>),
}

impl AsyncReadWriteOperation {
    fn notify_error(&self, error: BackendError) {
        let _ = match self {
            Self::PutItem { callback, .. } => callback.send(Err(error)),
            Self::RemoveItem { callback, .. } => callback.send(Err(error)),
            Self::Clear(callback) => callback.send(Err(error)),
        };
    }
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum AsyncSchemaOperation {
    /// Creates a new index and returns the first chunk of existing records so
    /// script can extract the index keys and send `PopulateIndex` operations.
    CreateIndex {
        callback: GenericCallback<BackendResult<Option<IndexBackfillChunk>>>,
        index_name: String,
        key_path: KeyPath,
        unique: bool,
        multi_entry: bool,
    },
    /// Populates a newly created index with keys extracted in script. When
    /// `after_primary_key` is set, the callback receives the next chunk of
    /// existing records (`Ok(Some(chunk))`) or `Ok(None)` when no further
    /// records remain; script must answer any response with a final
    /// `PopulateIndex` whose `after_primary_key` is `None` to release the
    /// backfill barrier.
    PopulateIndex {
        callback: GenericCallback<BackendResult<Option<IndexBackfillChunk>>>,
        index_name: String,
        entries: Vec<IndexEntry>,
        after_primary_key: Option<IndexedDBKeyType>,
    },
    /// Rename an index
    RenameIndex {
        callback: GenericCallback<BackendError>,
        index_name: String,
        new_name: String,
    },
    /// Delete an index
    DeleteIndex {
        callback: GenericCallback<BackendError>,
        index_name: String,
    },
    /// Creates a new store for the database
    CreateObjectStore {
        callback: GenericCallback<BackendError>,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    },
    /// Rename an existing object store in the database
    RenameObjectStore {
        callback: GenericCallback<BackendError>,
        new_name: String,
    },
    /// Delete an existing object store in the database
    DeleteObjectStore {
        callback: GenericCallback<BackendError>,
    },
}

impl AsyncSchemaOperation {
    pub fn notify_error(&self, error: BackendError) {
        match self {
            AsyncSchemaOperation::CreateIndex { callback, .. } |
            AsyncSchemaOperation::PopulateIndex { callback, .. } => {
                let _ = callback.send(Err(error));
            },
            AsyncSchemaOperation::RenameIndex { callback, .. } |
            AsyncSchemaOperation::DeleteIndex { callback, .. } |
            AsyncSchemaOperation::CreateObjectStore { callback, .. } |
            AsyncSchemaOperation::RenameObjectStore { callback, .. } |
            AsyncSchemaOperation::DeleteObjectStore { callback, .. } => {
                let _ = callback.send(error);
            },
        };
    }
}

/// Operations that are not executed instantly, but rather added to a
/// queue that is eventually run.
#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum AsyncOperation {
    ReadOnly(AsyncReadOnlyOperation),
    ReadWrite(AsyncReadWriteOperation),
    Schema(AsyncSchemaOperation),
}

impl AsyncOperation {
    pub fn notify_error(&self, error: BackendError) {
        match self {
            Self::ReadOnly(operation) => operation.notify_error(error),
            Self::ReadWrite(operation) => operation.notify_error(error),
            Self::Schema(operation) => operation.notify_error(error),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum CreateObjectResult {
    Created,
    AlreadyExists,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
/// Messaging used in the context of connection lifecycle management.
pub enum ConnectionMsg {
    /// Error if a DB is opened for a version lower than the current db version.
    VersionError { name: String, id: Uuid },
    /// Opening a connection was aborted.
    AbortError { name: String, id: Uuid },
    /// A newly created connection with a version,
    /// updgraded or not.
    Connection {
        name: String,
        id: Uuid,
        version: u64,
        upgraded: bool,
        // https://w3c.github.io/IndexedDB/#upgrade-transaction-steps
        // Step 3. Set transaction’s scope to connection’s object store set.
        object_store_names: Vec<String>,
    },
    /// An upgrade transaction for a version started.
    Upgrade {
        name: String,
        id: Uuid,
        version: u64,
        old_version: u64,
        transaction: u64,
        // https://w3c.github.io/IndexedDB/#upgrade-transaction-steps
        // Step 3. Set transaction’s scope to connection’s object store set.
        object_store_names: Vec<String>,
    },
    /// A `versionchange` event should be fired for a connection or delete request.
    VersionChange {
        /// The id of the connection or request.
        id: Uuid,
        /// The name of the connection or request.
        name: String,
        /// The requested new version, or `None` for database deletion.
        version: Option<u64>,
        old_version: u64,
    },
    /// A `blocked` event should be fired for an open or delete request.
    Blocked {
        name: String,
        id: Uuid,
        /// The requested new version, or `None` for database deletion.
        version: Option<u64>,
        old_version: u64,
    },
    /// A connection closed. If `forced` is true, fire a `close` event at the
    /// connection; in all cases the script can release its request entry.
    Close {
        name: String,
        id: Uuid,
        forced: bool,
    },
    /// Database deletion completed successfully.
    DeleteSuccess {
        name: String,
        id: Uuid,
        version: u64,
    },
    /// A backend error related to the database occurred.
    DatabaseError {
        name: String,
        id: Uuid,
        error: BackendError,
    },
    /// Ask script to recheck whether a transaction can commit now.
    TxnMaybeCommit { db_name: String, txn: u64 },
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct TxnCompleteMsg {
    pub origin: ImmutableOrigin,
    pub db_name: String,
    pub txn: u64,
    pub result: BackendResult<()>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct DatabaseInfo {
    pub name: String,
    pub version: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum SyncOperation<K = ImmutableOrigin> {
    /// Gets existing databases.
    GetDatabases(GenericCallback<BackendResult<Vec<DatabaseInfo>>>, K),
    /// Get object store info
    GetObjectStore(
        GenericSender<BackendResult<IndexedDBObjectStore>>,
        K,
        String, // Database
        String, // Store
    ),
    /// Commits changes of a transaction to the database
    Commit(
        GenericCallback<TxnCompleteMsg>,
        K,
        String, // Database
        u64,    // Transaction serial number
    ),
    /// Aborts a transaction in the backend
    Abort(
        GenericCallback<TxnCompleteMsg>,
        K,
        String, // Database
        u64,    // Transaction serial number
    ),
    /// Upgrade transaction finished after its event was fired in script.
    UpgradeTransactionFinished {
        origin: K,
        db_name: String,
        txn: u64,
        committed: bool,
    },
    /// <https://w3c.github.io/IndexedDB/#transaction-lifetime
    /// Step 3:
    /// When each request associated with a transaction is processed,
    /// a success or error event will be fired. While the event is
    /// being dispatched, the transaction state is set to active, allowing
    /// additional requests to be made against the transaction. Once the
    /// event dispatch is complete, the transaction’s state is set to inactive again.
    RequestHandled {
        origin: K,
        db_name: String,
        txn: u64,
        request_id: u64,
    },
    CreateTransaction {
        connection: Uuid,
        sender: GenericSender<BackendResult<u64>>,
        origin: K,
        db_name: String,
        mode: IndexedDBTxnMode,
        scope: Vec<String>,
    },
    TransactionFinished {
        origin: K,
        db_name: String,
        txn: u64,
    },

    CloseDatabase(
        K,
        Uuid,
        String, // Database
        bool,   // Forced close
    ),

    OpenDatabase(
        // Callback for the result.
        GenericCallback<ConnectionMsg>,
        // Origin of the request.
        K,
        // Name of the database.
        String,
        // Requested db version(optional).
        Option<u64>,
        // The id of the request.
        Uuid,
    ),

    /// Deletes the database
    DeleteDatabase(
        GenericCallback<ConnectionMsg>,
        K,
        // Database name.
        String,
        Uuid,
    ),

    /// Abort pending database upgrades
    AbortPendingUpgrades {
        pending_upgrades: HashMap<String, HashSet<Uuid>>,
        origin: K,
    },

    NotifyEndOfVersionChange {
        id: Uuid,
        name: String,
        old_version: u64,
        origin: K,
    },
}

#[derive(Debug, Deserialize, Serialize)]
pub enum IndexedDBThreadMsg<K = ImmutableOrigin> {
    Sync(SyncOperation<K>),
    Async(
        K,
        String, // Database
        String, // ObjectStore
        u64,    // Serial number of the transaction that requests this operation
        u64,    // Monotonic request id in the transaction
        IndexedDBTxnMode,
        AsyncOperation,
    ),
    AsyncSchemaOperation {
        origin: K,
        database_name: String,
        store_name: String,
        operation: AsyncSchemaOperation,
        transaction_serial_number: u64,
    },
}

// Only browser and engine code holds a sender for this channel.
#[derive(Debug, Deserialize, Serialize)]
pub enum IndexedDBCommand {
    Document(
        servo_base::id::PipelineId,
        IndexedDBThreadMsg<WebStorageArea>,
    ),
    Revoke(servo_base::id::PipelineId),
    Exit(GenericSender<()>),
    EngineTxnBatchComplete {
        origin: WebStorageArea,
        db_name: String,
        txn: u64,
    },

    /// Measure memory used by this thread and send the report over the provided channel.
    CollectMemoryReport(ReportsChan),
}

impl IndexedDBThreadMsg {
    /// Only the browser supplies the storage area used for backend lookups.
    pub fn in_area(self, area: WebStorageArea) -> IndexedDBThreadMsg<WebStorageArea> {
        use SyncOperation as Op;
        match self {
            Self::Async(_, db, store, txn, id, mode, op) => {
                IndexedDBThreadMsg::Async(area, db, store, txn, id, mode, op)
            },
            Self::AsyncSchemaOperation {
                database_name,
                store_name,
                operation,
                transaction_serial_number,
                ..
            } => IndexedDBThreadMsg::AsyncSchemaOperation {
                origin: area,
                database_name,
                store_name,
                operation,
                transaction_serial_number,
            },
            Self::Sync(op) => IndexedDBThreadMsg::Sync(match op {
                Op::GetDatabases(reply, _) => Op::GetDatabases(reply, area),
                Op::GetObjectStore(reply, _, db, store) => {
                    Op::GetObjectStore(reply, area, db, store)
                },
                Op::Commit(reply, _, db, txn) => Op::Commit(reply, area, db, txn),
                Op::Abort(reply, _, db, txn) => Op::Abort(reply, area, db, txn),
                Op::CloseDatabase(_, id, db, forced) => Op::CloseDatabase(area, id, db, forced),
                Op::OpenDatabase(reply, _, db, version, id) => {
                    Op::OpenDatabase(reply, area, db, version, id)
                },
                Op::DeleteDatabase(reply, _, db, id) => Op::DeleteDatabase(reply, area, db, id),
                Op::UpgradeTransactionFinished {
                    db_name,
                    txn,
                    committed,
                    origin: _,
                } => Op::UpgradeTransactionFinished {
                    db_name,
                    txn,
                    committed,
                    origin: area,
                },
                Op::RequestHandled {
                    db_name,
                    txn,
                    request_id,
                    origin: _,
                } => Op::RequestHandled {
                    db_name,
                    txn,
                    request_id,
                    origin: area,
                },
                Op::CreateTransaction {
                    connection,
                    sender,
                    db_name,
                    mode,
                    scope,
                    origin: _,
                } => Op::CreateTransaction {
                    connection,
                    sender,
                    db_name,
                    mode,
                    scope,
                    origin: area,
                },
                Op::TransactionFinished {
                    db_name,
                    txn,
                    origin: _,
                } => Op::TransactionFinished {
                    db_name,
                    txn,
                    origin: area,
                },
                Op::AbortPendingUpgrades {
                    pending_upgrades,
                    origin: _,
                } => Op::AbortPendingUpgrades {
                    pending_upgrades,
                    origin: area,
                },
                Op::NotifyEndOfVersionChange {
                    id,
                    name,
                    old_version,
                    origin: _,
                } => Op::NotifyEndOfVersionChange {
                    id,
                    name,
                    old_version,
                    origin: area,
                },
            }),
        }
    }
}

impl<K> IndexedDBThreadMsg<K> {
    pub fn content_origin(&self) -> &K {
        use SyncOperation as Op;
        match self {
            Self::Async(origin, ..) | Self::AsyncSchemaOperation { origin, .. } => origin,
            Self::Sync(op) => match op {
                Op::GetDatabases(_, origin) |
                Op::GetObjectStore(_, origin, ..) |
                Op::Commit(_, origin, ..) |
                Op::Abort(_, origin, ..) |
                Op::CloseDatabase(origin, ..) |
                Op::OpenDatabase(_, origin, ..) |
                Op::DeleteDatabase(_, origin, ..) |
                Op::UpgradeTransactionFinished { origin, .. } |
                Op::RequestHandled { origin, .. } |
                Op::CreateTransaction { origin, .. } |
                Op::TransactionFinished { origin, .. } |
                Op::AbortPendingUpgrades { origin, .. } |
                Op::NotifyEndOfVersionChange { origin, .. } => origin,
            },
        }
    }

    pub fn reject(self)
    where
        K: Into<ImmutableOrigin>,
    {
        use SyncOperation as Op;
        let err = BackendError::Abort;
        match self {
            Self::Async(.., op) => op.notify_error(err),
            Self::AsyncSchemaOperation { operation, .. } => operation.notify_error(err),
            Self::Sync(op) => match op {
                Op::GetDatabases(reply, _) => {
                    let _ = reply.send(Err(err));
                },
                Op::CreateTransaction { sender: reply, .. } => {
                    let _ = reply.send(Err(err));
                },
                Op::GetObjectStore(reply, ..) => {
                    let _ = reply.send(Err(err));
                },
                Op::DeleteDatabase(reply, _, name, id) => {
                    let _ = reply.send(ConnectionMsg::DatabaseError { name, id, error: err });
                },
                Op::OpenDatabase(reply, _, name, _, id) => {
                    let _ = reply.send(ConnectionMsg::AbortError { name, id });
                },
                Op::Commit(reply, origin, db_name, txn) |
                Op::Abort(reply, origin, db_name, txn) => {
                    let _ = reply.send(TxnCompleteMsg {
                        origin: origin.into(),
                        db_name,
                        txn,
                        result: Err(err),
                    });
                },
                _ => {},
            },
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_as_singleton() {
        let key = IndexedDBKeyType::Number(1.0);
        let key2 = IndexedDBKeyType::Number(2.0);
        let range = IndexedDBKeyRange::only(key.clone());
        assert!(range.is_singleton());
        assert!(range.as_singleton().is_some());
        let range = IndexedDBKeyRange::new(Some(key), Some(key2.clone()), false, false);
        assert!(!range.is_singleton());
        assert!(range.as_singleton().is_none());
        let full_range = IndexedDBKeyRange::new(None, None, false, false);
        assert!(!full_range.is_singleton());
        assert!(full_range.as_singleton().is_none());
    }

    #[test]
    fn test_key_type_ordering() {
        use IndexedDBKeyType::{Array, Binary, Date, Number, String};

        // Type precedence: number < date < string < binary < array.
        assert!(Number(10.0) < Date(0.0));
        assert!(Date(10.0) < String(std::string::String::new()));
        assert!(String("zzz".into()) < Binary(Vec::new()));
        assert!(Binary(vec![255]) < Array(Vec::new()));

        // Number and date comparisons follow numeric ordering; -0 == +0.
        assert_eq!(Number(-0.0).partial_cmp(&Number(0.0)), Some(Ordering::Equal));
        assert!(Number(1.0) < Number(2.0));
        assert!(Date(1.0) < Date(2.0));

        // UTF-16 code unit order: U+10000 starts with 0xD800 < U+E000.
        assert!(String("\u{10000}".into()) < String("\u{E000}".into()));
        assert!(String("a".into()) < String("aa".into()));

        // Binary lexicographic order.
        assert!(Binary(vec![1, 2]) < Binary(vec![1, 2, 0]));
        assert!(Binary(vec![1, 2]) < Binary(vec![1, 3]));

        // Array lexicographic order with recursive key comparison and length tie-break.
        assert!(Array(vec![Number(1.0)]) < Array(vec![Number(1.0), Number(0.0)]));
        assert!(Array(vec![Number(1.0), Number(2.0)]) < Array(vec![Number(2.0)]));
        assert_eq!(
            Array(vec![String("a".into())]).partial_cmp(&Array(vec![String("a".into())])),
            Some(Ordering::Equal)
        );
    }
}
