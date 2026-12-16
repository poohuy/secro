/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The client storage registry: storage sheds, shelves, buckets, bottles and the databases created
//! in them, persisted in a SQLite database.

use std::fmt::Debug;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use cap_std::fs::Dir;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction};
use uuid::Uuid;
use vedro_types::{
    BucketMode, MAX_CACHE_NAME_BYTES, MAX_CACHE_NAMES, MAX_CACHE_NAMES_BYTES, StorageIdentifier,
    StorageType,
};

use crate::ClientStorageError;

/// <https://storage.spec.whatwg.org/#storage-quota>
/// The storage quota of a storage shelf is an implementation-defined conservative estimate of the
/// total amount of bytes it can hold. We use 10 GiB per shelf, matching Firefox's documented
/// limit (<https://developer.mozilla.org/en-US/docs/Web/API/Storage_API/Storage_quotas_and_eviction_criteria>).
const STORAGE_SHELF_QUOTA_BYTES: u64 = 10 * 1024 * 1024 * 1024;

pub trait RegistryEngine {
    type Error: Debug;
    fn databases(&self, bottle_id: i64) -> Result<Vec<(String, PathBuf)>, Self::Error>;
    fn create_database(
        &mut self,
        bottle_id: i64,
        name: String,
    ) -> Result<(PathBuf, bool), ClientStorageError<Self::Error>>;
    fn delete_database(
        &mut self,
        bottle_id: i64,
        name: String,
    ) -> Result<(), ClientStorageError<Self::Error>>;
    /// Returns the id of the storage bottle; the caller selects the shed and wraps the
    /// bottle in a storage proxy map.
    fn obtain_a_storage_bottle_map(
        &mut self,
        shed: Shed,
        storage_identifier: StorageIdentifier,
        origin: &str,
    ) -> Result<i64, ClientStorageError<Self::Error>>;
    fn persisted(&mut self, origin: &str) -> Result<bool, String>;
    fn persist(&mut self, origin: &str, permission_granted: bool) -> Result<bool, String>;
    fn estimate(&mut self, origin: &str) -> Result<(u64, u64), String> {
        let (job, quota) = self.prepare_estimate(origin)?;
        Ok((job.usage()?, quota))
    }

    /// Captures the database directory identifiers for an estimate without
    /// walking the filesystem, so the caller can perform the walk off-thread.
    fn prepare_estimate(&mut self, origin: &str) -> Result<(EstimateJob, u64), String>;
}

/// Only a UUID from the registry may select a directory. Legacy profiles
/// include the previous absolute path; its prefix never participates in file I/O.
fn directory_id(stored: &str) -> rusqlite::Result<Uuid> {
    let invalid =
        || rusqlite::Error::InvalidPath(PathBuf::from("invalid database directory identifier"));
    let mut parts = stored.rsplit(['/', '\\']);
    let name = parts.next().ok_or_else(invalid)?;
    let id = Uuid::parse_str(name).map_err(|_| invalid())?;
    if id.to_string() != name {
        return Err(invalid());
    }
    if let Some(shard) = parts.next() &&
        (shard != &name[35..] || parts.next() != Some("bottles"))
    {
        return Err(invalid());
    }
    Ok(id)
}

struct DatabaseDirectories {
    path: PathBuf,
    root: Dir,
}

impl DatabaseDirectories {
    fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            path: self.path.clone(),
            root: self.root.try_clone()?,
        })
    }

    fn open(path: &Path) -> io::Result<Self> {
        let parent = path
            .parent()
            .ok_or(io::ErrorKind::InvalidInput)?
            .canonicalize()?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let root = Dir::open_ambient_dir(&parent, cap_std::ambient_authority())?;
        let root = Self::open_child(&root, Path::new(name))?;
        let path = parent.join(name);
        Ok(Self { path, root })
    }

    fn open_child(parent: &Dir, name: &Path) -> io::Result<Dir> {
        let parent = parent.try_clone()?.into_std_file();
        cap_primitives::fs::open_dir_nofollow(&parent, name).map(Dir::from_std_file)
    }

    fn child(parent: &Dir, name: &str, create: bool) -> io::Result<Dir> {
        if create &&
            let Err(error) = parent.create_dir(name) &&
            error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(error);
        }
        Self::open_child(parent, Path::new(name))
    }

    fn shard(&self, id: Uuid, create: bool) -> io::Result<Dir> {
        let bottles = Self::child(&self.root, "bottles", create)?;
        Self::child(&bottles, &id.to_string()[35..], create)
    }

    fn open_database(&self, id: Uuid) -> io::Result<Dir> {
        Self::child(&self.shard(id, false)?, &id.to_string(), false)
    }

    fn path(&self, id: Uuid) -> PathBuf {
        let name = id.to_string();
        self.path.join("bottles").join(&name[35..]).join(name)
    }
}

