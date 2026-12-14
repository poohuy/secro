/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use rusqlite::{Connection, OptionalExtension, Transaction};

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
    let size: i64 = db.query_row(
        "SELECT COALESCE(SUM(length(data) + length(CAST(key AS BLOB))), 0) FROM disk_cache",
        [],
        |row| row.get(0),
    )?;
    if size > max_size {
        // Retain the newest prefix that fits. Use bytes stored in the BLOB,
        // rather than metadata that can be stale or malformed in old caches.
        db.execute(
            "DELETE FROM disk_cache WHERE rowid IN (
                SELECT rowid FROM (
                    SELECT rowid, SUM(length(data) + length(CAST(key AS BLOB))) OVER (
                        ORDER BY insertion_timestamp DESC, rowid DESC
                        ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW
                    ) AS retained_size FROM disk_cache
                ) WHERE retained_size > ?1
            )",
            [max_size],
        )?;
    }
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
