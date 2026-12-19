/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use log::{info, warn};
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, Error, OpenFlags, OptionalExtension, params};
use sea_query::{Condition, Expr, ExprTrait, IntoCondition, Order, SqliteQueryBuilder};
use sea_query_rusqlite::RusqliteBinder;
use servo_base::threadpool::ThreadPool;
use storage_traits::indexeddb::{
    AsyncOperation, AsyncReadOnlyOperation, AsyncReadWriteOperation, AsyncSchemaOperation,
    BackendError, BackendResult, CreateObjectResult, CursorDirection, CursorPosition,
    IndexBackfillChunk, IndexEntry, IndexKeys, IndexedDBIndex, IndexedDBKeyRange,
    IndexedDBKeyType, IndexedDBRecord, IndexedDBTxnMode, IterateResult, IterateSource, KeyPath,
    PutItemResult,
};

use crate::indexeddb::IndexedDBDescription;
use crate::indexeddb::engines::{KvsEngine, KvsTransaction};
use crate::shared::{DB_INIT_PRAGMAS, DB_PRAGMAS};

mod create;
mod encoding;
mod object_data_model;
mod object_store_index_model;
mod object_store_model;

enum CreateIndexOutcome {
    AlreadyExists,
    Created(IndexBackfillChunk),
}

const MAX_IDLE_CONNECTIONS: usize = 8;
const INDEX_BACKFILL_CHUNK_SIZE: usize = 128;

fn to_backend_error(error: Error) -> BackendError {
    super::super::backend_error_from_sqlite_error(error)
}

fn sqlite_path(path: &Path) -> rusqlite::Result<PathBuf> {
    servo_base::canonicalize_parent_join(path)
        .map_err(|_| rusqlite::Error::InvalidPath(path.to_path_buf()))
}

fn range_to_query(range: IndexedDBKeyRange) -> Condition {
    // Special case for optimization
    if let Some(singleton) = range.as_singleton() {
        let encoded = encoding::serialize(singleton);
        return Expr::column(object_data_model::Column::Key)
            .eq(encoded)
            .into_condition();
    }
    let mut parts = vec![];
    if let Some(upper) = range.upper.as_ref() {
        let upper_bytes = encoding::serialize(upper);
        let query = if range.upper_open {
            Expr::column(object_data_model::Column::Key).lt(upper_bytes)
        } else {
            Expr::column(object_data_model::Column::Key).lte(upper_bytes)
        };
        parts.push(query);
    }
    if let Some(lower) = range.lower.as_ref() {
        let lower_bytes = encoding::serialize(lower);
        let query = if range.lower_open {
            Expr::column(object_data_model::Column::Key).gt(lower_bytes)
        } else {
            Expr::column(object_data_model::Column::Key).gte(lower_bytes)
        };
        parts.push(query);
    }
    let mut condition = Condition::all();
    for part in parts {
        condition = condition.add(part);
    }
    condition
}

#[derive(Default)]
struct TransactionState {
    /// Open readwrite/versionchange SQLite transactions keyed by IndexedDB
    /// transaction id. A connection stays here between request batches until
    /// the IndexedDB transaction commits or aborts.
    connections: HashMap<u64, Connection>,
    /// Transactions whose worker panicked; committing them must fail.
    failed: HashSet<u64>,
    /// Aborts requested while a worker owns the connection; the worker rolls
    /// the connection back instead of storing it.
    aborted: HashSet<u64>,
    /// Transaction workers currently executing a batch or waiting to start.
    /// A transaction is inserted here before its worker is spawned so abort or
    /// commit racing with worker startup observes a consistent state.
    running: HashSet<u64>,
}

#[cfg(test)]
struct TestWorkerGate {
    started: std::sync::Barrier,
    release: std::sync::Barrier,
}

fn lock_transaction_state(state: &Mutex<TransactionState>) -> std::sync::MutexGuard<'_, TransactionState> {
    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub struct SqliteEngine {
    db_path: PathBuf,
    connection: Connection,
    read_pool: Arc<ThreadPool>,
    write_pool: Arc<ThreadPool>,
    /// Idle connections reusable by read-only transaction workers. Owned by this
    /// engine so closing or deleting a database releases every connection with it.
    connections: Arc<Mutex<Vec<Connection>>>,
    transactions: Arc<Mutex<TransactionState>>,
    created_db_path: bool,
    #[cfg(test)]
    worker_gate: Arc<Mutex<Option<Arc<TestWorkerGate>>>>,
}

impl SqliteEngine {
    fn object_store_by_name(
        connection: &Connection,
        store_name: &str,
    ) -> Result<object_store_model::Model, Error> {
        connection.query_row(
            "SELECT * FROM object_store WHERE name = ?",
            params![store_name],
            |row| object_store_model::Model::try_from(row),
        )
    }

    /// Creates an engine whose read and write batches share the supplied
    /// thread pool. The manager serializes write transactions per database, so
    /// a single pool cannot deadlock on two engine-owned pools.
    pub fn new(
        path: PathBuf,
        created: bool,
        db_info: &IndexedDBDescription,
        pool: Arc<ThreadPool>,
    ) -> Result<Self, Error> {
        let db_path = path.join("indexeddb.sqlite");
        let db_path = sqlite_path(&db_path)?;
        let connection = Self::init_db(&db_path, db_info)?;

        Self::configure_connection(&connection)?;

        Ok(Self {
            connection,
            db_path,
            read_pool: pool.clone(),
            write_pool: pool,
            connections: Arc::new(Mutex::new(Vec::new())),
            transactions: Arc::new(Mutex::new(TransactionState::default())),
            created_db_path: created,
            #[cfg(test)]
            worker_gate: Arc::new(Mutex::new(None)),
        })
    }

    fn configure_connection(connection: &Connection) -> Result<(), Error> {
        connection.busy_timeout(Duration::from_secs(5))?;
        for stmt in DB_PRAGMAS {
            connection.execute_batch(stmt)?;
        }
        Ok(())
    }

    /// Returns whether the physical db was created as part of `new`.
    pub(crate) fn created_db_path(&self) -> bool {
        self.created_db_path
    }

    pub(crate) fn stored_version(path: &Path) -> rusqlite::Result<u64> {
        let connection = Connection::open_with_flags(
            sqlite_path(&path.join("indexeddb.sqlite"))?,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        Self::read_version(&connection)
    }

    fn read_version(connection: &Connection) -> rusqlite::Result<u64> {
        let version: i64 =
            connection.query_row("SELECT version FROM database LIMIT 1", [], |row| row.get(0))?;
        Ok(u64::from_ne_bytes(version.to_ne_bytes()))
    }

    fn init_db(path: &Path, db_info: &IndexedDBDescription) -> Result<Connection, Error> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        if connection.table_exists(None, "database")? {
            // Database already exists, no need to initialize
            return Ok(connection);
        }
        info!("Initializing indexeddb database at {:?}", path);
        for stmt in DB_INIT_PRAGMAS {
            // `PRAGMA journal_mode` returns a row, so `execute` would fail with
            // `ExecuteReturnedResults`; `execute_batch` handles result rows and
            // still surfaces real SQLite errors.
            connection.execute_batch(stmt)?;
        }
        create::create_tables(&connection)?;
        // From https://w3c.github.io/IndexedDB/#database-version:
        // "When a database is first created, its version is 0 (zero)."
        connection.execute(
            "INSERT INTO database (name, origin, version) VALUES (?, ?, ?)",
            params![
                db_info.name.to_owned(),
                db_info.origin.origin.ascii_serialization().into_owned(),
                i64::from_ne_bytes(0_u64.to_ne_bytes())
            ],
        )?;
        Ok(connection)
    }

    fn get(
        connection: &Connection,
        store: object_store_model::Model,
        key_range: IndexedDBKeyRange,
    ) -> Result<Option<object_data_model::Model>, Error> {
        let query = range_to_query(key_range);
        let (sql, values) = sea_query::Query::select()
            .from(object_data_model::Column::Table)
            .columns(vec![
                object_data_model::Column::ObjectStoreId,
                object_data_model::Column::Key,
                object_data_model::Column::Data,
            ])
            .and_where(query.and(Expr::col(object_data_model::Column::ObjectStoreId).is(store.id)))
            .order_by(object_data_model::Column::Key, Order::Asc)
            .limit(1)
            .build_rusqlite(SqliteQueryBuilder);
        connection
            .prepare_cached(&sql)?
            .query_one(&*values.as_params(), |row| {
                object_data_model::Model::try_from(row)
            })
            .optional()
    }

    fn get_key(
        connection: &Connection,
        store: object_store_model::Model,
        key_range: IndexedDBKeyRange,
    ) -> Result<Option<Vec<u8>>, Error> {
        let query = range_to_query(key_range);
        let (sql, values) = sea_query::Query::select()
            .from(object_data_model::Column::Table)
            .column(object_data_model::Column::Key)
            .and_where(query.and(Expr::col(object_data_model::Column::ObjectStoreId).is(store.id)))
            .order_by(object_data_model::Column::Key, Order::Asc)
            .limit(1)
            .build_rusqlite(SqliteQueryBuilder);
        Ok(connection
            .prepare_cached(&sql)?
            .query_row(&*values.as_params(), |row| row.get::<_, Vec<u8>>(0))
            .optional()?)
    }

    fn get_item(
        connection: &Connection,
        store: object_store_model::Model,
        key_range: IndexedDBKeyRange,
    ) -> Result<Option<Vec<u8>>, Error> {
        Self::get(connection, store, key_range).map(|opt| opt.map(|model| model.data))
    }