pub struct SqliteEngine {
    connection: Connection,
    directories: Option<DatabaseDirectories>,
}

impl SqliteEngine {
    pub fn new(base_dir: PathBuf) -> rusqlite::Result<Self> {
        let directories = DatabaseDirectories::open(&base_dir)
            .map_err(|_| rusqlite::Error::InvalidPath(base_dir))?;
        let db_path = directories.path.join("reg.sqlite");
        let connection = Connection::open_with_flags(
            db_path,
            OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        // The registry is latency-sensitive: every storage access resolves a bottle.
        // WAL avoids reader/writer blocking; FULL sync preserves the previous
        // durability guarantees, and journal_size_limit truncates the WAL file
        // after checkpoints. Enabling WAL is best-effort so an existing DB or
        // filesystem that rejects WAL can still open with the default journal.
        let _ = connection.execute_batch("PRAGMA journal_mode = WAL;");
        connection.execute_batch(
            "PRAGMA synchronous = FULL;\nPRAGMA journal_size_limit = 0;",
        )?;
        Self::init(&connection)?;
        Self::migrate_directories(&connection)?;
        Ok(Self {
            connection,
            directories: Some(directories),
        })
    }

    /// The fallback registry can still answer in-memory requests when its
    /// backing directory is unavailable. File operations then report an error.
    pub fn memory(base_dir: PathBuf) -> rusqlite::Result<Self> {
        let connection = Connection::open_in_memory()?;
        Self::init(&connection)?;
        Self::migrate_directories(&connection)?;
        let directories = std::fs::create_dir_all(&base_dir)
            .and_then(|()| DatabaseDirectories::open(&base_dir))
            .ok();
        Ok(Self {
            connection,
            directories,
        })
    }

    fn migrate_directories(db: &Connection) -> rusqlite::Result<()> {
        let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        match version {
            0 => {},
            1 => return Ok(()),
            _ => return Err(rusqlite::Error::InvalidQuery),
        }
        let tx = db.unchecked_transaction()?;
        // Bound both the number and size of paths read from an old profile.
        let mut last = 0_i64;
        loop {
            let mut stmt = tx.prepare("SELECT id,path FROM directories WHERE id > ?1 AND length(CAST(path AS BLOB)) <= 32768 ORDER BY id LIMIT 128")?;
            let rows = stmt
                .query_map([last], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            if rows.is_empty() {
                break;
            }
            for (row, stored) in rows {
                last = row;
                if let Ok(id) = directory_id(&stored) {
                    tx.execute(
                        "UPDATE directories SET path=?1 WHERE id=?2",
                        (id.to_string(), row),
                    )?;
                }
            }
        }
        tx.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS unique_database_directory ON directories(path)",
            [],
        )?;
        tx.pragma_update(None, "user_version", 1)?;
        tx.commit()
    }

    fn init(connection: &Connection) -> rusqlite::Result<()> {
        connection.execute(r#"PRAGMA foreign_keys = ON;"#, [])?;
        connection.execute(
            r#"CREATE TABLE IF NOT EXISTS sheds (
            id INTEGER PRIMARY KEY,
            storage_type TEXT NOT NULL,
            browsing_context TEXT
        );"#,
            [],
        )?;

        // Note: indices required for ON CONFLICT to work.
        connection.execute(
            r#"CREATE UNIQUE INDEX IF NOT EXISTS idx_sheds_local
        ON sheds(storage_type) WHERE browsing_context IS NULL;"#,
            [],
        )?;
        connection.execute(
            r#"CREATE UNIQUE INDEX IF NOT EXISTS idx_sheds_session
        ON sheds(browsing_context) WHERE browsing_context IS NOT NULL;"#,
            [],
        )?;

        connection.execute(
            r#"CREATE TABLE IF NOT EXISTS shelves (
            id INTEGER PRIMARY KEY,
            shed_id INTEGER NOT NULL,
            origin TEXT NOT NULL,
            UNIQUE (shed_id, origin),
            FOREIGN KEY (shed_id) REFERENCES sheds(id) ON DELETE CASCADE
        );"#,
            [],
        )?;

        // Note: name is to support https://wicg.github.io/storage-buckets/
        connection.execute(
            r#"CREATE TABLE IF NOT EXISTS buckets (
            id INTEGER PRIMARY KEY,
            shelf_id INTEGER NOT NULL UNIQUE,
            persisted BOOLEAN DEFAULT 0,
            name TEXT,
            mode TEXT,
            expires DATETIME,
            FOREIGN KEY (shelf_id) REFERENCES shelves(id) ON DELETE CASCADE
        );"#,
            [],
        )?;

