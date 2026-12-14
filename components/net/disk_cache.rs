/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use log::error;
use malloc_size_of_derive::MallocSizeOf;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use sea_query::{ColumnDef, Iden, SqliteQueryBuilder, Table};
use servo_config::pref;
use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock};

use crate::disk_cache_db;
use crate::http_cache::{CacheEntry, CacheKey, CachedResource};

pub(crate) const DISK_KEY_PREFIX: &str = "v10|";

#[derive(MallocSizeOf)]
pub(crate) struct DiskCache {
    max_size: i64,
    #[ignore_malloc_size_of = "Inline atomic counter"]
    generation: AtomicU64,
    #[ignore_malloc_size_of = "Find a better way"]
    db: TokioMutex<DiskCacheDatabase>,
    #[ignore_malloc_size_of = "Transient queued writes"]
    pending: Mutex<FxHashMap<String, Arc<AtomicBool>>>,
    #[ignore_malloc_size_of = "SQLite connection that holds the session lock"]
    _profile_lock: Mutex<rusqlite::Connection>,
}

struct DiskCacheDatabase {
    connection: rusqlite::Connection,
    usable: bool,
}

struct EncodedWrite {
    key: String,
    footprint: i64,
    timestamp: u64,
    data: Vec<u8>,
}

/// Registered before the write task is spawned to preserve eviction order.
pub(crate) struct PendingDiskWrite {
    cache: Arc<DiskCache>,
    key: String,
    generation: u64,
    superseded: Arc<AtomicBool>,
}

impl PendingDiskWrite {
    pub(crate) async fn store(self, entry: CacheEntry) {
        self.cache.store(&self, entry).await;
    }
}

impl Drop for PendingDiskWrite {
    fn drop(&mut self) {
        let mut pending = self.cache.pending.lock();
        if pending
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.superseded))
        {
            pending.remove(&self.key);
        }
    }
}

/// Identifications for sea_query of the cache table.
enum DiskCacheTable {
    Table,
    Key,
    Data,
    Size,
    InsertionTimestamp,
}

// Mapping between Enum variant and its corresponding string value
impl Iden for DiskCacheTable {
    fn unquoted(&self) -> &str {
        match self {
            DiskCacheTable::Table => "disk_cache",
            DiskCacheTable::Key => "key",
            DiskCacheTable::Data => "data",
            DiskCacheTable::Size => "size",
            DiskCacheTable::InsertionTimestamp => "insertion_timestamp",
        }
    }
}

impl DiskCache {
    /// Try to create a new [`DiskCache`], returning `None` if this fails. This creates the SQLite
    /// table in the cache file if it does not exist and starts a database connection.
    pub(crate) fn new(cache_directory: PathBuf) -> Option<Arc<DiskCache>> {
        Self::new_with_budget(cache_directory, pref!(network_http_disk_cache_size))
    }