    fn get_all_keys(
        connection: &Connection,
        store: object_store_model::Model,
        key_range: IndexedDBKeyRange,
        count: Option<u32>,
    ) -> Result<Vec<Vec<u8>>, Error> {
        if count == Some(0) {
            return Ok(Vec::new());
        }
        // Project only the key column: the caller never receives the stored
        // payload, so materializing it would scale with unrequested bytes.
        let query = range_to_query(key_range);
        let mut sql_query = sea_query::Query::select();
        sql_query
            .from(object_data_model::Column::Table)
            .column(object_data_model::Column::Key)
            .and_where(query.and(Expr::col(object_data_model::Column::ObjectStoreId).is(store.id)))
            .order_by(object_data_model::Column::Key, Order::Asc);
        if let Some(count) = count {
            sql_query.limit(count as u64);
        }
        let (sql, values) = sql_query.build_rusqlite(SqliteQueryBuilder);
        let mut stmt = connection.prepare_cached(&sql)?;
        let keys = stmt
            .query_and_then(&*values.as_params(), |row| row.get::<_, Vec<u8>>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(keys)
    }

    fn get_all_items(
        connection: &Connection,
        store: object_store_model::Model,
        key_range: IndexedDBKeyRange,
        count: Option<u32>,
    ) -> Result<Vec<Vec<u8>>, Error> {
        if count == Some(0) {
            return Ok(Vec::new());
        }
        let query = range_to_query(key_range);
        let mut sql_query = sea_query::Query::select();
        sql_query
            .from(object_data_model::Column::Table)
            .column(object_data_model::Column::Data)
            .and_where(query.and(Expr::col(object_data_model::Column::ObjectStoreId).is(store.id)))
            .order_by(object_data_model::Column::Key, Order::Asc);
        if let Some(count) = count {
            sql_query.limit(count as u64);
        }
        let (sql, values) = sql_query.build_rusqlite(SqliteQueryBuilder);
        let mut stmt = connection.prepare_cached(&sql)?;
        let items = stmt
            .query_and_then(&*values.as_params(), |row| row.get::<_, Vec<u8>>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(items)
    }

    fn begin_savepoint(connection: &Connection) -> Result<(), Error> {
        connection.execute_batch("SAVEPOINT idb_op_savepoint")
    }

    fn release_savepoint(connection: &Connection) -> Result<(), Error> {
        connection.execute_batch("RELEASE idb_op_savepoint")
    }

    fn rollback_savepoint(connection: &Connection) {
        let _ = connection.execute_batch("ROLLBACK TO idb_op_savepoint; RELEASE idb_op_savepoint");
    }

    fn with_savepoint<T>(
        connection: &Connection,
        body: impl FnOnce() -> Result<T, Error>,
    ) -> Result<T, Error> {
        Self::begin_savepoint(connection)?;
        match body() {
            Ok(value) => match Self::release_savepoint(connection) {
                Ok(()) => Ok(value),
                Err(error) => {
                    Self::rollback_savepoint(connection);
                    Err(error)
                }
            },
            Err(error) => {
                Self::rollback_savepoint(connection);
                Err(error)
            },
        }
    }

    fn invalid_stored_key_error() -> Error {
        Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Blob,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Invalid stored IndexedDB key",
            )),
        )
    }

    fn decode_stored_key(bytes: &[u8]) -> Result<IndexedDBKeyType, Error> {
        encoding::deserialize(bytes).ok_or_else(Self::invalid_stored_key_error)
    }

    fn blob_value(key: &IndexedDBKeyType) -> SqlValue {
        SqlValue::Blob(encoding::serialize(key))
    }

    fn add_range_clauses(
        column: &str,
        range: &IndexedDBKeyRange,
        clauses: &mut Vec<String>,
        values: &mut Vec<SqlValue>,
    ) {
        if let Some(lower) = &range.lower {
            clauses.push(format!(
                "{column} {} ?",
                if range.lower_open { ">" } else { ">=" }
            ));
            values.push(Self::blob_value(lower));
        }
        if let Some(upper) = &range.upper {
            clauses.push(format!(
                "{column} {} ?",
                if range.upper_open { "<" } else { "<=" }
            ));
            values.push(Self::blob_value(upper));
        }
    }

    /// Reads at most one record for a cursor step, using LIMIT/OFFSET instead of
    /// materializing the entire remaining key range in script memory.
    fn iterate_object_store(
        connection: &Connection,
        store: object_store_model::Model,
        key_range: IndexedDBKeyRange,
        direction: CursorDirection,
        position: Option<CursorPosition>,
        key: Option<IndexedDBKeyType>,
        count: u32,
        key_only: bool,
    ) -> Result<Option<IndexedDBRecord>, Error> {
        let reverse = matches!(direction, CursorDirection::Prev | CursorDirection::PrevUnique);
        let mut clauses = vec!["object_store_id = ?".to_string()];
        let mut values = vec![SqlValue::Integer(store.id as i64)];
        Self::add_range_clauses("key", &key_range, &mut clauses, &mut values);
        if let Some(position) = position.as_ref() {
            clauses.push(if reverse { "key < ?".into() } else { "key > ?".into() });
            values.push(Self::blob_value(&position.key));
        }
        if let Some(key) = key.as_ref() {
            clauses.push(if reverse { "key <= ?".into() } else { "key >= ?".into() });
            values.push(Self::blob_value(key));
        }
        let offset = count.saturating_sub(1) as i64;
        values.push(SqlValue::Integer(offset));
        let order = if reverse { "DESC" } else { "ASC" };
        let columns = if key_only { "key" } else { "key, data" };
        let sql = format!(
            "SELECT {columns} FROM object_data WHERE {} ORDER BY key {order} LIMIT 1 OFFSET ?",
            clauses.join(" AND ")
        );
        let mut stmt = connection.prepare_cached(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(values.iter()))?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let key_bytes: Vec<u8> = row.get(0)?;
        let data: Vec<u8> = if key_only { Vec::new() } else { row.get(1)? };
        let decoded = Self::decode_stored_key(&key_bytes)?;
        Ok(Some(IndexedDBRecord {
            key: decoded.clone(),
            primary_key: decoded,
            value: data,
        }))
    }

    /// Inserts a row into `unique_index_data`, relying on its
    /// `PRIMARY KEY (index_id, value)` schema constraint (see `create.rs`).
    /// Returns `false` when another primary key already owns the same index key.
    fn insert_unique_index_entry(
        connection: &Connection,
        index_id: i32,
        serialized_index_key: &[u8],
        store_id: i32,
        serialized_key: &[u8],
    ) -> Result<bool, Error> {
        let inserted = connection.execute(
            "INSERT INTO unique_index_data (index_id, value, object_store_id, object_data_key, value_locale) VALUES (?, ?, ?, ?, NULL) ON CONFLICT(index_id, value) DO NOTHING",
            params![index_id, serialized_index_key, store_id, serialized_key],
        )?;
        if inserted > 0 {
            return Ok(true);
        }
        // A duplicate key owned by the same record is allowed; a conflict with
        // another primary key is a unique index constraint violation.
        let existing: Option<Vec<u8>> = connection
            .query_row(
                "SELECT object_data_key FROM unique_index_data WHERE index_id = ? AND value = ?",
                params![index_id, serialized_index_key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(existing.as_deref() == Some(serialized_key))
    }

    fn iterate_index(
        connection: &Connection,
        store: object_store_model::Model,
        index_name: &str,
        key_range: IndexedDBKeyRange,
        direction: CursorDirection,
        position: Option<CursorPosition>,
        key: Option<IndexedDBKeyType>,
        primary_key: Option<IndexedDBKeyType>,
        count: u32,
        key_only: bool,
    ) -> Result<Option<IndexedDBRecord>, BackendError> {
        let db_err = |error: Error| to_backend_error(error);
        let index = connection
            .prepare_cached(
                "SELECT * FROM object_store_index WHERE object_store_id = ? AND name = ?",
            )
            .and_then(|mut stmt| {
                stmt.query_row(params![store.id, index_name], |row| {
                    object_store_index_model::Model::try_from(row)
                })
                .optional()
            })
            .map_err(db_err)?;
        let Some(index) = index else {
            return Err(BackendError::StoreNotFound);
        };

        let reverse = matches!(direction, CursorDirection::Prev | CursorDirection::PrevUnique);
        let unique_direction =
            matches!(direction, CursorDirection::NextUnique | CursorDirection::PrevUnique);
        let table = if index.unique_index {
            "unique_index_data"
        } else {
            "index_data"
        };
        let mut clauses = vec![
            "i.index_id = ?".to_string(),
            "EXISTS (SELECT 1 FROM object_data o WHERE o.object_store_id = ? AND o.key = i.object_data_key)".to_string(),
        ];
        let mut values = vec![
            SqlValue::Integer(index.id as i64),
            SqlValue::Integer(store.id as i64),
        ];
        Self::add_range_clauses("i.value", &key_range, &mut clauses, &mut values);

        match (reverse, unique_direction) {
            (false, true) => {
                if let Some(position) = position.as_ref() {
                    clauses.push("i.value > ?".into());
                    values.push(Self::blob_value(&position.key));
                }
                if let Some(key) = key.as_ref() {
                    clauses.push("i.value >= ?".into());
                    values.push(Self::blob_value(key));
                }
            },
            (true, true) => {
                if let Some(position) = position.as_ref() {
                    clauses.push("i.value < ?".into());
                    values.push(Self::blob_value(&position.key));
                }
                if let Some(key) = key.as_ref() {
                    clauses.push("i.value <= ?".into());
                    values.push(Self::blob_value(key));
                }
            },
            (false, false) => {
                if let Some(position) = position.as_ref() {
                    if let Some(position_pk) = position.primary_key.as_ref() {
                        clauses.push(
                            "(i.value > ? OR (i.value = ? AND i.object_data_key > ?))".into(),
                        );
                        values.push(Self::blob_value(&position.key));
                        values.push(Self::blob_value(&position.key));
                        values.push(Self::blob_value(position_pk));
                    } else {
                        clauses.push("i.value > ?".into());
                        values.push(Self::blob_value(&position.key));
                    }
                }
                if let Some(key) = key.as_ref() {
                    if let Some(primary_key) = primary_key.as_ref() {
                        clauses.push(
                            "(i.value > ? OR (i.value = ? AND i.object_data_key >= ?))".into(),
                        );
                        values.push(Self::blob_value(key));
                        values.push(Self::blob_value(key));
                        values.push(Self::blob_value(primary_key));
                    } else {
                        clauses.push("i.value >= ?".into());
                        values.push(Self::blob_value(key));
                    }
                }
            },
            (true, false) => {
                if let Some(position) = position.as_ref() {
                    if let Some(position_pk) = position.primary_key.as_ref() {
                        clauses.push(
                            "(i.value < ? OR (i.value = ? AND i.object_data_key < ?))".into(),
                        );
                        values.push(Self::blob_value(&position.key));
                        values.push(Self::blob_value(&position.key));
                        values.push(Self::blob_value(position_pk));
                    } else {
                        clauses.push("i.value < ?".into());
                        values.push(Self::blob_value(&position.key));
                    }
                }
                if let Some(key) = key.as_ref() {
                    if let Some(primary_key) = primary_key.as_ref() {
                        clauses.push(
                            "(i.value < ? OR (i.value = ? AND i.object_data_key <= ?))".into(),
                        );
                        values.push(Self::blob_value(key));
                        values.push(Self::blob_value(key));
                        values.push(Self::blob_value(primary_key));
                    } else {
                        clauses.push("i.value <= ?".into());
                        values.push(Self::blob_value(key));
                    }
                }
            },
        }

        let order = if reverse { "DESC" } else { "ASC" };
        let offset = count.saturating_sub(1) as i64;
        values.push(SqlValue::Integer(offset));
        let where_clause = clauses.join(" AND ");
        let sql = if unique_direction {
            // Records are ordered by key then primary key in the cursor
            // direction; unique directions keep the first record for each key.
            let primary_key_aggregate = if reverse { "MAX" } else { "MIN" };
            format!(
                "SELECT i.value, {primary_key_aggregate}(i.object_data_key) FROM {table} i WHERE {where_clause} GROUP BY i.value ORDER BY i.value {order} LIMIT 1 OFFSET ?"
            )
        } else {
            format!(
                "SELECT i.value, i.object_data_key FROM {table} i WHERE {where_clause} ORDER BY i.value {order}, i.object_data_key {order} LIMIT 1 OFFSET ?"
            )
        };
        let row = connection
            .prepare_cached(&sql)
            .and_then(|mut stmt| {
                stmt.query_row(rusqlite::params_from_iter(values.iter()), |row| {
                    Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
                })
                .optional()
            })
            .map_err(db_err)?;
        let Some((index_key_bytes, primary_key_bytes)) = row else {
            return Ok(None);
        };
        let index_key = Self::decode_stored_key(&index_key_bytes).map_err(db_err)?;
        let primary_key = Self::decode_stored_key(&primary_key_bytes).map_err(db_err)?;
        let data = if key_only {
            Vec::new()
        } else {
            connection
                .prepare_cached("SELECT data FROM object_data WHERE object_store_id = ? AND key = ?")
                .and_then(|mut stmt| {
                    stmt.query_row(params![store.id, primary_key_bytes], |row| {
                        row.get::<_, Vec<u8>>(0)
                    })
                    .optional()
                })
                .map_err(db_err)?
                .ok_or_else(|| {
                    BackendError::DbErr("Index entry is missing its object data".to_owned())
                })?
        };
        Ok(Some(IndexedDBRecord {
            key: index_key,
            primary_key,
            value: data,
        }))
    }

    fn put_item(
        connection: &Connection,
        store: object_store_model::Model,
        key: IndexedDBKeyType,
        value: Vec<u8>,
        should_overwrite: bool,
        key_generator_current_number: Option<i64>,
        index_keys: &[IndexKeys],
    ) -> Result<PutItemResult, Error> {
        Self::begin_savepoint(connection)?;
        let outcome = (|| -> Result<PutItemResult, Error> {
            let no_overwrite = !should_overwrite;
            let serialized_key: Vec<u8> = encoding::serialize(&key);
            if no_overwrite {
                let inserted = connection.execute(
                    "INSERT INTO object_data (object_store_id, key, data) VALUES (?, ?, ?)
                     ON CONFLICT(object_store_id, key) DO NOTHING",
                    params![store.id, serialized_key, value],
                )?;
                if inserted == 0 {
                    return Ok(PutItemResult::CannotOverwrite);
                }
            } else {
                // Preserve `put()` semantics by replacing the stored value when the primary
                // key already exists.
                connection.execute(
                    "INSERT INTO object_data (object_store_id, key, data) VALUES (?, ?, ?)
                     ON CONFLICT(object_store_id, key) DO UPDATE SET data = excluded.data",
                    params![store.id, serialized_key, value],
                )?;
            }

            // Replace all index entries for this primary key.
            connection.execute(
                "DELETE FROM index_data WHERE object_store_id = ? AND object_data_key = ?",
                params![store.id, serialized_key],
            )?;
            connection.execute(
                "DELETE FROM unique_index_data WHERE object_store_id = ? AND object_data_key = ?",
                params![store.id, serialized_key],
            )?;
            for entry in index_keys {
                let index = connection
                    .query_row(
                        "SELECT id, unique_index FROM object_store_index WHERE object_store_id = ? AND name = ?",
                        params![store.id, entry.index_name],
                        |row| Ok((row.get::<_, i32>(0)?, row.get::<_, bool>(1)?)),
                    )
                    .optional()?;
                let Some((index_id, unique)) = index else {
                    continue;
                };
                for index_key in &entry.keys {
                    let serialized_index_key = encoding::serialize(index_key);
                    if unique {
                        if !Self::insert_unique_index_entry(
                            connection,
                            index_id,
                            &serialized_index_key,
                            store.id,
                            &serialized_key,
                        )? {
                            return Ok(PutItemResult::ConstraintError);
                        }
                    } else {
                        connection.execute(
                            "INSERT OR IGNORE INTO index_data (index_id, value, object_data_key, object_store_id, value_locale) VALUES (?, ?, ?, ?, NULL)",
                            params![index_id, serialized_index_key, serialized_key, store.id],
                        )?;
                    }
                }
            }
            if let Some(next_key_generator_current_number) = key_generator_current_number {
                connection.execute(
                    "UPDATE object_store SET auto_increment = ? WHERE id = ?",
                    params![next_key_generator_current_number, store.id],
                )?;
            }
            Ok(PutItemResult::Key(key))
        })();
        match outcome {
            Ok(PutItemResult::ConstraintError) => {
                Self::rollback_savepoint(connection);
                Ok(PutItemResult::ConstraintError)
            }
            Ok(result) => match Self::release_savepoint(connection) {
                Ok(()) => Ok(result),
                Err(error) => {
                    Self::rollback_savepoint(connection);
                    Err(error)
                }
            },
            Err(error) => {
                Self::rollback_savepoint(connection);
                Err(error)
            }
        }
    }

    fn delete_item(
        connection: &Connection,
        store: object_store_model::Model,
        key_range: IndexedDBKeyRange,
    ) -> Result<(), Error> {
        Self::with_savepoint(connection, || {
            let mut clauses = Vec::new();
            let mut range_values = Vec::new();
            Self::add_range_clauses("key", &key_range, &mut clauses, &mut range_values);
            let range_clause = if clauses.is_empty() {
                String::new()
            } else {
                format!(" AND {}", clauses.join(" AND "))
            };
            for table in ["index_data", "unique_index_data"] {
                let sql = format!(
                    "DELETE FROM {table} WHERE object_store_id = ? AND object_data_key IN (SELECT key FROM object_data WHERE object_store_id = ?{range_clause})"
                );
                let mut values = vec![
                    SqlValue::Integer(store.id as i64),
                    SqlValue::Integer(store.id as i64),
                ];
                values.extend(range_values.iter().cloned());
                connection
                    .prepare_cached(&sql)?
                    .execute(rusqlite::params_from_iter(values.iter()))?;
            }
            let sql = format!("DELETE FROM object_data WHERE object_store_id = ?{range_clause}");
            let mut values = vec![SqlValue::Integer(store.id as i64)];
            values.extend(range_values);
            connection
                .prepare_cached(&sql)?
                .execute(rusqlite::params_from_iter(values.iter()))?;
            Ok(())
        })
    }

    fn clear(connection: &Connection, store: object_store_model::Model) -> Result<(), Error> {
        Self::with_savepoint(connection, || {
            connection.execute(
                "DELETE FROM index_data WHERE object_store_id = ?",
                params![store.id],
            )?;
            connection.execute(
                "DELETE FROM unique_index_data WHERE object_store_id = ?",
                params![store.id],
            )?;
            connection.execute(
                "DELETE FROM object_data WHERE object_store_id = ?",
                params![store.id],
            )?;
            Ok(())
        })
    }

    fn count(
        connection: &Connection,
        store: object_store_model::Model,
        key_range: IndexedDBKeyRange,
    ) -> Result<usize, Error> {
        let query = range_to_query(key_range);
        let (sql, values) = sea_query::Query::select()
            .expr(Expr::col(object_data_model::Column::Key).count())
            .from(object_data_model::Column::Table)
            .and_where(query.and(Expr::col(object_data_model::Column::ObjectStoreId).is(store.id)))
            .build_rusqlite(SqliteQueryBuilder);
        connection
            .prepare_cached(&sql)?
            .query_row(&*values.as_params(), |row| row.get(0))
            .map(|count: i64| count as usize)
    }

    fn create_store(
        connection: &Connection,
        store_name: &str,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    ) -> Result<CreateObjectResult, Error> {
        let mut stmt = connection.prepare("SELECT * FROM object_store WHERE name = ?")?;
        if stmt.exists(params![store_name.to_string()])? {
            // Store already exists
            return Ok(CreateObjectResult::AlreadyExists);
        }
        connection.execute(
            "INSERT INTO object_store (name, key_path, auto_increment) VALUES (?, ?, ?)",
            params![
                store_name.to_string(),
                key_path.map(|key_path| postcard::to_stdvec(&key_path)).transpose().map_err(|error| Error::ToSqlConversionFailure(Box::new(error)))?,
                auto_increment as i32
            ],
        )?;
        Ok(CreateObjectResult::Created)
    }

    fn delete_store(connection: &Connection, store_name: &str) -> Result<(), Error> {
        // https://www.w3.org/TR/IndexedDB-3/#dom-idbdatabase-deleteobjectstore
        // Step 7. Destroy store.
        let object_store = Self::object_store_by_name(connection, store_name)?;
        Self::with_savepoint(connection, || {
            connection.execute(
                "DELETE FROM index_data WHERE object_store_id = ?",
                params![object_store.id],
            )?;
            connection.execute(
                "DELETE FROM unique_index_data WHERE object_store_id = ?",
                params![object_store.id],
            )?;
            connection.execute(
                "DELETE FROM object_store_index WHERE object_store_id = ?",
                params![object_store.id],
            )?;
            connection.execute(
                "DELETE FROM object_data WHERE object_store_id = ?",
                params![object_store.id],
            )?;
            let result = connection.execute(
                "DELETE FROM object_store WHERE id = ?",
                params![object_store.id],
            )?;
            if result == 0 {
                Err(Error::QueryReturnedNoRows)
            } else if result > 1 {
                Err(Error::QueryReturnedMoreThanOneRow)
            } else {
                Ok(())
            }
        })
    }

    fn rename_store(
        connection: &Connection,
        store_name: &str,
        new_name: &str,
    ) -> Result<(), Error> {
        let result = connection.execute(
            "UPDATE object_store SET name = ? WHERE name = ?",
            params![new_name, store_name],
        )?;
        if result == 0 {
            Err(Error::QueryReturnedNoRows)
        } else {
            Ok(())
        }
    }

    fn create_index(
        connection: &Connection,
        store_name: &str,
        index_name: String,
        key_path: KeyPath,
        unique: bool,
        multi_entry: bool,
    ) -> Result<CreateIndexOutcome, Error> {
        let object_store = connection.query_row(
            "SELECT * FROM object_store WHERE name = ?",
            params![store_name.to_string()],
            |row| object_store_model::Model::try_from(row),
        )?;

        Self::with_savepoint(connection, || {
            let index_exists: bool = connection.query_row(
                "SELECT EXISTS(SELECT * FROM object_store_index WHERE name = ? AND object_store_id = ?)",
                params![index_name, object_store.id],
                |row| row.get(0),
            )?;
            if index_exists {
                return Ok(CreateIndexOutcome::AlreadyExists);
            }

            connection.execute(
                "INSERT INTO object_store_index (object_store_id, name, key_path, unique_index, multi_entry_index)\
                VALUES (?, ?, ?, ?, ?)",
                params![
                    object_store.id,
                    index_name,
                    postcard::to_stdvec(&key_path).map_err(|error| Error::ToSqlConversionFailure(Box::new(error)))?,
                    unique,
                    multi_entry,
                ],
            )?;

            // Existing records are returned to script in chunks, which
            // extracts index keys and sends PopulateIndex operations before
            // later requests run.
            let chunk = Self::read_backfill_chunk(
                connection,
                &object_store,
                None,
                INDEX_BACKFILL_CHUNK_SIZE,
            )?;
            Ok(CreateIndexOutcome::Created(chunk))
        })
    }

    fn read_backfill_chunk(
        connection: &Connection,
        store: &object_store_model::Model,
        after_primary_key: Option<&IndexedDBKeyType>,
        limit: usize,
    ) -> Result<IndexBackfillChunk, Error> {
        let mut records = Vec::new();
        let query_limit = limit.saturating_add(1) as i64;
        if let Some(after_primary_key) = after_primary_key {
            let after = encoding::serialize(after_primary_key);
            let mut stmt = connection.prepare(
                "SELECT key, data FROM object_data WHERE object_store_id = ? AND key > ? ORDER BY key LIMIT ?",
            )?;
            let mut rows = stmt.query(params![store.id, after, query_limit])?;
            while let Some(row) = rows.next()? {
                let key_bytes: Vec<u8> = row.get(0)?;
                let value: Vec<u8> = row.get(1)?;
                let primary_key = Self::decode_stored_key(&key_bytes)?;
                records.push(IndexedDBRecord {
                    key: primary_key.clone(),
                    primary_key,
                    value,
                });
            }
        } else {
            let mut stmt = connection.prepare(
                "SELECT key, data FROM object_data WHERE object_store_id = ? ORDER BY key LIMIT ?",
            )?;
            let mut rows = stmt.query(params![store.id, query_limit])?;
            while let Some(row) = rows.next()? {
                let key_bytes: Vec<u8> = row.get(0)?;
                let value: Vec<u8> = row.get(1)?;
                let primary_key = Self::decode_stored_key(&key_bytes)?;
                records.push(IndexedDBRecord {
                    key: primary_key.clone(),
                    primary_key,
                    value,
                });
            }
        }
        let next_after = if records.len() > limit {
            records.truncate(limit);
            records.last().map(|record| record.primary_key.clone())
        } else {
            None
        };
        Ok(IndexBackfillChunk {
            records,
            next_after,
        })
    }

    fn populate_index(
        connection: &Connection,
        store_name: &str,
        index_name: &str,
        entries: &[IndexEntry],
    ) -> Result<(), BackendError> {
        let db_err = |error: Error| to_backend_error(error);
        let object_store = Self::object_store_by_name(connection, store_name).map_err(db_err)?;
        Self::begin_savepoint(connection).map_err(db_err)?;
        let outcome = (|| -> Result<(), BackendError> {
            let index = connection
                .query_row(
                    "SELECT id, unique_index FROM object_store_index WHERE object_store_id = ? AND name = ?",
                    params![object_store.id, index_name],
                    |row| Ok((row.get::<_, i32>(0)?, row.get::<_, bool>(1)?)),
                )
                .optional()
                .map_err(db_err)?;
            let Some((index_id, unique)) = index else {
                return Err(BackendError::StoreNotFound);
            };
            for entry in entries {
                let serialized_key = encoding::serialize(&entry.primary_key);
                for key in &entry.keys {
                    let serialized_index_key = encoding::serialize(key);
                    if unique {
                        if !Self::insert_unique_index_entry(
                            connection,
                            index_id,
                            &serialized_index_key,
                            object_store.id,
                            &serialized_key,
                        )
                        .map_err(db_err)?
                        {
                            return Err(BackendError::ConstraintError);
                        }
                    } else {
                        connection
                            .execute(
                                "INSERT OR IGNORE INTO index_data (index_id, value, object_data_key, object_store_id, value_locale) VALUES (?, ?, ?, ?, NULL)",
                                params![index_id, serialized_index_key, serialized_key, object_store.id],
                            )
                            .map_err(db_err)?;
                    }
                }
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => match Self::release_savepoint(connection) {
                Ok(()) => Ok(()),
                Err(error) => {
                    Self::rollback_savepoint(connection);
                    Err(db_err(error))
                }
            },
            Err(error) => {
                Self::rollback_savepoint(connection);
                Err(error)
            }
        }
    }

    fn rename_index(
        connection: &Connection,
        store_name: &str,
        index_name: &str,
        new_name: &str,
    ) -> Result<(), Error> {
        let object_store = connection.query_row(
            "SELECT * FROM object_store WHERE name = ?",
            params![store_name],
            |row| object_store_model::Model::try_from(row),
        )?;

        // Rename the index if it exists
        let _ = connection.execute(
            "UPDATE object_store_index SET name = ? WHERE name = ? AND object_store_id = ?",
            params![new_name, index_name, object_store.id],
        )?;
        Ok(())
    }

    fn delete_index(
        connection: &Connection,
        store_name: &str,
        index_name: String,
    ) -> Result<(), Error> {
        let object_store = connection.query_row(
            "SELECT * FROM object_store WHERE name = ?",
            params![store_name.to_string()],
            |row| object_store_model::Model::try_from(row),
        )?;
        let index_id = connection
            .query_row(
                "SELECT id FROM object_store_index WHERE name = ? AND object_store_id = ?",
                params![index_name, object_store.id],
                |row| row.get::<_, i32>(0),
            )
            .optional()?;
        Self::with_savepoint(connection, || {
            if let Some(index_id) = index_id {
                connection.execute(
                    "DELETE FROM index_data WHERE index_id = ?",
                    params![index_id],
                )?;
                connection.execute(
                    "DELETE FROM unique_index_data WHERE index_id = ?",
                    params![index_id],
                )?;
                connection.execute(
                    "DELETE FROM object_store_index WHERE id = ?",
                    params![index_id],
                )?;
            }
            Ok(())
        })
    }
}

impl KvsEngine for SqliteEngine {
    type Error = Error;

    fn create_store(
        &self,
        store_name: &str,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    ) -> Result<CreateObjectResult, Self::Error> {
        Self::create_store(&self.connection, store_name, key_path, auto_increment)
    }
    fn create_index(
        &self,
        store_name: &str,
        index_name: String,
        key_path: KeyPath,
        unique: bool,
        multi_entry: bool,
    ) -> Result<CreateObjectResult, Self::Error> {
        match Self::create_index(
            &self.connection,
            store_name,
            index_name,
            key_path,
            unique,
            multi_entry,
        )? {
            CreateIndexOutcome::AlreadyExists => Ok(CreateObjectResult::AlreadyExists),
            CreateIndexOutcome::Created(_) => Ok(CreateObjectResult::Created),
        }
    }

    fn delete_store(&self, store_name: &str) -> Result<(), Self::Error> {
        Self::delete_store(&self.connection, store_name)
    }

    fn rename_store(&self, store_name: &str, new_name: &str) -> Result<(), Self::Error> {
        Self::rename_store(&self.connection, store_name, new_name)
    }

    fn commit_transaction(&self, txn_id: u64) -> Result<(), Self::Error> {
        let connection = {
            let mut state = lock_transaction_state(&self.transactions);
            if state.failed.contains(&txn_id) ||
                state.aborted.contains(&txn_id) ||
                state.running.contains(&txn_id)
            {
                return Err(Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Blob,
                    Box::new(io::Error::other(
                        "IndexedDB transaction failed, was aborted, or is still running",
                    )),
                ));
            }
            state.connections.remove(&txn_id)
        };
        let Some(connection) = connection else {
            return Ok(());
        };
        let result = if connection.is_autocommit() {
            Ok(())
        } else {
            connection.execute_batch("COMMIT")
        };
        if result.is_ok() {
            if connection.is_autocommit() &&
                let Ok(mut pool) = self.connections.lock() &&
                pool.len() < MAX_IDLE_CONNECTIONS
            {
                pool.push(connection);
            }
        } else {
            let _ = connection.execute_batch("ROLLBACK");
        }
        result
    }

    fn abort_transaction(&self, txn_id: u64) -> Result<(), Self::Error> {
        let connection = {
            let mut state = lock_transaction_state(&self.transactions);
            state.failed.remove(&txn_id);
            state.aborted.remove(&txn_id);
            let connection = state.connections.remove(&txn_id);
            if state.running.contains(&txn_id) {
                // The worker currently owns the connection outside the map;
                // make it roll back and drop the connection at batch end.
                state.aborted.insert(txn_id);
            }
            connection
        };
        let Some(connection) = connection else {
            return Ok(());
        };
        let result = if connection.is_autocommit() {
            Ok(())
        } else {
            connection.execute_batch("ROLLBACK")
        };
        if result.is_ok() && connection.is_autocommit() {
            if let Ok(mut pool) = self.connections.lock() &&
                pool.len() < MAX_IDLE_CONNECTIONS
            {
                pool.push(connection);
            }
        }
        result
    }

    fn process_transaction(
        &self,
        mut transaction: KvsTransaction,
        on_complete: Box<dyn FnOnce() + Send + 'static>,
    ) {
        let spawning_pool = if transaction.mode == IndexedDBTxnMode::Readonly {
            self.read_pool.clone()
        } else {
            self.write_pool.clone()
        };
        let is_readonly = transaction.mode == IndexedDBTxnMode::Readonly;
        let txn_id = transaction.txn_id;
        let path = self.db_path.clone();
        let connections = self.connections.clone();
        let transactions = self.transactions.clone();
        // Mark the transaction as running before spawning so an abort or commit
        // racing with worker startup observes a consistent state.
        lock_transaction_state(&transactions)
            .running
            .insert(txn_id);
        #[cfg(test)]
        let worker_gate = self.worker_gate.clone();
        spawning_pool.spawn(move || {
            #[cfg(test)]
            if let Some(gate) = worker_gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                gate.started.wait();
                gate.release.wait();
            }
            struct CompletionGuard(Option<Box<dyn FnOnce() + Send + 'static>>);
            impl CompletionGuard {
                fn finish(&mut self) {
                    if let Some(callback) = self.0.take() {
                        callback();
                    }
                }
            }
            impl Drop for CompletionGuard {
                fn drop(&mut self) {
                    self.finish();
                }
            }
            // Always notify the manager, even if a request handler panics;
            // otherwise the transaction stays marked as running forever.
            let mut completion = CompletionGuard(Some(on_complete));

            struct PanicGuard {
                txn_id: u64,
                completed: bool,
                transactions: Arc<Mutex<TransactionState>>,
            }
            impl Drop for PanicGuard {
                fn drop(&mut self) {
                    if !self.completed {
                        let mut state = lock_transaction_state(&self.transactions);
                        state.running.remove(&self.txn_id);
                        state.aborted.remove(&self.txn_id);
                        state.failed.insert(self.txn_id);
                    }
                }
            }
            let mut panic_guard = PanicGuard {
                txn_id,
                completed: false,
                transactions: transactions.clone(),
            };

            let open_connection = || -> Result<Connection, Error> {
                match connections.lock().ok().and_then(|mut pool| pool.pop()) {
                    Some(connection) => Ok(connection),
                    None => {
                        let connection = Connection::open_with_flags(
                            &path,
                            OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
                        )?;
                        Self::configure_connection(&connection)?;
                        Ok(connection)
                    },
                }
            };
            let (existing_connection, aborted_before_start) = {
                let mut state = lock_transaction_state(&transactions);
                let existing = if is_readonly {
                    None
                } else {
                    state.connections.remove(&txn_id)
                };
                let aborted = state.aborted.remove(&txn_id);
                if aborted {
                    state.running.remove(&txn_id);
                }
                (existing, aborted)
            };
            if aborted_before_start {
                drop(existing_connection);
                for request in &transaction.requests {
                    request.operation.notify_error(BackendError::Abort);
                }
                panic_guard.completed = true;
                completion.finish();
                return;
            }
            let connection_result = if is_readonly {
                open_connection()
            } else if let Some(connection) = existing_connection {
                Ok(connection)
            } else {
                open_connection().and_then(|connection| {
                    connection.execute_batch("BEGIN IMMEDIATE")?;
                    Ok(connection)
                })
            };
            let connection = match connection_result {
                Ok(connection) => connection,
                Err(error) => {
                    let mut state = lock_transaction_state(&transactions);
                    state.running.remove(&txn_id);
                    state.aborted.remove(&txn_id);
                    let backend_error = to_backend_error(error);
                    for request in &transaction.requests {
                        request
                            .operation
                            .notify_error(backend_error.clone());
                    }
                    panic_guard.completed = true;
                    completion.finish();
                    return;
                },
            };
            while let Some(request) = transaction.requests.pop_front() {
                if let AsyncOperation::Schema(AsyncSchemaOperation::CreateObjectStore {
                    callback,
                    key_path,
                    auto_increment
                }) = &request.operation {
                    if let Err(error) =
                        Self::create_store(&connection, &request.store_name, key_path.clone(), *auto_increment)
                    {
                        let _ = callback.send(to_backend_error(error));
                    }
                    continue;
                }

                let object_store = connection
                    .prepare_cached("SELECT * FROM object_store WHERE name = ?")
                    .and_then(|mut stmt| {
                        stmt.query_row(params![request.store_name.as_str()], |row| {
                            object_store_model::Model::try_from(row)
                        })
                        .optional()
                    });
                let object_store = match object_store {
                    Ok(Some(store)) => store,
                    Ok(None) => {
                        request.operation.notify_error(BackendError::StoreNotFound);
                        continue;
                    },
                    Err(error) => {
                        request
                            .operation
                            .notify_error(to_backend_error(error));
                        continue;
                    },
                };

                match request.operation {
                    AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                        callback,
                        key,
                        value,
                        should_overwrite,
                        key_generator_current_number,
                        index_keys,
                    }) => {
                        let (key, key_generator_current_number) = match key {
                            Some(key) => (key, key_generator_current_number),
                            None => {
                                if object_store.auto_increment == 0 {
                                    if let Err(error) = callback.send(Err(BackendError::DbErr(
                                        "Missing key for PutItem request".to_string(),
                                    ))) {
                                        warn!("Failed to send PutItem missing key error: {error:?}");
                                    }
                                    continue;
                                }
                                let Some(next_key_generator_current_number) =
                                    object_store.auto_increment.checked_add(1)
                                else {
                                    if let Err(error) = callback.send(Err(BackendError::DbErr(
                                        "Key generator overflow".to_string(),
                                    ))) {
                                        warn!(
                                            "Failed to send PutItem key generator overflow error: {error:?}"
                                        );
                                    }
                                    continue;
                                };
                                (
                                    IndexedDBKeyType::Number(object_store.auto_increment as f64),
                                    Some(next_key_generator_current_number),
                                )
                            },
                        };
                        let _ = callback.send(
                            Self::put_item(
                                &connection,
                                object_store,
                                key,
                                value,
                                should_overwrite,
                                key_generator_current_number,
                                &index_keys,
                            )
                            .map_err(|e| to_backend_error(e)),
                        );
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                        callback,
                        key_range,
                    }) => {
                        let _ = callback.send(
                            Self::get_item(&connection, object_store, key_range)
                                .map_err(|e| to_backend_error(e)),
                        );
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllKeys {
                        callback,
                        key_range,
                        count,
                    }) => {
                        let result = Self::get_all_keys(&connection, object_store, key_range, count)
                            .map_err(|e| to_backend_error(e))
                            .and_then(|keys| {
                                keys.into_iter()
                                    .map(|k| {
                                        encoding::deserialize(&k).ok_or_else(|| {
                                            BackendError::DbErr(
                                                "Invalid stored IndexedDB key".to_owned(),
                                            )
                                        })
                                    })
                                    .collect::<Result<Vec<_>, _>>()
                            });
                        let _ = callback.send(result);
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllItems {
                        callback,
                        key_range,
                        count,
                    }) => {
                        let _ = callback.send(
                            Self::get_all_items(&connection, object_store, key_range, count)
                                .map_err(|e| to_backend_error(e)),
                        );
                    },
                    AsyncOperation::ReadWrite(AsyncReadWriteOperation::RemoveItem {
                        callback,
                        key_range,
                    }) => {
                        let _ = callback.send(
                            Self::delete_item(&connection, object_store, key_range)
                                .map_err(|e| to_backend_error(e)),
                        );
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                        callback,
                        key_range,
                    }) => {
                        let _ = callback.send(
                            Self::count(&connection, object_store, key_range)
                                .map(|r| r as u64)
                                .map_err(|e| to_backend_error(e)),
                        );
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Iterate {
                        callback,
                        source,
                        key_range,
                        direction,
                        position,
                        key,
                        primary_key,
                        count,
                        key_only,
                    }) => {
                        let result = match source {
                            IterateSource::ObjectStore => Self::iterate_object_store(
                                &connection,
                                object_store,
                                key_range,
                                direction,
                                position,
                                key,
                                count,
                                key_only,
                            )
                            .map_err(|e| to_backend_error(e)),
                            IterateSource::Index { name } => Self::iterate_index(
                                &connection,
                                object_store,
                                &name,
                                key_range,
                                direction,
                                position,
                                key,
                                primary_key,
                                count,
                                key_only,
                            ),
                        }
                        .map(IterateResult);
                        let _ = callback.send(result);
                    },
                    AsyncOperation::ReadWrite(AsyncReadWriteOperation::Clear(sender)) => {
                        let _ = sender.send(
                            Self::clear(&connection, object_store)
                                .map_err(|e| to_backend_error(e)),
                        );
                    },
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetKey {
                        callback,
                        key_range,
                    }) => {
                        let result = Self::get_key(&connection, object_store, key_range)
                            .map_err(|e| to_backend_error(e))
                            .and_then(|key| {
                                key.map(|k| {
                                    encoding::deserialize(&k).ok_or_else(|| {
                                        BackendError::DbErr(
                                            "Invalid stored IndexedDB key".to_owned(),
                                        )
                                    })
                                })
                                .transpose()
                            });
                        let _ = callback.send(result);
                    },
                    AsyncOperation::Schema(AsyncSchemaOperation::CreateIndex {
                        callback,
                        index_name,
                        key_path,
                        unique,
                        multi_entry
                    }) => {
                        let result: BackendResult<Option<IndexBackfillChunk>> =
                            match Self::create_index(
                                &connection,
                                &request.store_name,
                                index_name,
                                key_path,
                                unique,
                                multi_entry
                            ) {
                                Ok(CreateIndexOutcome::Created(chunk)) => Ok(Some(chunk)),
                                Ok(CreateIndexOutcome::AlreadyExists) => {
                                    Err(BackendError::ConstraintError)
                                }
                                Err(error) => Err(to_backend_error(error)),
                            };
                        let _ = callback.send(result);
                    },
                    AsyncOperation::Schema(AsyncSchemaOperation::PopulateIndex {
                        callback,
                        index_name,
                        entries,
                        after_primary_key,
                    }) => {
                        if let Err(error) = Self::populate_index(
                            &connection,
                            &request.store_name,
                            &index_name,
                            &entries,
                        ) {
                            let _ = callback.send(Err(error));
                            // The transaction will be aborted after a backfill
                            // failure; refuse a racing commit and do not execute
                            // queued requests after it.
                            lock_transaction_state(&transactions)
                                .failed
                                .insert(txn_id);
                            for remaining in transaction.requests.drain(..) {
                                remaining.operation.notify_error(BackendError::Abort);
                            }
                        } else if after_primary_key.is_some() {
                            let result = Self::read_backfill_chunk(
                                &connection,
                                &object_store,
                                after_primary_key.as_ref(),
                                INDEX_BACKFILL_CHUNK_SIZE,
                            )
                            .map_err(|error| to_backend_error(error))
                            .map(|chunk| (!chunk.records.is_empty()).then_some(chunk));
                            let _ = callback.send(result);
                        }
                    },
                    AsyncOperation::Schema(AsyncSchemaOperation::CreateObjectStore { callback, .. }) => {
                        let _ = callback.send(BackendError::DbErr(
                            "CreateObjectStore was not handled".to_owned(),
                        ));
                    },
                    AsyncOperation::Schema(AsyncSchemaOperation::DeleteIndex { index_name, callback }) => {
                        if let Err(error) = Self::delete_index(&connection, &request.store_name, index_name) {
                            let _ = callback.send(to_backend_error(error));
                        }
                    },
                    AsyncOperation::Schema(AsyncSchemaOperation::RenameObjectStore { callback, new_name }) => {
                        if let Err(error) = Self::rename_store(&connection, &request.store_name, &new_name) {
                            let _ = callback.send(to_backend_error(error));
                        }
                    },
                    AsyncOperation::Schema(AsyncSchemaOperation::DeleteObjectStore { callback }) => {
                        if let Err(error) = Self::delete_store(&connection, &request.store_name) {
                            let _ = callback.send(to_backend_error(error));
                        }
                    },
                    AsyncOperation::Schema(AsyncSchemaOperation::RenameIndex { index_name, new_name, callback }) =>  {
                        if let Err(error) = Self::rename_index(
                            &connection,
                            &request.store_name,
                            &index_name,
                            &new_name
                        ) {
                            let _ = callback.send(to_backend_error(error));
                        }
                    },
                }
            }
            if is_readonly {
                // Read-only batches keep autocommit semantics and return clean
                // connections to the idle pool.
                if connection.is_autocommit() &&
                    let Ok(mut pool) = connections.lock() &&
                    pool.len() < MAX_IDLE_CONNECTIONS
                {
                    pool.push(connection);
                }
                let mut state = lock_transaction_state(&transactions);
                state.running.remove(&txn_id);
                state.aborted.remove(&txn_id);
                panic_guard.completed = true;
            } else {
                // Keep the connection (and its open SQLite transaction) for the
                // next batch of this IndexedDB transaction, unless an abort was
                // requested while this worker owned the connection.
                let aborted_at_end;
                {
                    let mut state = lock_transaction_state(&transactions);
                    state.running.remove(&txn_id);
                    aborted_at_end = state.aborted.remove(&txn_id);
                    if aborted_at_end {
                        state.failed.remove(&txn_id);
                    } else {
                        state.connections.insert(txn_id, connection);
                    }
                }
                // If aborted_at_end is true, `connection` is dropped here,
                // which rolls back the open SQLite transaction.
                let _ = aborted_at_end;
                panic_guard.completed = true;
            }
            completion.finish();
        });
    }

    fn key_generator_current_number(&self, store_name: &str) -> Option<i64> {
        let current_number = self
            .connection
            .prepare("SELECT * FROM object_store WHERE name = ?")
            .and_then(|mut stmt| {
                stmt.query_row(params![store_name.to_string()], |r| {
                    Ok(object_store_model::Model::try_from(r)?.auto_increment)
                })
            })
            .optional();
        let current_number = match current_number {
            Ok(current_number) => current_number,
            Err(error) => {
                warn!("Failed to read IndexedDB key generator ({error:?})");
                return None;
            },
        };
        current_number.and_then(|current_number| (current_number != 0).then_some(current_number))
    }

    fn set_key_generator_current_number(
        &self,
        store_name: &str,
        current_number: i64,
    ) -> Result<(), Self::Error> {
        // Ensure missing store is reported as QueryReturnedNoRows even when an
        // UPDATE might affect zero rows due to no-op assignment.
        let store_exists: bool = self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM object_store WHERE name = ?)",
            params![store_name],
            |row| row.get(0),
        )?;
        if !store_exists {
            return Err(Error::QueryReturnedNoRows);
        }

        let rows_affected = self.connection.execute(
            "UPDATE object_store SET auto_increment = ? WHERE name = ?",
            params![current_number, store_name],
        )?;
        if rows_affected > 1 {
            return Err(Error::QueryReturnedMoreThanOneRow);
        }
        Ok(())
    }

    fn key_path(&self, store_name: &str) -> Option<KeyPath> {
        let key_path = self
            .connection
            .prepare("SELECT * FROM object_store WHERE name = ?")
            .and_then(|mut stmt| {
                stmt.query_row(params![store_name.to_string()], |r| {
                    let object_store = object_store_model::Model::try_from(r)?;
                    let Some(key_path) = object_store.key_path else {
                        return Ok(None);
                    };
                    postcard::from_bytes(&key_path)
                        .map(Some)
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                key_path.len(),
                                rusqlite::types::Type::Blob,
                                Box::new(error),
                            )
                        })
                })
            })
            .optional();
        match key_path {
            Ok(key_path) => key_path.flatten(),
            Err(error) => {
                warn!("Failed to read IndexedDB key path ({error:?})");
                None
            },
        }
    }

    fn object_store_names(&self) -> Result<Vec<String>, Self::Error> {
        let mut stmt = self.connection.prepare("SELECT name FROM object_store")?;
        stmt.query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()
    }

    fn object_store_ids(&self) -> Result<Vec<(i64, String)>, Self::Error> {
        let mut stmt = self
            .connection
            .prepare("SELECT id, name FROM object_store")?;
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()
    }

    fn indexes(&self, store_name: &str) -> Result<Vec<IndexedDBIndex>, Self::Error> {
        let object_store = self.connection.query_row(
            "SELECT * FROM object_store WHERE name = ?",
            params![store_name.to_string()],
            |row| object_store_model::Model::try_from(row),
        )?;

        let mut stmt = self
            .connection
            .prepare("SELECT * FROM object_store_index WHERE object_store_id = ?")?;
        let indexes = stmt
            .query_map(params![object_store.id], |row| {
                let model = object_store_index_model::Model::try_from(row)?;
                let key_path = postcard::from_bytes(&model.key_path).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        model.key_path.len(),
                        rusqlite::types::Type::Blob,
                        Box::new(error),
                    )
                })?;
                Ok(IndexedDBIndex {
                    name: model.name,
                    key_path,
                    unique: model.unique_index,
                    multi_entry: model.multi_entry_index,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(indexes)
    }

    fn delete_index(&self, store_name: &str, index_name: String) -> Result<(), Self::Error> {
        Self::delete_index(&self.connection, store_name, index_name)
    }

    fn version(&self) -> Result<u64, Self::Error> {
        Self::read_version(&self.connection)
    }

    fn set_version(&self, version: u64) -> Result<(), Self::Error> {
        let rows_affected = self.connection.execute(
            "UPDATE database SET version = ?",
            params![i64::from_ne_bytes(version.to_ne_bytes())],
        )?;
        if rows_affected == 0 {
            return Err(Error::QueryReturnedNoRows);
        }
        Ok(())
    }
}