        // Note: quota not in db, hardcoded at https://storage.spec.whatwg.org/#storage-endpoint-quota
        connection.execute(
            r#"CREATE TABLE IF NOT EXISTS bottles (
                    id INTEGER PRIMARY KEY,
                    bucket_id INTEGER NOT NULL,
                    identifier TEXT NOT NULL,  -- "idb", "ls", "opfs", "cache"
                    UNIQUE (bucket_id, identifier),
                    FOREIGN KEY (bucket_id) REFERENCES buckets(id) ON DELETE CASCADE
                );"#,
            [],
        )?;

        connection.execute(
            r#"CREATE TABLE IF NOT EXISTS databases (
                    id INTEGER PRIMARY KEY,
                    bottle_id INTEGER NOT NULL,
                    name TEXT NOT NULL,
                    UNIQUE (bottle_id, name),
                    FOREIGN KEY (bottle_id) REFERENCES bottles(id) ON DELETE CASCADE
                );
                "#,
            [],
        )?;

        connection.execute(
            r#"CREATE TABLE IF NOT EXISTS directories (
                id INTEGER PRIMARY KEY,
                database_id INTEGER NOT NULL UNIQUE,
                path TEXT NOT NULL,
                FOREIGN KEY (database_id) REFERENCES databases(id) ON DELETE CASCADE
            );"#,
            [],
        )?;

        connection.execute_batch(
            r#"
                CREATE UNIQUE INDEX IF NOT EXISTS sheds_local_identity_idx
                ON sheds(storage_type)
                WHERE storage_type = 'local' AND browsing_context IS NULL;

                CREATE UNIQUE INDEX IF NOT EXISTS sheds_session_identity_idx
                ON sheds(storage_type, browsing_context)
                WHERE storage_type = 'session' AND browsing_context IS NOT NULL;

                CREATE UNIQUE INDEX IF NOT EXISTS shelves_origin_shed_identity_idx
                ON shelves(origin, shed_id);
            "#,
        )?;
        // TODO: Delete expired and non-persistent buckets on startup
        Ok(())
    }
}

/// <https://storage.spec.whatwg.org/#storage-shed>
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Shed {
    /// The user agent’s storage shed, holding local storage.
    Local,
    /// The storage shed of a traversable navigable, holding session storage. Identified by
    /// the string form of the browsing context used as the traversable navigable.
    Session(String),
}

impl Shed {
    fn storage_type(&self) -> StorageType {
        match self {
            Shed::Local => StorageType::Local,
            Shed::Session(_) => StorageType::Session,
        }
    }
}

fn ensure_storage_shed(shed: &Shed, tx: &Transaction) -> rusqlite::Result<i64> {
    let storage_type = shed.storage_type();
    match shed {
        Shed::Session(browsing_context) => {
            tx.execute(
                "INSERT INTO sheds (storage_type, browsing_context) VALUES (?1, ?2) ON CONFLICT DO NOTHING;",
                (storage_type.as_str(), browsing_context.as_str()),
            )?;

            tx.query_row(
                "SELECT id FROM sheds WHERE storage_type = ?1 AND browsing_context = ?2;",
                (storage_type.as_str(), browsing_context.as_str()),
                |row| row.get(0),
            )
        },
        Shed::Local => {
            tx.execute(
                "INSERT INTO sheds (storage_type, browsing_context) VALUES (?1, NULL) ON CONFLICT DO NOTHING;",
                [storage_type.as_str()],
            )?;

            tx.query_row(
                "SELECT id FROM sheds WHERE storage_type = ?1 AND browsing_context IS NULL;",
                [storage_type.as_str()],
                |row| row.get(0),
            )
        },
    }
}

