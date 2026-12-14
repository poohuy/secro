/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use servo_base::generic_channel;
use storage::{CacheStorageThreadFactory, ClientStorageThreadFactory, DataDirectory};
use storage_traits::cache_storage::{CacheStorageThreadHandle, CacheStorageThreadMessage};

#[test]
fn test_exit() {
    let directory = DataDirectory::temporary_with_fallback(None);
    let client = ClientStorageThreadFactory::new(&directory);
    let handle: CacheStorageThreadHandle = CacheStorageThreadFactory::new(client);
    let (sender, receiver) = generic_channel::channel().unwrap();
    handle
        .send(CacheStorageThreadMessage::Exit(sender))
        .unwrap();
    receiver.recv().unwrap();

    // Workaround for https://github.com/servo/servo/issues/32912
    #[cfg(windows)]
    std::thread::sleep(std::time::Duration::from_millis(1000));
}

#[test]
fn cache_name_quota_survives_reopen_and_stays_partitioned() {
    use rusqlite::Connection;
    use storage_traits::cache_storage::{
        MAX_CACHE_NAME_BYTES, MAX_CACHE_NAMES, MAX_CACHE_NAMES_BYTES,
    };
    use storage_traits::client_storage::StorageIdentifier;
    use vedro::{RegistryEngine, Shed, SqliteEngine};

    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let mut registry = SqliteEngine::new(root.clone()).unwrap();
    let limited = registry
        .obtain_a_storage_bottle_map(Shed::Local, StorageIdentifier::Caches, "https://a.test")
        .unwrap();
    let neighbor = registry
        .obtain_a_storage_bottle_map(Shed::Local, StorageIdentifier::Caches, "https://b.test")
        .unwrap();
    let name = "x".repeat(MAX_CACHE_NAME_BYTES);
    assert!(
        registry
            .create_database(limited, format!("{name}y"))
            .is_err()
    );
    for index in 0..MAX_CACHE_NAMES_BYTES / MAX_CACHE_NAME_BYTES {
        let prefix = format!("{index:04}-");
        registry
            .create_database(limited, format!("{prefix}{}", &name[prefix.len()..]))
            .unwrap();
    }
    assert!(registry.create_database(limited, "x".into()).is_err());
    registry
        .create_database(neighbor, "neighbor".into())
        .unwrap();
    drop(registry);
    let mut registry = SqliteEngine::new(root.clone()).unwrap();
    assert_eq!(
        registry.databases(limited).unwrap().len(),
        MAX_CACHE_NAMES_BYTES / MAX_CACHE_NAME_BYTES
    );
    let first = registry.databases(limited).unwrap()[0].0.clone();
    registry.delete_database(limited, first).unwrap();
    registry.create_database(limited, "x".into()).unwrap();
    let db = Connection::open(root.join("reg.sqlite")).unwrap();
    let id: i64 = db
        .query_row(
            "SELECT id FROM databases WHERE bottle_id=?1 AND name='x'",
            [limited],
            |r| r.get(0),
        )
        .unwrap();
    db.execute(
        "UPDATE databases SET name=zeroblob(?1) WHERE id=?2",
        (MAX_CACHE_NAME_BYTES as i64 + 1, id),
    )
    .unwrap();
    assert!(registry.databases(limited).is_err());
    db.execute("UPDATE databases SET name='x' WHERE id=?1", [id])
        .unwrap();
    // Old metadata without directory rows still counts towards the creation budget.
    for i in 0..MAX_CACHE_NAMES {
        db.execute(
            "INSERT INTO databases(bottle_id,name) VALUES (?1,?2)",
            (limited, format!("old-{i}")),
        )
        .unwrap();
    }
    assert!(registry.databases(limited).is_err());
    assert!(registry.create_database(limited, "extra".into()).is_err());
    assert_eq!(registry.databases(neighbor).unwrap()[0].0, "neighbor");
}

#[test]
fn cache_storage_open_returns_quota_error_then_accepts_shorter_name() {
    use servo_base::generic_channel::GenericCallback;
    use servo_url::ServoUrl;
    use storage_traits::cache_storage::{
        CacheStorageError, CacheStorageThreadResponse, MAX_CACHE_NAME_BYTES,
    };

    let directory = DataDirectory::temporary_with_fallback(None);
    let client = ClientStorageThreadFactory::new(&directory);
    let handle: CacheStorageThreadHandle = CacheStorageThreadFactory::new(client);
    let area = ServoUrl::parse("https://cache.test").unwrap().origin();
    for (len, allowed) in [
        (MAX_CACHE_NAME_BYTES + 1, false),
        (MAX_CACHE_NAME_BYTES, true),
    ] {
        let (callback, rx) = GenericCallback::new_blocking().unwrap();
        handle
            .send(CacheStorageThreadMessage::OpenCache {
                origin: area.clone().into(),
                cache_name: "n".repeat(len),
                callback,
            })
            .unwrap();
        let CacheStorageThreadResponse::OpenCacheResult { result, .. } = rx.recv().unwrap() else {
            panic!("expected open response")
        };
        if allowed {
            assert!(result.is_ok());
        } else {
            assert!(matches!(result, Err(CacheStorageError::QuotaExceeded)));
        }
    }
    let (sender, rx) = generic_channel::channel().unwrap();
    handle
        .send(CacheStorageThreadMessage::Exit(sender))
        .unwrap();
    rx.recv().unwrap();
}