fn get_db_status(connection: &Connection, op: i32) -> Result<i32, i32> {
    let mut p_curr = 0;
    let mut p_hiwater = 0;
    let res = unsafe {
        rusqlite::ffi::sqlite3_db_status(connection.handle(), op, &mut p_curr, &mut p_hiwater, 0)
    };
    if res != 0 { Err(res) } else { Ok(p_curr) }
}

impl MallocSizeOf for SqliteEngine {
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        // 48 KB (3.3.1 at https://sqlite.org/malloc.html)
        const DEFAULT_LOOKASIDE_SIZE: usize = 48 * 1024;
        self.created_db_path.size_of(ops) +
            DEFAULT_LOOKASIDE_SIZE +
            get_db_status(
                &self.connection,
                rusqlite::ffi::SQLITE_DBSTATUS_CACHE_USED_SHARED,
            )
            .unwrap_or_default() as usize +
            get_db_status(&self.connection, rusqlite::ffi::SQLITE_DBSTATUS_SCHEMA_USED)
                .unwrap_or_default() as usize +
            get_db_status(&self.connection, rusqlite::ffi::SQLITE_DBSTATUS_STMT_USED)
                .unwrap_or_default() as usize
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Arc;

    use profile_traits::generic_callback::GenericCallback;
    use serde::{Deserialize, Serialize};
    use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
    use servo_base::id::{PIPELINE_NAMESPACE, PipelineNamespace, PipelineNamespaceId, WebViewId};
    use servo_base::threadpool::ThreadPool;
    use servo_url::ImmutableOrigin;
    use storage_traits::client_storage::{
        ClientStorageThreadHandle, StorageIdentifier, StorageProxyMap, StorageType,
    };
    use storage_traits::indexeddb::{
        AsyncOperation, AsyncReadOnlyOperation, AsyncReadWriteOperation, AsyncSchemaOperation,
        BackendError, BackendResult, CreateObjectResult, CursorDirection, CursorPosition,
        IndexBackfillChunk, IndexEntry, IndexKeys, IndexedDBKeyRange, IndexedDBKeyType,
        IndexedDBTxnMode, KeyPath, PutItemResult,
    };
    use url::Host;