/// Resolve an existing bottle without writing to the registry.
fn find_bottle_id(
    connection: &Connection,
    shed: &Shed,
    storage_identifier: &StorageIdentifier,
    origin: &str,
) -> rusqlite::Result<Option<i64>> {
    let (storage_type, browsing_context) = match shed {
        Shed::Local => (StorageType::Local.as_str(), None),
        Shed::Session(browsing_context) => {
            (StorageType::Session.as_str(), Some(browsing_context.as_str()))
        },
    };
    connection
        .query_row(
            "SELECT bottles.id
             FROM sheds
             JOIN shelves ON shelves.shed_id = sheds.id
             JOIN buckets ON buckets.shelf_id = shelves.id
             JOIN bottles ON bottles.bucket_id = buckets.id
             WHERE sheds.storage_type = ?1
               AND sheds.browsing_context IS ?2
               AND shelves.origin = ?3
               AND bottles.identifier = ?4
             LIMIT 1;",
            rusqlite::params![
                storage_type,
                browsing_context,
                origin,
                storage_identifier.as_str()
            ],
            |row| row.get(0),
        )
        .optional()
}

/// Resolve the default bucket of an existing local storage shelf without writing.
fn local_default_bucket_id(connection: &Connection, origin: &str) -> rusqlite::Result<Option<i64>> {
    connection
        .query_row(
            "SELECT buckets.id
             FROM sheds
             JOIN shelves ON shelves.shed_id = sheds.id
             JOIN buckets ON buckets.shelf_id = shelves.id
             WHERE sheds.storage_type = ?1
               AND sheds.browsing_context IS NULL
               AND shelves.origin = ?2
             LIMIT 1;",
            rusqlite::params![StorageType::Local.as_str(), origin],
            |row| row.get(0),
        )
        .optional()
}

/// <https://storage.spec.whatwg.org/#create-a-storage-bucket>
fn create_a_storage_bucket(
    shelf_id: i64,
    storage_type: StorageType,
    tx: &Transaction,
) -> rusqlite::Result<i64> {
    // Step 1. Let bucket be null.
    // Step 2. If type is "local", then set bucket to a new local storage bucket.
    let bucket_id: i64 = if let StorageType::Local = storage_type {
        tx.query_row(
            "INSERT INTO buckets (mode, shelf_id) VALUES (?1, ?2)
             ON CONFLICT(shelf_id) DO UPDATE SET shelf_id = excluded.shelf_id
             RETURNING id;",
            rusqlite::params![BucketMode::default().as_str(), shelf_id],
            |row| row.get(0),
        )?
    } else {
        // Step 3. Otherwise:
        // Step 3.1. Assert: type is "session".
        // Step 3.2. Set bucket to a new session storage bucket.
        tx.query_row(
            "INSERT INTO buckets (shelf_id) VALUES (?1)
             ON CONFLICT(shelf_id) DO UPDATE SET shelf_id = excluded.shelf_id
             RETURNING id;",
            [shelf_id],
            |row| row.get(0),
        )?
    };

    // Step 4. For each endpoint of registered storage endpoints whose types contain type,
    // set bucket’s bottle map[endpoint’s identifier] to
    // a new storage bottle whose quota is endpoint’s quota.

    // <https://storage.spec.whatwg.org/#registered-storage-endpoints>
    let registered_endpoints = match storage_type {
        StorageType::Local => vec![
            StorageIdentifier::Caches,
            StorageIdentifier::IndexedDB,
            StorageIdentifier::LocalStorage,
            StorageIdentifier::ServiceWorkerRegistrations,
        ],
        StorageType::Session => vec![StorageIdentifier::SessionStorage],
    };

    for identifier in registered_endpoints {
        tx.execute(
            "INSERT INTO bottles (bucket_id, identifier) VALUES (?1, ?2)
             ON CONFLICT(bucket_id, identifier) DO NOTHING;",
            (bucket_id, identifier.as_str()),
        )?;
    }

    // Step 5. Return bucket.
    Ok(bucket_id)
}

/// <https://storage.spec.whatwg.org/#create-a-storage-shelf>
fn create_a_storage_shelf(
    shed: i64,
    origin: &str,
    storage_type: StorageType,
    tx: &Transaction,
) -> rusqlite::Result<StorageShelf> {
    // To create a storage shelf, given a storage type type, run these steps:
    // Step 1. Let shelf be a new storage shelf.
    // Step 2.  Set shelf’s bucket map["default"] to the result of running create a storage bucket with type.
    let shelf_id: i64 = tx.query_row(
        "INSERT INTO shelves (shed_id, origin) VALUES (?1, ?2)
         ON CONFLICT(shed_id, origin) DO UPDATE SET origin = excluded.origin
         RETURNING id;",
        rusqlite::params![shed, origin],
        |row| row.get(0),
    )?;

    // Step 3. Return shelf.
    Ok(StorageShelf {
        default_bucket_id: create_a_storage_bucket(shelf_id, storage_type, tx)?,
    })
}