    pub(super) fn new_with_budget(cache_directory: PathBuf, budget: u64) -> Option<Arc<DiskCache>> {
        let budget = i64::try_from(budget).ok()?;
        // NOFOLLOW also rejects system directory aliases such as /var on macOS.
        let cache_directory = cache_directory.canonicalize().ok()?;
        let disk_cache_path = cache_directory.join("cache.sqlite3");

        // A clean shutdown may acknowledge only its own cache session.
        let flags = rusqlite::OpenFlags::default() | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let profile_lock = rusqlite::Connection::open_with_flags(
            cache_directory.join("cache.sqlite3.lock"),
            flags,
        )
        .ok()?;
        profile_lock.busy_timeout(std::time::Duration::ZERO).ok()?;
        profile_lock.execute_batch("BEGIN EXCLUSIVE").ok()?;
        let Ok(mut database) = rusqlite::Connection::open_with_flags(&disk_cache_path, flags)
        else {
            error!("Could not open disk cache database");
            return None;
        };

        let journal: String = database
            .pragma_update_and_check(None, "journal_mode", "DELETE", |r| r.get(0))
            .ok()?;
        if !journal.eq_ignore_ascii_case("delete") {
            return None;
        }
        database.pragma_update(None, "synchronous", "FULL").ok()?;
        database.pragma_update(None, "cache_spill", false).ok()?;
        let page_size: i64 = database
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .ok()?;
        // Reserve room for the rollback journal, sector padding and metadata.
        // With spill disabled a transaction journals each original page once.
        let max_pages = budget / 3 / page_size;
        if max_pages < 8 {
            return None;
        }
        let existing: i64 = database
            .pragma_query_value(None, "page_count", |r| r.get(0))
            .ok()?;
        if existing > max_pages {
            // The cache is replaceable. Compact an older database when the
            // profile's disk budget shrinks before accepting new entries.
            disk_cache_db::clear(&database).ok()?;
            database.execute_batch("VACUUM").ok()?;
        }
        let limit: i64 = database
            .pragma_update_and_check(None, "max_page_count", max_pages, |r| r.get(0))
            .ok()?;
        if limit > max_pages {
            return None;
        }
        let max_size = (limit - 4) * page_size;
        let query = Table::create()
            .table(DiskCacheTable::Table)
            .if_not_exists()
            .col(
                ColumnDef::new(DiskCacheTable::Key)
                    .text()
                    .not_null()
                    .primary_key(),
            )
            .col(ColumnDef::new(DiskCacheTable::Data).blob().not_null())
            .col(ColumnDef::new(DiskCacheTable::Size).integer().not_null())
            .col(
                ColumnDef::new(DiskCacheTable::InsertionTimestamp)
                    .integer()
                    .not_null(),
            )
            .build(SqliteQueryBuilder);
        if let Err(e) = database.execute(query.as_str(), ()) {
            error!("Could not create table. DB Error {:?}", e);
            return None;
        }
        if let Err(err) = disk_cache_db::initialize(&database) {
            error!("Could not prepare disk cache accounting: {err}");
            return None;
        }

        let prune = (|| {
            let transaction = database.transaction()?;
            transaction.execute(
                "CREATE TABLE IF NOT EXISTS cache_session (id INTEGER PRIMARY KEY CHECK(id = 1))",
                [],
            )?;
            if transaction.execute("INSERT OR IGNORE INTO cache_session VALUES (1)", [])? == 0 {
                // An interrupted or failed session may have acknowledged an
                // invalidation in memory before SQLite could apply it.
                disk_cache_db::clear(&transaction)?;
            }
            transaction.execute(
                "DELETE FROM disk_cache WHERE key NOT GLOB ?1",
                [format!("{}*", DISK_KEY_PREFIX)],
            )?;
            disk_cache_db::prune(&transaction, max_size)?;
            transaction.commit()
        })();
        if let Err(err) = prune {
            error!("Could not prepare disk cache: {err}");
            return None;
        }
        Some(Arc::new(DiskCache {
            max_size,
            generation: AtomicU64::new(0),
            db: TokioMutex::new(DiskCacheDatabase {
                connection: database,
                usable: true,
            }),
            pending: Mutex::default(),
            _profile_lock: profile_lock.into(),
        }))
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub(crate) fn queue_write(
        self: &Arc<Self>,
        key: CacheKey,
        generation: u64,
    ) -> Option<PendingDiskWrite> {
        let key = key.disk_key()?;
        let mut pending = self.pending.lock();
        if generation != self.generation() {
            return None;
        }
        let superseded = Arc::new(AtomicBool::new(false));
        if let Some(previous) = pending.insert(key.clone(), superseded.clone()) {
            previous.store(true, Ordering::Release);
        }
        Some(PendingDiskWrite {
            cache: self.clone(),
            key,
            generation,
            superseded,
        })
    }

    /// Consumes a cache entry and publishes it before a concurrent clear can proceed.
    #[servo_tracing::instrument(skip(self, key, publish))]
    pub(crate) async fn get<T>(
        &self,
        key: &CacheKey,
        publish: impl FnOnce(CacheEntry) -> T,
    ) -> Option<T> {
        let key = key.disk_key()?;
        // Consume the row under the database lock, but deserialize without it:
        // a large payload must not block unrelated cache keys.
        let (bytes, generation) = {
            let db = self.db.lock().await;
            if !db.usable {
                return None;
            }
            let generation = self.generation();
            let bytes = disk_cache_db::take(&db.connection, &key, self.max_size).ok()??;
            (bytes, generation)
        };
        let value = {
            let _span = profile_traits::trace_span!("deserialize cache request").entered();
            let Ok(value) = postcard::from_bytes(&bytes) else {
                error!("Could not deserialize cached resource");
                return None;
            };
            value
        };
        // A clear or invalidation while deserializing must prevent publication
        // of the entry that was consumed from disk before it.
        let db = self.db.lock().await;
        if !db.usable || self.generation() != generation {
            return None;
        }
        Some(publish(Arc::new(TokioRwLock::new(value))))
    }

    /// Encodes an entry for storage without holding the database lock.
    async fn encode_write(
        write: &PendingDiskWrite,
        entry: CacheEntry,
        max_size: i64,
    ) -> Option<EncodedWrite> {
        let entry = entry.read().await;
        // A large number of variants is still usable in memory. Bound the
        // bookkeeping for a single disk entry and serialize one writer at a time.
        if entry.len() > 128 {
            return None;
        }
        let resources: Vec<&CachedResource> =
            entry.iter().filter(|r| r.can_store_on_disk()).collect();
        if resources.is_empty() {
            return None;
        }
        let Ok(size) = postcard::experimental::serialized_size(&resources) else {
            return None;
        };
        let Ok(footprint) = i64::try_from(size.saturating_add(write.key.len())) else {
            return None;
        };
        if footprint > max_size {
            return None;
        }
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(size).is_err() {
            return None;
        }
        bytes.resize(size, 0);
        let written = match postcard::to_slice(&resources, &mut bytes) {
            Ok(data) => data.len(),
            Err(_) => return None,
        };
        drop(resources);
        drop(entry);
        bytes.truncate(written);
        Some(EncodedWrite {
            key: write.key.clone(),
            footprint,
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            data: bytes,
        })
    }

    /// Stores a cache entry unless an intervening clear or invalidation cancelled the write.
    #[servo_tracing::instrument(skip(self, write, entry))]
    async fn store(&self, write: &PendingDiskWrite, entry: CacheEntry) {
        if write.generation != self.generation() || write.superseded.load(Ordering::Acquire) {
            return;
        }
        let Some(encoded) = Self::encode_write(write, entry, self.max_size).await else {
            return;
        };
        if write.generation != self.generation() || write.superseded.load(Ordering::Acquire) {
            return;
        }
        let mut db = self.db.lock().await;
        if !db.usable
            || write.generation != self.generation()
            || write.superseded.load(Ordering::Acquire)
        {
            return;
        }
        let timestamp = i64::try_from(encoded.timestamp).unwrap_or(i64::MAX);
        let mut insert = |reclaim_quarters: i64| -> rusqlite::Result<()> {
            let tx = db.connection.transaction()?;
            disk_cache_db::remove(&tx, &encoded.key)?;
            if reclaim_quarters > 0 {
                // Indexes and row headers can fill the physical file before its
                // logical byte budget. Each retry starts from the original
                // table state, so delete a strictly larger share of the oldest
                // rows until SQLite can allocate pages for the new row.
                disk_cache_db::reclaim_oldest(&tx, reclaim_quarters)?;
            }
            disk_cache_db::prune(&tx, self.max_size - encoded.footprint)?;
            tx.execute(
                "INSERT INTO disk_cache (key,data,size,insertion_timestamp) VALUES (?1,?2,?3,?4)",
                (
                    &encoded.key,
                    &*encoded.data,
                    encoded.data.len() as i64,
                    timestamp,
                ),
            )?;
            tx.commit()
        };
        let mut reclaim_quarters = 0;
        let result = loop {
            match insert(reclaim_quarters) {
                Ok(()) => break Ok(()),
                Err(error)
                    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) &&
                        reclaim_quarters < 4 =>
                {
                    reclaim_quarters += 1;
                },
                Err(error) => break Err(error),
            }
        };
        if let Err(err) = result {
            error!("Could not store disk cache entry: {err}");
        }
    }