    use super::{INDEX_BACKFILL_CHUNK_SIZE, TestWorkerGate};
    use crate::indexeddb::IndexedDBDescription;
    use crate::indexeddb::engines::sqlite::encoding;
    use crate::indexeddb::engines::{KvsEngine, KvsOperation, KvsTransaction, SqliteEngine};
    use crate::{ClientStorageThreadFactory, DataDirectory};

    fn install_test_namespace() {
        PipelineNamespace::install(PipelineNamespaceId(1));
    }

    fn test_origin() -> ImmutableOrigin {
        ImmutableOrigin::Tuple(
            "test_origin".to_string(),
            Host::Domain("localhost".to_string()),
            80,
        )
    }

    fn get_pool() -> Arc<ThreadPool> {
        ThreadPool::global()
    }

    fn key(value: f64) -> IndexedDBKeyType {
        IndexedDBKeyType::Number(value)
    }

    fn create_db(
        db_name: String,
    ) -> (
        DataDirectory,
        PathBuf,
        bool,
        StorageProxyMap,
        ClientStorageThreadHandle,
    ) {
        if PIPELINE_NAMESPACE.get().is_none() {
            install_test_namespace();
        }
        let storage_directory = DataDirectory::temporary_with_fallback(None);
        let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);

        let storage_proxy_map = handle
            .obtain_a_storage_bottle_map(
                StorageType::Local,
                Some(WebViewId::new(servo_base::id::TEST_PAINTER_ID)),
                StorageIdentifier::IndexedDB,
                test_origin(),
            )
            .recv()
            .unwrap()
            .unwrap();
        let (path, created) = handle
            .create_database(storage_proxy_map.bottle_id, db_name)
            .recv()
            .unwrap()
            .unwrap();
        (storage_directory, path, created, storage_proxy_map, handle)
    }

    #[test]
    fn test_cycle() {
        let (_data_directory, path, created, proxy_map, handle) = create_db("test_db".to_string());
        let thread_pool = get_pool();
        // Test create
        let db = SqliteEngine::new(
            path.clone(),
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin().into(),
            },
            thread_pool.clone(),
        )
        .unwrap();
        drop(db);

        // Test open
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin().into(),
            },
            thread_pool.clone(),
        )
        .unwrap();
        let version = db.version().expect("Failed to get version");
        assert_eq!(version, 0);
        db.set_version(5).unwrap();
        let new_version = db.version().expect("Failed to get new version");
        assert_eq!(new_version, 5);
        drop(db);
        handle
            .delete_database(proxy_map.bottle_id, "test_db".to_string())
            .recv()
            .unwrap()
            .expect("Failed to delete database");
    }

    #[test]
    fn test_create_store() {
        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db".to_string());
        let thread_pool = get_pool();
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin().into(),
            },
            thread_pool,
        )
        .unwrap();
        let store_name = "test_store";
        let result = db.create_store(store_name, None, true);
        assert!(result.is_ok());
        let create_result = result.unwrap();
        assert_eq!(create_result, CreateObjectResult::Created);
        let journal_mode: String = db
            .connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        // Try to create the same store again
        let result = db.create_store(store_name, None, false);
        assert!(result.is_ok());
        let create_result = result.unwrap();
        assert_eq!(create_result, CreateObjectResult::AlreadyExists);
        // Ensure store was not overwritten
        assert!(db.key_generator_current_number(store_name).is_some());
    }

    #[test]
    fn test_create_store_empty_name() {
        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db".to_string());
        let thread_pool = get_pool();
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin().into(),
            },
            thread_pool,
        )
        .unwrap();
        let store_name = "";
        let result = db.create_store(store_name, None, true);
        assert!(result.is_ok());
        let create_result = result.unwrap();
        assert_eq!(create_result, CreateObjectResult::Created);
    }

    #[test]
    fn test_injection() {
        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db".to_string());
        let thread_pool = get_pool();
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin().into(),
            },
            thread_pool,
        )
        .unwrap();
        // Create a normal store
        let store_name1 = "test_store";
        let result = db.create_store(store_name1, None, true);
        assert!(result.is_ok());
        let create_result = result.unwrap();
        assert_eq!(create_result, CreateObjectResult::Created);
        // Injection
        let store_name2 = "' OR 1=1 -- -";
        let result = db.create_store(store_name2, None, false);
        assert!(result.is_ok());
        let create_result = result.unwrap();
        assert_eq!(create_result, CreateObjectResult::Created);
    }

    #[test]
    fn test_key_path() {
        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db".to_string());
        let thread_pool = get_pool();
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin().into(),
            },
            thread_pool,
        )
        .unwrap();
        let store_name = "test_store";
        let result = db.create_store(store_name, Some(KeyPath::String("test".to_string())), true);
        assert!(result.is_ok());
        assert_eq!(
            db.key_path(store_name),
            Some(KeyPath::String("test".to_string()))
        );
    }

    #[test]
    fn test_delete_store() {
        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db".to_string());
        let thread_pool = get_pool();
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin().into(),
            },
            thread_pool,
        )
        .unwrap();
        db.create_store("test_store", None, false)
            .expect("Failed to create store");
        // Delete the store
        db.delete_store("test_store")
            .expect("Failed to delete store");
        // Try to delete the same store again
        let result = db.delete_store("test_store");
        assert!(result.is_err());
        // Try to delete a non-existing store
        let result = db.delete_store("test_store");
        // Should work as per spec
        assert!(result.is_err());
    }

    #[test]
    fn test_delete_store_removes_store_records() {
        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db".to_string());
        let thread_pool = get_pool();
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin().into(),
            },
            thread_pool,
        )
        .unwrap();

        db.create_store("test_store", None, false)
            .expect("Failed to create store");
        let object_store = SqliteEngine::object_store_by_name(&db.connection, "test_store")
            .expect("Failed to fetch store metadata");
        SqliteEngine::put_item(
            &db.connection,
            object_store.clone(),
            IndexedDBKeyType::Number(1.0),
            vec![1, 2, 3],
            true,
            None,
            &[],
        )
        .expect("Failed to insert item");

        let row_count_before: i64 = db
            .connection
            .query_row(
                "SELECT COUNT(*) FROM object_data WHERE object_store_id = ?",
                rusqlite::params![object_store.id],
                |row| row.get(0),
            )
            .expect("Failed to count rows before delete");
        assert_eq!(row_count_before, 1);

        db.delete_store("test_store")
            .expect("Failed to delete store");

        let row_count_after: i64 = db
            .connection
            .query_row(
                "SELECT COUNT(*) FROM object_data WHERE object_store_id = ?",
                rusqlite::params![object_store.id],
                |row| row.get(0),
            )
            .expect("Failed to count rows after delete");
        assert_eq!(row_count_after, 0);
    }

    #[test]
    fn test_async_operations() {
        fn get_channel<T>() -> (GenericSender<T>, GenericReceiver<T>)
        where
            T: for<'de> Deserialize<'de> + Serialize,
        {
            generic_channel::channel().unwrap()
        }

        fn get_callback<T>(chan: GenericSender<T>) -> GenericCallback<T>
        where
            T: for<'de> Deserialize<'de> + Serialize + Send + Sync,
        {
            GenericCallback::new(move |r| {
                assert!(chan.send(r.unwrap()).is_ok());
            })
            .expect("Could not construct callback")
        }

        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db".to_string());
        let thread_pool = get_pool();
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin().into(),
            },
            thread_pool,
        )
        .unwrap();
        let store_name = "test_store";
        db.create_store(store_name, None, false)
            .expect("Failed to create store");
        let put = get_channel();
        let put2 = get_channel();
        let put3 = get_channel();
        let put_dup = get_channel();
        let put_overwrite = get_channel();
        let get_item_some = get_channel();
        let get_item_none = get_channel();
        let get_all_items = get_channel();
        let count = get_channel();
        let remove = get_channel();
        let clear = get_channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let txn_id = 1;
        db.process_transaction(
            KvsTransaction {
                txn_id,
                mode: IndexedDBTxnMode::Readwrite,
                requests: VecDeque::from(vec![
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback: get_callback(put.0),
                            key: Some(IndexedDBKeyType::Number(1.0)),
                            value: vec![1, 2, 3],
                            should_overwrite: false,
                            key_generator_current_number: None,
                            index_keys: vec![],
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback: get_callback(put2.0),
                            key: Some(IndexedDBKeyType::String("2.0".to_string())),
                            value: vec![4, 5, 6],
                            should_overwrite: false,
                            key_generator_current_number: None,
                            index_keys: vec![],
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback: get_callback(put3.0),
                            key: Some(IndexedDBKeyType::Array(vec![
                                IndexedDBKeyType::String("3".to_string()),
                                IndexedDBKeyType::Number(0.0),
                            ])),
                            value: vec![7, 8, 9],
                            should_overwrite: false,
                            key_generator_current_number: None,
                            index_keys: vec![],
                        }),
                    },
                    // Try to put a duplicate key without overwrite
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback: get_callback(put_dup.0),
                            key: Some(IndexedDBKeyType::Number(1.0)),
                            value: vec![10, 11, 12],
                            should_overwrite: false,
                            key_generator_current_number: None,
                            index_keys: vec![],
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback: get_callback(put_overwrite.0),
                            key: Some(IndexedDBKeyType::Number(1.0)),
                            value: vec![13, 14, 15],
                            should_overwrite: true,
                            key_generator_current_number: None,
                            index_keys: vec![],
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                            callback: get_callback(get_item_some.0),
                            key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(1.0)),
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                            callback: get_callback(get_item_none.0),
                            key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(5.0)),
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllItems {
                            callback: get_callback(get_all_items.0),
                            key_range: IndexedDBKeyRange::lower_bound(
                                IndexedDBKeyType::Number(0.0),
                                false,
                            ),
                            count: None,
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                            callback: get_callback(count.0),
                            key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(1.0)),
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::RemoveItem {
                            callback: get_callback(remove.0),
                            key_range: IndexedDBKeyRange::only(IndexedDBKeyType::Number(1.0)),
                        }),
                    },
                    KvsOperation {
                        store_name: store_name.to_owned(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::Clear(
                            get_callback(clear.0),
                        )),
                    },
                ]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        done_rx.recv().unwrap();
        db.commit_transaction(txn_id).unwrap();
        put.1.recv().unwrap().unwrap();
        put2.1.recv().unwrap().unwrap();
        put3.1.recv().unwrap().unwrap();
        let err = put_dup.1.recv().unwrap().unwrap();
        assert_eq!(err, PutItemResult::CannotOverwrite);
        let overwritten = put_overwrite.1.recv().unwrap().unwrap();
        assert_eq!(
            overwritten,
            PutItemResult::Key(IndexedDBKeyType::Number(1.0))
        );
        let get_result = get_item_some.1.recv().unwrap();
        let value = get_result.unwrap();
        assert_eq!(value, Some(vec![13, 14, 15]));
        let get_result = get_item_none.1.recv().unwrap();
        let value = get_result.unwrap();
        assert_eq!(value, None);
        let all_items = get_all_items.1.recv().unwrap().unwrap();
        assert_eq!(all_items.len(), 3);
        // Check that all three items are present
        assert!(all_items.contains(&vec![13, 14, 15]));
        assert!(all_items.contains(&vec![4, 5, 6]));
        assert!(all_items.contains(&vec![7, 8, 9]));
        let amount = count.1.recv().unwrap().unwrap();
        assert_eq!(amount, 1);
        remove.1.recv().unwrap().unwrap();
        clear.1.recv().unwrap().unwrap();
    }

    #[test]
    fn test_delete_item_range_respects_open_bounds() {
        fn remaining_keys_after_delete(
            lower: i32,
            upper: i32,
            lower_open: bool,
            upper_open: bool,
        ) -> Vec<i32> {
            let (_data_directory, path, created, _proxy_map, _handle) =
                create_db("test_db".to_string());
            let thread_pool = get_pool();
            let db = SqliteEngine::new(
                path,
                created,
                &IndexedDBDescription {
                    name: "test_db".to_string(),
                    origin: test_origin().into(),
                },
                thread_pool,
            )
            .unwrap();
            let store_name = "test_store";
            db.create_store(store_name, None, false)
                .expect("Failed to create store");
            let store = SqliteEngine::object_store_by_name(&db.connection, store_name)
                .expect("Failed to get object store");

            for key in 1..=10 {
                SqliteEngine::put_item(
                    &db.connection,
                    store.clone(),
                    IndexedDBKeyType::Number(key as f64),
                    vec![key as u8],
                    false,
                    None,
                    &[],
                )
                .expect("Failed to seed object store");
            }

            SqliteEngine::delete_item(
                &db.connection,
                store.clone(),
                IndexedDBKeyRange::new(
                    Some(IndexedDBKeyType::Number(lower as f64)),
                    Some(IndexedDBKeyType::Number(upper as f64)),
                    lower_open,
                    upper_open,
                ),
            )
            .expect("Failed to delete key range");

            SqliteEngine::get_all_keys(&db.connection, store, IndexedDBKeyRange::default(), None)
                .expect("Failed to read remaining keys")
                .into_iter()
                .map(|raw_key| match encoding::deserialize(&raw_key).unwrap() {
                    IndexedDBKeyType::Number(number) => number as i32,
                    other => panic!("Expected numeric key, got {other:?}"),
                })
                .collect()
        }

        assert_eq!(
            remaining_keys_after_delete(3, 8, false, false),
            vec![1, 2, 9, 10]
        );
        assert_eq!(
            remaining_keys_after_delete(3, 8, true, false),
            vec![1, 2, 3, 9, 10]
        );
        assert_eq!(
            remaining_keys_after_delete(3, 8, false, true),
            vec![1, 2, 8, 9, 10]
        );
        assert_eq!(
            remaining_keys_after_delete(3, 8, true, true),
            vec![1, 2, 3, 8, 9, 10]
        );
    }

    #[test]
    fn test_cursor_iteration_and_index_entries() {
        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db_cursor".to_string());
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db_cursor".to_string(),
                origin: test_origin().into(),
            },
            get_pool(),
        )
        .unwrap();
        db.create_store("books", None, false).unwrap();
        db.create_index(
            "books",
            "by_author".to_string(),
            KeyPath::String("author".to_string()),
            false,
            false,
        )
        .unwrap();
        let store = SqliteEngine::object_store_by_name(&db.connection, "books").unwrap();
        let key = |n: f64| IndexedDBKeyType::Number(n);
        let index_entry = |author: &str| IndexKeys {
            index_name: "by_author".to_string(),
            keys: vec![IndexedDBKeyType::String(author.to_string())],
        };
        SqliteEngine::put_item(
            &db.connection,
            store.clone(),
            key(1.0),
            vec![1],
            false,
            None,
            &[index_entry("B")],
        )
        .unwrap();
        SqliteEngine::put_item(
            &db.connection,
            store.clone(),
            key(2.0),
            vec![2],
            false,
            None,
            &[index_entry("A")],
        )
        .unwrap();
        SqliteEngine::put_item(
            &db.connection,
            store.clone(),
            key(3.0),
            vec![3],
            false,
            None,
            &[index_entry("A")],
        )
        .unwrap();

        let iterate_store = |direction, position, key_bound, count| {
            SqliteEngine::iterate_object_store(
                &db.connection,
                store.clone(),
                IndexedDBKeyRange::default(),
                direction,
                position,
                key_bound,
                count,
                false,
            )
            .unwrap()
        };
        assert_eq!(
            iterate_store(CursorDirection::Next, None, None, 1)
                .unwrap()
                .key,
            key(1.0)
        );
        let step2 = iterate_store(
            CursorDirection::Next,
            Some(CursorPosition {
                key: key(1.0),
                primary_key: None,
            }),
            None,
            1,
        )
        .unwrap();
        assert_eq!(step2.key, key(2.0));
        assert_eq!(step2.value, vec![2]);
        let advanced = iterate_store(
            CursorDirection::Next,
            Some(CursorPosition {
                key: key(1.0),
                primary_key: None,
            }),
            None,
            2,
        )
        .unwrap();
        assert_eq!(advanced.key, key(3.0));
        assert_eq!(
            iterate_store(CursorDirection::Prev, None, None, 1)
                .unwrap()
                .key,
            key(3.0)
        );
        assert_eq!(
            iterate_store(
                CursorDirection::Next,
                Some(CursorPosition {
                    key: key(1.0),
                    primary_key: None,
                }),
                Some(key(3.0)),
                1,
            )
            .unwrap()
            .key,
            key(3.0)
        );

        let iterate_index = |direction, position, key_bound, primary_key, count| {
            SqliteEngine::iterate_index(
                &db.connection,
                store.clone(),
                "by_author",
                IndexedDBKeyRange::default(),
                direction,
                position,
                key_bound,
                primary_key,
                count,
                false,
            )
            .unwrap()
        };
        let first = iterate_index(CursorDirection::Next, None, None, None, 1).unwrap();
        assert_eq!(first.key, IndexedDBKeyType::String("A".to_string()));
        assert_eq!(first.primary_key, key(2.0));
        assert_eq!(first.value, vec![2]);
        let second = iterate_index(
            CursorDirection::Next,
            Some(CursorPosition {
                key: IndexedDBKeyType::String("A".to_string()),
                primary_key: Some(key(2.0)),
            }),
            None,
            None,
            1,
        )
        .unwrap();
        assert_eq!(second.key, IndexedDBKeyType::String("A".to_string()));
        assert_eq!(second.primary_key, key(3.0));
        let third = iterate_index(
            CursorDirection::Next,
            Some(CursorPosition {
                key: IndexedDBKeyType::String("A".to_string()),
                primary_key: Some(key(3.0)),
            }),
            None,
            None,
            1,
        )
        .unwrap();
        assert_eq!(third.key, IndexedDBKeyType::String("B".to_string()));
        assert_eq!(third.primary_key, key(1.0));
        let unique_after_a = iterate_index(
            CursorDirection::NextUnique,
            Some(CursorPosition {
                key: IndexedDBKeyType::String("A".to_string()),
                primary_key: Some(key(3.0)),
            }),
            None,
            None,
            1,
        )
        .unwrap();
        assert_eq!(
            unique_after_a.key,
            IndexedDBKeyType::String("B".to_string())
        );
        assert_eq!(
            iterate_index(CursorDirection::PrevUnique, None, None, None, 1)
                .unwrap()
                .primary_key,
            key(1.0)
        );
        let prev_a = iterate_index(
            CursorDirection::PrevUnique,
            Some(CursorPosition {
                key: IndexedDBKeyType::String("B".to_string()),
                primary_key: Some(key(1.0)),
            }),
            None,
            None,
            1,
        )
        .unwrap();
        assert_eq!(prev_a.key, IndexedDBKeyType::String("A".to_string()));
        // prevunique visits records in descending primary-key order, so the
        // representative for "A" is the highest primary key (3.0).
        assert_eq!(prev_a.primary_key, key(3.0));
        let prev_all = iterate_index(
            CursorDirection::Prev,
            Some(CursorPosition {
                key: IndexedDBKeyType::String("B".to_string()),
                primary_key: Some(key(1.0)),
            }),
            None,
            None,
            1,
        )
        .unwrap();
        assert_eq!(prev_all.key, IndexedDBKeyType::String("A".to_string()));
        assert_eq!(prev_all.primary_key, key(3.0));

        // Deleting a record removes its index entries.
        SqliteEngine::delete_item(&db.connection, store.clone(), IndexedDBKeyRange::only(key(2.0)))
            .unwrap();
        let after_delete = iterate_index(CursorDirection::Next, None, None, None, 1).unwrap();
        assert_eq!(after_delete.primary_key, key(3.0));

        // Overwriting a record replaces its index entries.
        SqliteEngine::put_item(
            &db.connection,
            store.clone(),
            key(1.0),
            vec![10],
            true,
            None,
            &[index_entry("A")],
        )
        .unwrap();
        let overwritten = iterate_index(CursorDirection::Prev, None, None, None, 1).unwrap();
        assert_eq!(overwritten.key, IndexedDBKeyType::String("A".to_string()));
        assert_eq!(overwritten.primary_key, key(3.0));
        // The old "B" entry must be gone and the new "A" entry present.
        let overwritten_unique =
            iterate_index(CursorDirection::PrevUnique, None, None, None, 1).unwrap();
        assert_eq!(
            overwritten_unique.key,
            IndexedDBKeyType::String("A".to_string())
        );
        assert_eq!(overwritten_unique.primary_key, key(3.0));

        // Unique index conflicts roll back the whole put.
        db.create_index(
            "books",
            "unique_author".to_string(),
            KeyPath::String("unique".to_string()),
            true,
            false,
        )
        .unwrap();
        let unique_entry = |value: &str| IndexKeys {
            index_name: "unique_author".to_string(),
            keys: vec![IndexedDBKeyType::String(value.to_string())],
        };
        SqliteEngine::put_item(
            &db.connection,
            store.clone(),
            key(4.0),
            vec![4],
            false,
            None,
            &[unique_entry("U")],
        )
        .unwrap();
        let conflict = SqliteEngine::put_item(
            &db.connection,
            store.clone(),
            key(5.0),
            vec![5],
            false,
            None,
            &[unique_entry("U")],
        )
        .unwrap();
        assert_eq!(conflict, PutItemResult::ConstraintError);
        let rolled_back = SqliteEngine::iterate_object_store(
            &db.connection,
            store.clone(),
            IndexedDBKeyRange::only(key(5.0)),
            CursorDirection::Next,
            None,
            None,
            1,
            false,
        )
        .unwrap();
        assert!(rolled_back.is_none());

        // Clearing the store removes every index entry too.
        SqliteEngine::clear(&db.connection, store.clone()).unwrap();
        assert!(iterate_index(CursorDirection::Next, None, None, None, 1).is_none());
    }

    #[test]
    fn test_multientry_index_entries_and_unique_conflict() {
        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db".to_string());
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin().into(),
            },
            get_pool(),
        )
        .unwrap();
        let store_name = "multi_store";
        db.create_store(store_name, None, false).unwrap();
        db.create_index(
            store_name,
            "multi".to_string(),
            KeyPath::String("tags".to_string()),
            false,
            true,
        )
        .unwrap();
        db.create_index(
            store_name,
            "unique_multi".to_string(),
            KeyPath::String("tags".to_string()),
            true,
            true,
        )
        .unwrap();
        let store = SqliteEngine::object_store_by_name(&db.connection, store_name).unwrap();
        let index_id: i32 = db
            .connection
            .query_row(
                "SELECT id FROM object_store_index WHERE name = 'multi'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let stored_keys = |db: &SqliteEngine, index_id: i32| -> Vec<IndexedDBKeyType> {
            let mut stmt = db
                .connection
                .prepare("SELECT value FROM index_data WHERE index_id = ? ORDER BY value")
                .unwrap();
            stmt.query_map(rusqlite::params![index_id], |row| {
                row.get::<_, Vec<u8>>(0)
            })
            .unwrap()
            .map(|row| encoding::deserialize(&row.unwrap()).unwrap())
            .collect()
        };

        let result = SqliteEngine::put_item(
            &db.connection,
            store.clone(),
            key(1.0),
            vec![1],
            false,
            None,
            &[IndexKeys {
                index_name: "multi".to_string(),
                keys: vec![
                    IndexedDBKeyType::String("a".to_string()),
                    IndexedDBKeyType::String("b".to_string()),
                ],
            }],
        )
        .unwrap();
        assert_eq!(result, PutItemResult::Key(key(1.0)));
        assert_eq!(
            stored_keys(&db, index_id),
            vec![
                IndexedDBKeyType::String("a".to_string()),
                IndexedDBKeyType::String("b".to_string()),
            ]
        );

        // Overwriting replaces all entries belonging to the primary key.
        SqliteEngine::put_item(
            &db.connection,
            store.clone(),
            key(1.0),
            vec![2],
            true,
            None,
            &[IndexKeys {
                index_name: "multi".to_string(),
                keys: vec![
                    IndexedDBKeyType::String("b".to_string()),
                    IndexedDBKeyType::String("c".to_string()),
                ],
            }],
        )
        .unwrap();
        assert_eq!(
            stored_keys(&db, index_id),
            vec![
                IndexedDBKeyType::String("b".to_string()),
                IndexedDBKeyType::String("c".to_string()),
            ]
        );

        SqliteEngine::put_item(
            &db.connection,
            store.clone(),
            key(2.0),
            vec![3],
            false,
            None,
            &[IndexKeys {
                index_name: "unique_multi".to_string(),
                keys: vec![
                    IndexedDBKeyType::String("x".to_string()),
                    IndexedDBKeyType::String("y".to_string()),
                ],
            }],
        )
        .unwrap();
        let conflict = SqliteEngine::put_item(
            &db.connection,
            store.clone(),
            key(3.0),
            vec![4],
            false,
            None,
            &[IndexKeys {
                index_name: "unique_multi".to_string(),
                keys: vec![
                    IndexedDBKeyType::String("y".to_string()),
                    IndexedDBKeyType::String("z".to_string()),
                ],
            }],
        )
        .unwrap();
        assert_eq!(conflict, PutItemResult::ConstraintError);
        assert!(
            SqliteEngine::get_item(
                &db.connection,
                store.clone(),
                IndexedDBKeyRange::only(key(3.0)),
            )
            .unwrap()
            .is_none()
        );
        let unique_rows: i64 = db
            .connection
            .query_row(
                "SELECT COUNT(*) FROM unique_index_data WHERE object_store_id = ?",
                rusqlite::params![store.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unique_rows, 2);

        // PopulateIndex is atomic: a unique conflict inserts nothing.
        db.create_index(
            store_name,
            "unique_backfill".to_string(),
            KeyPath::String("code".to_string()),
            true,
            false,
        )
        .unwrap();
        SqliteEngine::put_item(
            &db.connection,
            store.clone(),
            key(4.0),
            vec![4],
            false,
            None,
            &[],
        )
        .unwrap();
        SqliteEngine::put_item(
            &db.connection,
            store.clone(),
            key(5.0),
            vec![5],
            false,
            None,
            &[],
        )
        .unwrap();
        let conflict = SqliteEngine::populate_index(
            &db.connection,
            store_name,
            "unique_backfill",
            &[
                IndexEntry {
                    primary_key: key(4.0),
                    keys: vec![IndexedDBKeyType::String("same".to_string())],
                },
                IndexEntry {
                    primary_key: key(5.0),
                    keys: vec![IndexedDBKeyType::String("same".to_string())],
                },
            ],
        );
        assert!(matches!(conflict, Err(BackendError::ConstraintError)));
        let backfill_rows: i64 = db
            .connection
            .query_row(
                "SELECT COUNT(*) FROM unique_index_data WHERE object_store_id = ? AND index_id = (SELECT id FROM object_store_index WHERE name = 'unique_backfill')",
                rusqlite::params![store.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(backfill_rows, 0);
    }

    #[test]
    fn test_transaction_rollback_and_index_backfill() {
        fn get_channel<T>() -> (GenericSender<T>, GenericReceiver<T>)
        where
            T: for<'de> Deserialize<'de> + Serialize,
        {
            generic_channel::channel().unwrap()
        }
        fn get_callback<T>(chan: GenericSender<T>) -> GenericCallback<T>
        where
            T: for<'de> Deserialize<'de> + Serialize + Send + Sync,
        {
            GenericCallback::new(move |r| {
                assert!(chan.send(r.unwrap()).is_ok());
            })
            .expect("Could not construct callback")
        }
        fn put_request(
            channel_pair: (GenericSender<BackendResult<PutItemResult>>, GenericReceiver<BackendResult<PutItemResult>>),
            key_value: f64,
            value: Vec<u8>,
            index_keys: Vec<IndexKeys>,
        ) -> (KvsOperation, GenericReceiver<BackendResult<PutItemResult>>) {
            (
                KvsOperation {
                    store_name: "test_store".to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                        callback: get_callback(channel_pair.0),
                        key: Some(key(key_value)),
                        value,
                        should_overwrite: false,
                        key_generator_current_number: None,
                        index_keys,
                    }),
                },
                channel_pair.1,
            )
        }
        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db".to_string());
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin().into(),
            },
            get_pool(),
        )
        .unwrap();
        let store_name = "test_store";
        db.create_store(store_name, None, false).unwrap();
        db.create_index(
            store_name,
            "by_author".to_string(),
            KeyPath::String("author".to_string()),
            false,
            false,
        )
        .unwrap();
        let author_index = vec![IndexKeys {
            index_name: "by_author".to_string(),
            keys: vec![IndexedDBKeyType::String("A".to_string())],
        }];

        // Batch 1 of transaction 1 stays uncommitted.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (request, put1) = put_request(get_channel(), 1.0, vec![1], author_index.clone());
        db.process_transaction(
            KvsTransaction {
                txn_id: 1,
                mode: IndexedDBTxnMode::Readwrite,
                requests: VecDeque::from(vec![request]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        done_rx.recv().unwrap();
        assert!(put1.recv().unwrap().is_ok());
        let store = SqliteEngine::object_store_by_name(&db.connection, store_name).unwrap();
        assert!(
            SqliteEngine::get_item(
                &db.connection,
                store.clone(),
                IndexedDBKeyRange::only(key(1.0)),
            )
            .unwrap()
            .is_none()
        );

        // Batch 2 of the same transaction, then abort: both batches roll back.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (request, put2) = put_request(get_channel(), 2.0, vec![2], author_index.clone());
        db.process_transaction(
            KvsTransaction {
                txn_id: 1,
                mode: IndexedDBTxnMode::Readwrite,
                requests: VecDeque::from(vec![request]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        done_rx.recv().unwrap();
        assert!(put2.recv().unwrap().is_ok());
        db.abort_transaction(1).unwrap();
        for key_value in [1.0, 2.0] {
            assert!(
                SqliteEngine::get_item(
                    &db.connection,
                    store.clone(),
                    IndexedDBKeyRange::only(key(key_value)),
                )
                .unwrap()
                .is_none()
            );
        }
        let index_rows: i64 = db
            .connection
            .query_row(
                "SELECT COUNT(*) FROM index_data WHERE object_store_id = ?",
                rusqlite::params![store.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(index_rows, 0);

        // A committed transaction remains visible and survives later aborts.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (request, put3) = put_request(get_channel(), 3.0, vec![3], author_index);
        db.process_transaction(
            KvsTransaction {
                txn_id: 2,
                mode: IndexedDBTxnMode::Readwrite,
                requests: VecDeque::from(vec![request]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        done_rx.recv().unwrap();
        assert!(put3.recv().unwrap().is_ok());
        db.commit_transaction(2).unwrap();
        assert!(
            SqliteEngine::get_item(
                &db.connection,
                store.clone(),
                IndexedDBKeyRange::only(key(3.0)),
            )
            .unwrap()
            .is_some()
        );

        // Aborting a schema transaction that deletes an existing index restores
        // both its metadata and entries (no metadata-only recreation).
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (delete_index_tx, _delete_index_rx) = get_channel::<BackendError>();
        db.process_transaction(
            KvsTransaction {
                txn_id: 30,
                mode: IndexedDBTxnMode::Versionchange,
                requests: VecDeque::from(vec![KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::Schema(AsyncSchemaOperation::DeleteIndex {
                        callback: get_callback(delete_index_tx),
                        index_name: "by_author".to_string(),
                    }),
                }]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        done_rx.recv().unwrap();
        assert!(
            db.indexes(store_name)
                .unwrap()
                .iter()
                .any(|index| index.name == "by_author")
        );
        db.abort_transaction(30).unwrap();
        assert!(
            db.indexes(store_name)
                .unwrap()
                .iter()
                .any(|index| index.name == "by_author")
        );
        let restored = SqliteEngine::iterate_index(
            &db.connection,
            store.clone(),
            "by_author",
            IndexedDBKeyRange::default(),
            CursorDirection::Next,
            None,
            None,
            None,
            1,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(restored.primary_key, key(3.0));

        // CreateIndex returns existing records so script can extract keys.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (records_tx, records_rx) =
            get_channel::<BackendResult<Option<IndexBackfillChunk>>>();
        db.process_transaction(
            KvsTransaction {
                txn_id: 3,
                mode: IndexedDBTxnMode::Versionchange,
                requests: VecDeque::from(vec![KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::Schema(AsyncSchemaOperation::CreateIndex {
                        callback: get_callback(records_tx),
                        index_name: "backfilled".to_string(),
                        key_path: KeyPath::String("author".to_string()),
                        unique: false,
                        multi_entry: false,
                    }),
                }]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        done_rx.recv().unwrap();
        let chunk = records_rx.recv().unwrap().unwrap().unwrap();
        assert_eq!(chunk.records.len(), 1);
        assert_eq!(chunk.records[0].primary_key, key(3.0));
        assert_eq!(chunk.records[0].value, vec![3]);
        assert!(chunk.next_after.is_none());

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (populate_tx, _populate_rx) =
            get_channel::<BackendResult<Option<IndexBackfillChunk>>>();
        db.process_transaction(
            KvsTransaction {
                txn_id: 3,
                mode: IndexedDBTxnMode::Versionchange,
                requests: VecDeque::from(vec![KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::Schema(AsyncSchemaOperation::PopulateIndex {
                        callback: get_callback(populate_tx),
                        index_name: "backfilled".to_string(),
                        entries: vec![IndexEntry {
                            primary_key: key(3.0),
                            keys: vec![IndexedDBKeyType::String("A".to_string())],
                        }],
                        after_primary_key: None,
                    }),
                }]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        done_rx.recv().unwrap();
        // Uncommitted schema/index changes are invisible to other connections.
        assert!(
            !db.indexes(store_name)
                .unwrap()
                .iter()
                .any(|index| index.name == "backfilled")
        );
        db.abort_transaction(3).unwrap();
        assert!(
            !db.indexes(store_name)
                .unwrap()
                .iter()
                .any(|index| index.name == "backfilled")
        );
        assert!(
            SqliteEngine::get_item(
                &db.connection,
                store.clone(),
                IndexedDBKeyRange::only(key(3.0)),
            )
            .unwrap()
            .is_some()
        );

        // Repeat and commit: index metadata and backfilled entries persist.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (records_tx, records_rx) =
            get_channel::<BackendResult<Option<IndexBackfillChunk>>>();
        db.process_transaction(
            KvsTransaction {
                txn_id: 4,
                mode: IndexedDBTxnMode::Versionchange,
                requests: VecDeque::from(vec![KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::Schema(AsyncSchemaOperation::CreateIndex {
                        callback: get_callback(records_tx),
                        index_name: "backfilled".to_string(),
                        key_path: KeyPath::String("author".to_string()),
                        unique: false,
                        multi_entry: false,
                    }),
                }]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        done_rx.recv().unwrap();
        assert_eq!(
            records_rx
                .recv()
                .unwrap()
                .unwrap()
                .unwrap()
                .records
                .len(),
            1
        );
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (populate_tx, _populate_rx) =
            get_channel::<BackendResult<Option<IndexBackfillChunk>>>();
        db.process_transaction(
            KvsTransaction {
                txn_id: 4,
                mode: IndexedDBTxnMode::Versionchange,
                requests: VecDeque::from(vec![KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::Schema(AsyncSchemaOperation::PopulateIndex {
                        callback: get_callback(populate_tx),
                        index_name: "backfilled".to_string(),
                        entries: vec![IndexEntry {
                            primary_key: key(3.0),
                            keys: vec![IndexedDBKeyType::String("A".to_string())],
                        }],
                        after_primary_key: None,
                    }),
                }]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        done_rx.recv().unwrap();
        db.commit_transaction(4).unwrap();
        assert!(
            db.indexes(store_name)
                .unwrap()
                .iter()
                .any(|index| index.name == "backfilled")
        );
        let indexed = SqliteEngine::iterate_index(
            &db.connection,
            store,
            "backfilled",
            IndexedDBKeyRange::default(),
            CursorDirection::Next,
            None,
            None,
            None,
            1,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            indexed.key,
            IndexedDBKeyType::String("A".to_string())
        );
        assert_eq!(indexed.primary_key, key(3.0));
    }

    #[test]
    fn test_index_backfill_chunks() {
        fn get_channel<T>() -> (GenericSender<T>, GenericReceiver<T>)
        where
            T: for<'de> Deserialize<'de> + Serialize,
        {
            generic_channel::channel().unwrap()
        }
        fn get_callback<T>(chan: GenericSender<T>) -> GenericCallback<T>
        where
            T: for<'de> Deserialize<'de> + Serialize + Send + Sync,
        {
            GenericCallback::new(move |r| {
                assert!(chan.send(r.unwrap()).is_ok());
            })
            .expect("Could not construct callback")
        }
        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db".to_string());
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db".to_string(),
                origin: test_origin().into(),
            },
            get_pool(),
        )
        .unwrap();
        let store_name = "chunk_store";
        db.create_store(store_name, None, false).unwrap();
        let store = SqliteEngine::object_store_by_name(&db.connection, store_name).unwrap();
        let total_records = INDEX_BACKFILL_CHUNK_SIZE + 2;
        for i in 1..=total_records {
            SqliteEngine::put_item(
                &db.connection,
                store.clone(),
                key(i as f64),
                vec![i as u8],
                false,
                None,
                &[],
            )
            .unwrap();
        }
        let txn_id = 1;

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (create_tx, create_rx) =
            get_channel::<BackendResult<Option<IndexBackfillChunk>>>();
        db.process_transaction(
            KvsTransaction {
                txn_id,
                mode: IndexedDBTxnMode::Versionchange,
                requests: VecDeque::from(vec![KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::Schema(AsyncSchemaOperation::CreateIndex {
                        callback: get_callback(create_tx),
                        index_name: "idx".to_string(),
                        key_path: KeyPath::String("x".to_string()),
                        unique: false,
                        multi_entry: false,
                    }),
                }]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        done_rx.recv().unwrap();
        let first = create_rx.recv().unwrap().unwrap().unwrap();
        assert_eq!(first.records.len(), INDEX_BACKFILL_CHUNK_SIZE);
        assert_eq!(
            first.records.last().unwrap().primary_key,
            key(INDEX_BACKFILL_CHUNK_SIZE as f64)
        );
        assert_eq!(
            first.next_after,
            Some(key(INDEX_BACKFILL_CHUNK_SIZE as f64))
        );

        let entries: Vec<IndexEntry> = first
            .records
            .iter()
            .map(|record| IndexEntry {
                primary_key: record.primary_key.clone(),
                keys: vec![record.primary_key.clone()],
            })
            .collect();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (populate_tx, populate_rx) =
            get_channel::<BackendResult<Option<IndexBackfillChunk>>>();
        db.process_transaction(
            KvsTransaction {
                txn_id,
                mode: IndexedDBTxnMode::Versionchange,
                requests: VecDeque::from(vec![KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::Schema(AsyncSchemaOperation::PopulateIndex {
                        callback: get_callback(populate_tx),
                        index_name: "idx".to_string(),
                        entries,
                        after_primary_key: first.next_after.clone(),
                    }),
                }]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        done_rx.recv().unwrap();
        let second = populate_rx.recv().unwrap().unwrap().unwrap();
        assert_eq!(second.records.len(), 2);
        assert_eq!(second.records[0].primary_key, key((INDEX_BACKFILL_CHUNK_SIZE + 1) as f64));
        assert_eq!(second.records[1].primary_key, key(total_records as f64));
        assert!(second.next_after.is_none());

        let entries: Vec<IndexEntry> = second
            .records
            .iter()
            .map(|record| IndexEntry {
                primary_key: record.primary_key.clone(),
                keys: vec![record.primary_key.clone()],
            })
            .collect();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (final_tx, final_rx) =
            get_channel::<BackendResult<Option<IndexBackfillChunk>>>();
        db.process_transaction(
            KvsTransaction {
                txn_id,
                mode: IndexedDBTxnMode::Versionchange,
                requests: VecDeque::from(vec![KvsOperation {
                    store_name: store_name.to_string(),
                    operation: AsyncOperation::Schema(AsyncSchemaOperation::PopulateIndex {
                        callback: get_callback(final_tx),
                        index_name: "idx".to_string(),
                        entries,
                        after_primary_key: None,
                    }),
                }]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        done_rx.recv().unwrap();
        assert!(final_rx.try_recv().is_err());
        db.commit_transaction(txn_id).unwrap();
        let index_rows: i64 = db
            .connection
            .query_row(
                "SELECT COUNT(*) FROM index_data WHERE object_store_id = ?",
                rusqlite::params![store.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(index_rows as usize, total_records);
        let indexed = SqliteEngine::iterate_index(
            &db.connection,
            store,
            "idx",
            IndexedDBKeyRange::default(),
            CursorDirection::Next,
            None,
            None,
            None,
            1,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(indexed.key, key(1.0));
    }

    #[test]
    fn test_abort_before_worker_start_aborts_requests_and_releases_resources() {
        use std::sync::Barrier;

        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db_abort_race".to_string());
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db_abort_race".to_string(),
                origin: test_origin().into(),
            },
            get_pool(),
        )
        .unwrap();
        db.create_store("test_store", None, false).unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (clear_tx, clear_rx) = generic_channel::channel().unwrap();
        let clear_callback = GenericCallback::new(move |result| {
            let _ = clear_tx.send(result.unwrap());
        })
        .expect("Could not construct callback");
        let gate = Arc::new(TestWorkerGate {
            started: Barrier::new(2),
            release: Barrier::new(2),
        });
        *db.worker_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(gate.clone());
        db.process_transaction(
            KvsTransaction {
                txn_id: 1,
                mode: IndexedDBTxnMode::Readwrite,
                requests: VecDeque::from(vec![KvsOperation {
                    store_name: "test_store".to_string(),
                    operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::Clear(
                        clear_callback,
                    )),
                }]),
            },
            Box::new(move || {
                let _ = done_tx.send(());
            }),
        );
        gate.started.wait();
        // Committing while the worker owns the transaction must fail without
        // clearing abort/startup state.
        assert!(db.commit_transaction(1).is_err());
        db.abort_transaction(1).unwrap();
        gate.release.wait();
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(matches!(clear_rx.try_recv(), Ok(Err(BackendError::Abort))));
        let state = db
            .transactions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(state.connections.is_empty());
        assert!(state.running.is_empty());
        assert!(state.aborted.is_empty());
    }

    #[test]
    fn test_unique_index_accepts_duplicate_key_in_same_record() {
        let (_data_directory, path, created, _proxy_map, _handle) =
            create_db("test_db_unique_duplicate".to_string());
        let db = SqliteEngine::new(
            path,
            created,
            &IndexedDBDescription {
                name: "test_db_unique_duplicate".to_string(),
                origin: test_origin().into(),
            },
            get_pool(),
        )
        .unwrap();
        db.create_store("books", None, false).unwrap();
        db.create_index(
            "books",
            "uid".to_string(),
            KeyPath::String("id".to_string()),
            true,
            false,
        )
        .unwrap();
        let store = SqliteEngine::object_store_by_name(&db.connection, "books").unwrap();
        let duplicate_keys = vec![IndexKeys {
            index_name: "uid".to_string(),
            keys: vec![
                IndexedDBKeyType::String("A".to_string()),
                IndexedDBKeyType::String("A".to_string()),
            ],
        }];
        assert!(matches!(
            SqliteEngine::put_item(
                &db.connection,
                store.clone(),
                key(1.0),
                vec![1],
                false,
                None,
                &duplicate_keys,
            )
            .unwrap(),
            PutItemResult::Key(_)
        ));
        assert!(matches!(
            SqliteEngine::put_item(
                &db.connection,
                store,
                key(2.0),
                vec![2],
                false,
                None,
                &duplicate_keys,
            )
            .unwrap(),
            PutItemResult::ConstraintError
        ));
    }
}