/// <https://storage.spec.whatwg.org/#obtain-a-storage-shelf>
fn obtain_a_storage_shelf(
    shed: i64,
    origin: &str,
    storage_type: StorageType,
    tx: &Transaction,
) -> rusqlite::Result<StorageShelf> {
    create_a_storage_shelf(shed, origin, storage_type, tx)
}

/// <https://storage.spec.whatwg.org/#storage-shelf>
///
/// A storage shelf exists for each storage key within a storage shed. It holds a bucket map, which
/// is a map of strings to storage buckets.
struct StorageShelf {
    default_bucket_id: i64,
}

/// <https://storage.spec.whatwg.org/#obtain-a-local-storage-shelf>
///
/// To obtain a local storage shelf, given an environment settings object environment, return the
/// result of running obtain a storage shelf with the user agent’s storage shed, environment, and
/// "local".
fn obtain_a_local_storage_shelf(origin: &str, tx: &Transaction) -> Result<StorageShelf, String> {
    if let Some(default_bucket_id) =
        local_default_bucket_id(tx, origin).map_err(|error| error.to_string())?
    {
        return Ok(StorageShelf { default_bucket_id });
    }
    let shed = ensure_storage_shed(&Shed::Local, tx).map_err(|error| error.to_string())?;
    obtain_a_storage_shelf(shed, origin, StorageType::Local, tx).map_err(|error| error.to_string())
}

/// <https://storage.spec.whatwg.org/#bucket-mode>
///
/// A local storage bucket has a mode, which is "best-effort" or "persistent". It is initially
/// "best-effort".
fn bucket_mode(bucket_id: i64, tx: &Transaction) -> rusqlite::Result<BucketMode> {
    let mode: String = tx.query_row(
        "SELECT mode FROM buckets WHERE id = ?1;",
        [bucket_id],
        |row| row.get(0),
    )?;
    Ok(BucketMode::from_str(&mode).unwrap_or_default())
}

/// <https://storage.spec.whatwg.org/#dom-storagemanager-persist>
///
/// Set bucket’s mode to "persistent".
fn set_bucket_mode(bucket_id: i64, mode: BucketMode, tx: &Transaction) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE buckets SET mode = ?1, persisted = ?2 WHERE id = ?3;",
        (
            mode.as_str(),
            matches!(mode, BucketMode::Persistent),
            bucket_id,
        ),
    )?;
    Ok(())
}

/// A bounded filesystem usage calculation captured from a coherent registry
/// snapshot. The job only owns directory capabilities and UUIDs, so it can run
/// on a worker without holding the registry transaction or message loop.
pub struct EstimateJob {
    directories: Option<DatabaseDirectories>,
    ids: Vec<Uuid>,
}

impl EstimateJob {
    pub fn usage(self) -> Result<u64, String> {
        if self.ids.is_empty() {
            return Ok(0);
        }
        let directories = self
            .directories
            .as_ref()
            .ok_or("database directory unavailable")?;
        usage_for_ids(directories, &self.ids)
    }
}

fn database_directory_ids_for_bucket(
    bucket_id: i64,
    tx: &Transaction,
) -> Result<Vec<Uuid>, String> {
    let mut stmt = tx
        .prepare(
            "SELECT CASE WHEN length(CAST(directories.path AS BLOB))=36 THEN directories.path END
             FROM directories
             JOIN databases ON directories.database_id = databases.id
             JOIN bottles ON databases.bottle_id = bottles.id
             WHERE bottles.bucket_id = ?1;",
        )
        .map_err(|error| error.to_string())?;
    let rows = stmt
        .query_map([bucket_id], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?;
    let mut ids = Vec::new();
    for path in rows {
        let path = path.map_err(|error| error.to_string())?;
        ids.push(directory_id(&path).map_err(|error| error.to_string())?);
    }
    Ok(ids)
}

fn usage_for_ids(directories: &DatabaseDirectories, ids: &[Uuid]) -> Result<u64, String> {
    let mut usage = 0_u64;
    for id in ids {
        let dir = match directories.open_database(*id) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        };
        usage = usage.saturating_add(match directory_size(dir, 0) {
            Ok(size) => size,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        });
    }
    Ok(usage)
}

