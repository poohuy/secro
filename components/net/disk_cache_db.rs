/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use rusqlite::{Connection, OptionalExtension, Transaction};

/// Creates the accounting table, triggers and eviction index, and reconciles
/// the byte total with the rows actually present. Existing caches may carry no
/// accounting table or a stale total, so the total is always rebuilt on open.
pub(crate) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS disk_cache_totals (
            id INTEGER PRIMARY KEY CHECK(id = 1),
            bytes INTEGER NOT NULL
        );
        DROP TRIGGER IF EXISTS disk_cache_totals_insert;
        CREATE TRIGGER disk_cache_totals_insert AFTER INSERT ON disk_cache BEGIN
            UPDATE disk_cache_totals
            SET bytes = bytes
                + COALESCE(length(CAST(NEW.data AS BLOB)), 0)
                + COALESCE(length(CAST(NEW.key AS BLOB)), 0)
            WHERE id = 1;
        END;
        DROP TRIGGER IF EXISTS disk_cache_totals_delete;
        CREATE TRIGGER disk_cache_totals_delete AFTER DELETE ON disk_cache BEGIN
            UPDATE disk_cache_totals
            SET bytes = bytes
                - COALESCE(length(CAST(OLD.data AS BLOB)), 0)
                - COALESCE(length(CAST(OLD.key AS BLOB)), 0)
            WHERE id = 1;
        END;
        DROP TRIGGER IF EXISTS disk_cache_totals_update;
        CREATE TRIGGER disk_cache_totals_update AFTER UPDATE ON disk_cache BEGIN
            UPDATE disk_cache_totals
            SET bytes = bytes
                - COALESCE(length(CAST(OLD.data AS BLOB)), 0)
                - COALESCE(length(CAST(OLD.key AS BLOB)), 0)
                + COALESCE(length(CAST(NEW.data AS BLOB)), 0)
                + COALESCE(length(CAST(NEW.key AS BLOB)), 0)
            WHERE id = 1;
        END;
        -- rowid is implicit in SQLite indexes on rowid tables and cannot be
        -- named in an index definition, so index the timestamp order only.
        CREATE INDEX IF NOT EXISTS disk_cache_eviction_order
            ON disk_cache(insertion_timestamp DESC);",
    )?;
    db.execute(
        "INSERT OR REPLACE INTO disk_cache_totals (id, bytes)
         SELECT 1, COALESCE(SUM(COALESCE(length(CAST(data AS BLOB)), 0) +
            COALESCE(length(CAST(key AS BLOB)), 0)), 0) FROM disk_cache",
        [],
    )?;
    Ok(())
}

pub(crate) fn take(db: &Connection, key: &str, max_size: i64) -> rusqlite::Result<Option<Vec<u8>>> {
    // Do not deserialize or allocate a malformed or oversize payload. Consuming
    // the row and obtaining the payload are one database operation.
    db.query_row(
        "DELETE FROM disk_cache WHERE key = ?1
         RETURNING CASE WHEN typeof(data) = 'blob' AND length(data) <= ?2 THEN data END",
        (key, max_size),
        |row| row.get::<_, Option<Vec<u8>>>(0),
    )
    .optional()
    .map(Option::flatten)
}

pub(crate) fn prune(db: &Transaction<'_>, max_size: i64) -> rusqlite::Result<()> {
    loop {
        let size: i64 = match db
            .query_row("SELECT bytes FROM disk_cache_totals WHERE id = 1", [], |row| {
                row.get(0)
            })
            .optional()?
        {
            Some(size) => size,
            None => {
                // Rebuild a missing accounting row instead of failing closed
                // for the whole cache on a damaged profile.
                let total: i64 = db.query_row(
                    "SELECT COALESCE(SUM(COALESCE(length(CAST(data AS BLOB)), 0) +
                        COALESCE(length(CAST(key AS BLOB)), 0)), 0) FROM disk_cache",
                    [],
                    |row| row.get(0),
                )?;
                db.execute(
                    "INSERT OR REPLACE INTO disk_cache_totals (id, bytes) VALUES (1, ?1)",
                    [total],
                )?;
                total
            },
        };
        if size <= max_size {
            return Ok(());
        }

        // Remove the oldest row that still exists and repeat until the logical
        // total fits. The eviction index keeps each lookup proportional to the
        // number of removed rows rather than the whole table. Actual BLOB
        // lengths are used so malformed legacy size metadata cannot understate
        // the footprint.
        let oldest: Option<i64> = {
            let mut stmt = db.prepare_cached(
                "SELECT rowid FROM disk_cache ORDER BY insertion_timestamp ASC, rowid ASC LIMIT 1",
            )?;
            stmt.query_row([], |row| row.get::<_, i64>(0)).optional()?
        };
        let Some(rowid) = oldest else {
            // The accounting row is inconsistent with an empty table. Reconcile
            // instead of looping forever.
            db.execute("UPDATE disk_cache_totals SET bytes = 0 WHERE id = 1", [])?;
            return Ok(());
        };
        db.execute("DELETE FROM disk_cache WHERE rowid = ?1", [rowid])?;
    }
}

/// Deletes the oldest `fraction_quarters / 4` of rows (at least one row when
/// the table is non-empty) to recover physical pages after SQLITE_FULL.
pub(crate) fn reclaim_oldest(
    db: &Transaction<'_>,
    fraction_quarters: i64,
) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM disk_cache WHERE rowid IN (
            SELECT rowid FROM disk_cache ORDER BY insertion_timestamp ASC, rowid ASC
            LIMIT (SELECT max(1, count(*) * ?1 / 4) FROM disk_cache))",
        [fraction_quarters],
    )?;
    Ok(())
}

pub(crate) fn clear(db: &Connection) -> rusqlite::Result<()> {
    db.execute("DELETE FROM disk_cache", [])?;
    Ok(())
}

pub(crate) fn remove(db: &Connection, key: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM disk_cache WHERE key = ?1", [key])?;
    Ok(())
}