    /// Stores a batch of entries in one transaction so shutdown drains share a
    /// single durability barrier while keeping per-entry eviction order.
    #[servo_tracing::instrument(skip(self, writes))]
    pub(crate) async fn store_batch(&self, writes: Vec<(PendingDiskWrite, CacheEntry)>) {
        let mut jobs = Vec::with_capacity(writes.len());
        for (write, entry) in writes {
            if write.generation != self.generation() || write.superseded.load(Ordering::Acquire) {
                continue;
            }
            let Some(encoded) = Self::encode_write(&write, entry, self.max_size).await else {
                continue;
            };
            if write.generation != self.generation() || write.superseded.load(Ordering::Acquire) {
                continue;
            }
            jobs.push((write, encoded));
        }
        if jobs.is_empty() {
            return;
        }
        let mut db = self.db.lock().await;
        if !db.usable {
            return;
        }
        jobs.retain(|(write, _)| {
            write.generation == self.generation() && !write.superseded.load(Ordering::Acquire)
        });
        if jobs.is_empty() {
            return;
        }
        let mut insert = |reclaim_quarters: i64| -> rusqlite::Result<()> {
            let tx = db.connection.transaction()?;
            if reclaim_quarters > 0 {
                // Reclaim once before inserting the batch so entries already
                // inserted by this transaction are never treated as old rows.
                disk_cache_db::reclaim_oldest(&tx, reclaim_quarters)?;
            }
            for (_, encoded) in &jobs {
                let timestamp = i64::try_from(encoded.timestamp).unwrap_or(i64::MAX);
                disk_cache_db::remove(&tx, &encoded.key)?;
                disk_cache_db::prune(&tx, self.max_size - encoded.footprint)?;
                tx.execute(
                    "INSERT INTO disk_cache (key,data,size,insertion_timestamp) VALUES (?1,?2,?3,?4)",
                    (
                        &encoded.key,
                        &*encoded.data,
                        encoded.data.len() as i64,
                        timestamp,
                    ),
                )?;
            }
            tx.commit()
        };
        let mut reclaim_quarters = 0;
        let result = loop {
            match insert(reclaim_quarters) {
                Ok(()) => break Ok(()),
                Err(error)
                    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) &&
                        reclaim_quarters < 4 =>
                {
                    reclaim_quarters += 1;
                },
                Err(error) => break Err(error),
            }
        };
        if let Err(err) = result {
            error!("Could not store disk cache batch: {err}");
        }
    }

    /// Clears the logical contents of the disk cache. Call from a synchronous context.
    #[servo_tracing::instrument(skip(self, clear_memory))]
    pub(crate) fn clear(&self, clear_memory: impl FnOnce()) -> rusqlite::Result<()> {
        let mut db = self.db.blocking_lock();
        clear_memory();
        self.generation.fetch_add(1, Ordering::Relaxed);
        let result = disk_cache_db::clear(&db.connection);
        db.usable = result.is_ok();
        result
    }

    pub(crate) async fn invalidate(&self, key: &CacheKey, remove_from_memory: impl FnOnce()) {
        let mut db = self.db.lock().await;
        remove_from_memory();
        // Also discard queued writes. A concurrent eviction may already have detached the entry.
        self.generation.fetch_add(1, Ordering::Relaxed);
        if db.usable
            && let Some(key) = key.disk_key()
            && let Err(err) = disk_cache_db::remove(&db.connection, &key)
        {
            error!("Could not invalidate disk cache entry: {err}");
            db.usable = disk_cache_db::clear(&db.connection).is_ok();
        }
    }
}

impl Drop for DiskCache {
    fn drop(&mut self) {
        let db = self.db.get_mut();
        if db.usable
            && db
                .connection
                .execute("DELETE FROM cache_session", [])
                .is_err()
        {
            error!("Could not mark disk cache shutdown clean");
        }
    }
}