/// <https://storage.spec.whatwg.org/#storage-usage>
///
/// The storage usage of a storage shelf is an implementation-defined rough estimate of the amount
/// of bytes used by it.
fn storage_usage_for_bucket(
    bucket_id: i64,
    tx: &Transaction,
    directories: Option<&DatabaseDirectories>,
) -> Result<u64, String> {
    let ids = database_directory_ids_for_bucket(bucket_id, tx)?;
    if ids.is_empty() {
        return Ok(0);
    }
    let directories = directories.ok_or("database directory unavailable")?;
    usage_for_ids(directories, &ids)
}

/// <https://storage.spec.whatwg.org/#storage-quota>
///
/// The storage quota of a storage shelf is an implementation-defined conservative estimate of the
/// total amount of bytes it can hold. This amount should be less than the total storage space on
/// the device. It must not be a function of the available storage space on the device.
///
/// User agents are strongly encouraged to consider navigation frequency, recency of visits,
/// bookmarking, and permission for "persistent-storage" when determining quotas.
///
/// Directly or indirectly revealing available storage space can lead to fingerprinting and leaking
/// information outside the scope of the origin involved.
fn storage_quota_for_bucket(_bucket_id: i64, _tx: &Transaction) -> Result<u64, String> {
    Ok(STORAGE_SHELF_QUOTA_BYTES)
}

/// <https://storage.spec.whatwg.org/#storage-usage>
///
/// The storage usage of a storage shelf is an implementation-defined rough estimate of the amount
/// of bytes used by it.
fn directory_size(directory: Dir, depth: usize) -> io::Result<u64> {
    if depth > 64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let entries = match directory.entries() {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut size = 0_u64;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let name = entry.file_name();
        let metadata = match directory.symlink_metadata(&name) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.is_file() {
            size = size.saturating_add(metadata.len());
        } else if metadata.is_dir() {
            match DatabaseDirectories::open_child(&directory, Path::new(&name)) {
                Ok(child) => match directory_size(child, depth + 1) {
                    Ok(child_size) => size = size.saturating_add(child_size),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {},
                    Err(error) => return Err(error),
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => {},
                Err(error) => return Err(error),
            }
        }
    }
    Ok(size)
}

fn is_cache_bottle(db: &Connection, bottle: i64) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT identifier = ?2 FROM bottles WHERE id = ?1",
        (bottle, StorageIdentifier::Caches.as_str()),
        |r| r.get(0),
    )
}

fn cache_quota_error() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_TOOBIG),
        Some("CacheStorage name quota exceeded".to_owned()),
    )
}

/// Only numeric length fields cross into Rust, including for oversized legacy profiles.
/// The caller holds one snapshot across validation and use.
fn check_cache_names(db: &Connection, bottle: i64) -> rusqlite::Result<()> {
    let (count, longest, total): (usize, usize, usize) = db.query_row(
        "SELECT COUNT(*), COALESCE(MAX(bytes),0), COALESCE(SUM(bytes),0)
         FROM (SELECT length(CAST(name AS BLOB)) AS bytes FROM databases WHERE bottle_id=?1 LIMIT ?2)",
        (bottle, (MAX_CACHE_NAMES + 1) as i64), |r| {
            Ok((
                r.get::<_, i64>(0)? as usize,
                r.get::<_, i64>(1)? as usize,
                r.get::<_, i64>(2)? as usize,
            ))
        }
    )?;
    if count > MAX_CACHE_NAMES || longest > MAX_CACHE_NAME_BYTES || total > MAX_CACHE_NAMES_BYTES {
        return Err(cache_quota_error());
    }
    Ok(())
}

impl RegistryEngine for SqliteEngine {
    type Error = rusqlite::Error;

    /// Create a database for the indexedDB endpoint.
    fn databases(&self, bottle_id: i64) -> Result<Vec<(String, PathBuf)>, Self::Error> {
        let tx = self.connection.unchecked_transaction()?;
        if is_cache_bottle(&tx, bottle_id)? {
            check_cache_names(&tx, bottle_id)?;
        }
        let mut stmt = tx.prepare(
            "SELECT databases.name, CASE WHEN length(CAST(directories.path AS BLOB)) = 36 THEN directories.path END FROM databases
             JOIN directories ON databases.id = directories.database_id
             WHERE databases.bottle_id = ?1 ORDER BY databases.id",
        )?;
        stmt.query_map([bottle_id], |r| {
            let id = directory_id(&r.get::<_, String>(1)?)?;
            let dirs = self
                .directories
                .as_ref()
                .ok_or(rusqlite::Error::InvalidQuery)?;
            dirs.open_database(id)
                .map_err(|_| rusqlite::Error::InvalidPath(dirs.path(id)))?;
            Ok((r.get(0)?, dirs.path(id)))
        })?
        .collect()
    }

