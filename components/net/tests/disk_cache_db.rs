/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#[path = "../disk_cache_db.rs"]
mod cache_db;

use rusqlite::Connection;

fn database() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE disk_cache (
            key TEXT PRIMARY KEY, data BLOB NOT NULL,
            size INTEGER NOT NULL, insertion_timestamp INTEGER NOT NULL
        );",
    )
    .unwrap();
    db
}

fn insert(db: &Connection, key: &str, timestamp: i64) {
    // Legacy size metadata need not match the actual number of bytes.
    db.execute(
        "INSERT INTO disk_cache VALUES (?1, X'010203', -1, ?2)",
        (key, timestamp),
    )
    .unwrap();
}

#[test]
fn disk_cache_preserves_contents_when_clear_fails() {
    let db = database();
    insert(&db, "entry", 1);
    db.execute_batch(
        "CREATE TRIGGER reject_delete BEFORE DELETE ON disk_cache
         BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
    )
    .unwrap();
    assert!(cache_db::clear(&db).is_err());
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM disk_cache", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    db.execute_batch("DROP TRIGGER reject_delete;").unwrap();
    cache_db::clear(&db).unwrap();
    assert_eq!(cache_db::take(&db, "entry", 10).unwrap(), None);
}

#[test]
fn disk_cache_prunes_oldest_entries_using_actual_blob_size() {
    let mut db = database();
    insert(&db, "new", 2);
    insert(&db, "old", 1);
    insert(&db, "newer", 3);
    let transaction = db.transaction().unwrap();
    cache_db::prune(&transaction, 14).unwrap();
    transaction.commit().unwrap();
    assert_eq!(cache_db::take(&db, "old", 6).unwrap(), None);
    assert_eq!(
        cache_db::take(&db, "newer", 6).unwrap(),
        Some(vec![1, 2, 3])
    );
    assert_eq!(cache_db::take(&db, "new", 6).unwrap(), Some(vec![1, 2, 3]));
    assert_eq!(cache_db::take(&db, "new", 6).unwrap(), None);
}

#[test]
fn disk_cache_rolls_back_insert_when_pruning_fails() {
    let mut db = database();
    insert(&db, "old", 1);
    db.execute_batch(
        "CREATE TRIGGER reject_delete BEFORE DELETE ON disk_cache
         BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
    )
    .unwrap();
    {
        let transaction = db.transaction().unwrap();
        insert(&transaction, "new", 2);
        assert!(cache_db::prune(&transaction, 3).is_err());
    }
    db.execute_batch("DROP TRIGGER reject_delete;").unwrap();
    assert_eq!(cache_db::take(&db, "new", 3).unwrap(), None);
    assert_eq!(cache_db::take(&db, "old", 3).unwrap(), Some(vec![1, 2, 3]));
}

#[test]
fn disk_cache_treats_malformed_or_oversize_payloads_as_misses() {
    let db = database();
    db.execute("INSERT INTO disk_cache VALUES ('bad', 'text', -1, 0)", [])
        .unwrap();
    insert(&db, "oversize", 1);
    assert_eq!(cache_db::take(&db, "bad", 10).unwrap(), None);
    assert_eq!(cache_db::take(&db, "oversize", 2).unwrap(), None);
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM disk_cache", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}