    fn create_database(
        &mut self,
        bottle_id: i64,
        name: String,
    ) -> Result<(PathBuf, bool), ClientStorageError<Self::Error>> {
        let tx = self.connection.transaction()?;

        let is_cache = is_cache_bottle(&tx, bottle_id)?;
        if is_cache && name.len() > MAX_CACHE_NAME_BYTES {
            return Err(cache_quota_error().into());
        }
        // TODO: combine this into a single query (utilizing WITH and a join).
        let database_id: i64 = tx
            .query_row(
                "INSERT INTO databases (bottle_id, name) VALUES (?1, ?2)
             ON CONFLICT(bottle_id, name) DO UPDATE SET name = excluded.name
            RETURNING id;",
                (bottle_id, name),
                |row| row.get(0),
            )
            .map_err(ClientStorageError::Internal)?;

        if is_cache {
            check_cache_names(&tx, bottle_id)?;
        }
        let existing_path: Option<String> = tx
            .query_row(
                "SELECT CASE WHEN length(CAST(path AS BLOB))=36 THEN path END FROM directories WHERE database_id = ?1;",
                [database_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(ClientStorageError::Internal)?;

        let dirs = self
            .directories
            .as_ref()
            .ok_or(ClientStorageError::DirectoryCreationFailed)?;
        if let Some(stored) = existing_path {
            let id = directory_id(&stored)?;
            dirs.open_database(id)
                .map_err(|_| ClientStorageError::DirectoryCreationFailed)?;
            return Ok((dirs.path(id), false));
        }

        let id = Uuid::new_v4();
        let name = id.to_string();
        tx.execute(
            "INSERT INTO directories(database_id,path) VALUES (?1,?2)",
            (database_id, &name),
        )?;
        let shard = dirs
            .shard(id, true)
            .map_err(|_| ClientStorageError::DirectoryCreationFailed)?;
        shard
            .create_dir(&name)
            .map_err(|_| ClientStorageError::DirectoryCreationFailed)?;
        if let Err(error) = tx.commit() {
            let _ = shard.remove_dir(&name);
            return Err(error.into());
        }
        Ok((dirs.path(id), true))
    }

    /// Delete a database for the indexedDB endpoint.
    fn delete_database(
        &mut self,
        bottle_id: i64,
        name: String,
    ) -> Result<(), ClientStorageError<Self::Error>> {
        let tx = self.connection.transaction()?;

        let database_id: i64 = tx.query_row(
            "SELECT id FROM databases WHERE bottle_id = ?1 AND name = ?2;",
            (bottle_id, name.clone()),
            |row| row.get(0),
        )?;

        let path: String = tx.query_row(
            "SELECT CASE WHEN length(CAST(path AS BLOB))=36 THEN path END FROM directories WHERE database_id = ?1;",
            [database_id],
            |row| row.get(0),
        )?;

        tx.execute(
            "DELETE FROM databases WHERE bottle_id = ?1 AND name = ?2;",
            (bottle_id, name),
        )?;

        if tx.changes() == 0 {
            return Err(ClientStorageError::DatabaseDoesNotExist);
        }
        let id = directory_id(&path)?;
        let dirs = self
            .directories
            .as_ref()
            .ok_or(ClientStorageError::DirectoryDeletionFailed)?;
        let removed = dirs
            .shard(id, false)
            .and_then(|shard| shard.remove_dir_all(id.to_string()));
        if let Err(error) = removed &&
            error.kind() != io::ErrorKind::NotFound
        {
            return Err(ClientStorageError::DirectoryDeletionFailed);
        }
        tx.commit()?;

        Ok(())
    }

    /// <https://storage.spec.whatwg.org/#obtain-a-storage-bottle-map>
    fn obtain_a_storage_bottle_map(
        &mut self,
        shed: Shed,
        storage_identifier: StorageIdentifier,
        origin: &str,
    ) -> Result<i64, ClientStorageError<Self::Error>> {
        // Read-only fast path: the common case is that the shed, shelf, bucket and
        // bottle already exist, so avoid a write transaction and its commit.
        if let Some(bottle_id) =
            find_bottle_id(&self.connection, &shed, &storage_identifier, origin)?
        {
            return Ok(bottle_id);
        }
        let tx = self.connection.transaction()?;

        // Steps 1-3 (selecting the shed) are done by the caller.
        let storage_type = shed.storage_type();
        let shed_id = ensure_storage_shed(&shed, &tx)?;

        // Step 4. Let shelf be the result of running obtain a storage shelf, with shed,
        // environment, and type.
        // Step 5. If shelf is failure, then return failure.
        let shelf = obtain_a_storage_shelf(shed_id, origin, storage_type, &tx)?;

        // Step 6. Let bucket be shelf’s bucket map["default"].
        let bucket_id = shelf.default_bucket_id;

        let bottle_id: i64 = tx.query_row(
            "SELECT id FROM bottles WHERE bucket_id = ?1 AND identifier = ?2;",
            (bucket_id, storage_identifier.as_str()),
            |row| row.get(0),
        )?;

        tx.commit()?;

        // Step 7. Let bottle be bucket’s bottle map[identifier].
        // Note: Steps 8-10 (creating and returning the storage proxy map) are done by the
        // caller, which owns the IPC handle that the proxy map needs.
        Ok(bottle_id)
    }

    fn persisted(&mut self, origin: &str) -> Result<bool, String> {
        let tx = self
            .connection
            .transaction()
            .map_err(|error| error.to_string())?;

        // <https://storage.spec.whatwg.org/#dom-storagemanager-persisted>
        // Let shelf be the result of running obtain a local storage shelf with this’s relevant
        // settings object.
        let shelf = obtain_a_local_storage_shelf(origin, &tx)?;

        // Let persisted be true if shelf’s bucket map["default"]'s mode is "persistent";
        // otherwise false.
        // It will be false when there’s an internal error.
        let persisted = bucket_mode(shelf.default_bucket_id, &tx)
            .is_ok_and(|mode| mode == BucketMode::Persistent) &&
            tx.commit().is_ok();

        Ok(persisted)
    }

    fn persist(&mut self, origin: &str, permission_granted: bool) -> Result<bool, String> {
        let tx = self
            .connection
            .transaction()
            .map_err(|error| error.to_string())?;

        // <https://storage.spec.whatwg.org/#dom-storagemanager-persist>
        // Let shelf be the result of running obtain a local storage shelf with this’s relevant
        // settings object.
        let shelf = obtain_a_local_storage_shelf(origin, &tx)?;

        // Let bucket be shelf’s bucket map["default"].
        let bucket_id = shelf.default_bucket_id;

        // Let persisted be true if bucket’s mode is "persistent"; otherwise false.
        // It will be false when there’s an internal error.
        let mut persisted =
            bucket_mode(bucket_id, &tx).is_ok_and(|mode| mode == BucketMode::Persistent);

        // If persisted is false and permission is "granted", then:
        // Set bucket’s mode to "persistent".
        // If there was no internal error, then set persisted to true.
        if !persisted && permission_granted {
            persisted = set_bucket_mode(bucket_id, BucketMode::Persistent, &tx).is_ok();
        }

        if tx.commit().is_err() {
            persisted = false;
        }

        Ok(persisted)
    }

    fn estimate(&mut self, origin: &str) -> Result<(u64, u64), String> {
        let tx = self
            .connection
            .transaction()
            .map_err(|error| error.to_string())?;

        // <https://storage.spec.whatwg.org/#dom-storagemanager-estimate>
        // Let shelf be the result of running obtain a local storage shelf with this’s relevant
        // settings object.
        let shelf = obtain_a_local_storage_shelf(origin, &tx)?;

        // Let usage be storage usage for shelf.
        let usage =
            storage_usage_for_bucket(shelf.default_bucket_id, &tx, self.directories.as_ref())?;
        // Let quota be storage quota for shelf.
        let quota = storage_quota_for_bucket(shelf.default_bucket_id, &tx)?;

        tx.commit().map_err(|error| error.to_string())?;

        Ok((usage, quota))
    }

    fn prepare_estimate(&mut self, origin: &str) -> Result<(EstimateJob, u64), String> {
        let tx = self
            .connection
            .transaction()
            .map_err(|error| error.to_string())?;
        let shelf = obtain_a_local_storage_shelf(origin, &tx)?;
        let ids = database_directory_ids_for_bucket(shelf.default_bucket_id, &tx)?;
        let quota = storage_quota_for_bucket(shelf.default_bucket_id, &tx)?;
        tx.commit().map_err(|error| error.to_string())?;
        let directories = if ids.is_empty() {
            None
        } else {
            Some(
                self.directories
                    .as_ref()
                    .ok_or("database directory unavailable")?
                    .try_clone()
                    .map_err(|error| error.to_string())?,
            )
        };
        Ok((EstimateJob { directories, ids }, quota))
    }
}
