/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::BTreeSet;
use std::path::PathBuf;

use net_traits::pub_domains::{Site, registered_domain_name};
use net_traits::request::NetworkClientContext;
use rusqlite::{Connection, TransactionBehavior, params};
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_url::ServoUrl;
use storage_traits::service_worker::{InstalledWorker, WorkerRegistrationStore};

/// One SQLite transaction replaces the last usable worker and all of its imported scripts.
pub struct RegistrationStore {
    path: PathBuf,
    connection: Option<Connection>,
}

impl RegistrationStore {
    pub fn new(directory: &crate::DataDirectory) -> Self {
        Self {
            path: directory.subdirectory("service-workers-v1.sqlite"),
            connection: None,
        }
    }

    fn database(&mut self, create: bool) -> Result<Option<&mut Connection>, String> {
        if self.connection.is_none() {
            if !create && !self.path.try_exists().map_err(db_error)? {
                return Ok(None);
            }
            let connection = Connection::open(&self.path).map_err(db_error)?;
            connection
                .execute_batch(
                    "PRAGMA trusted_schema=OFF;
                PRAGMA secure_delete=ON;
                CREATE TABLE IF NOT EXISTS registrations (
                    origin TEXT NOT NULL, top_site TEXT NOT NULL, cross_site INTEGER NOT NULL,
                    scope TEXT NOT NULL, record BLOB NOT NULL,
                    PRIMARY KEY(origin, top_site, cross_site, scope)
                ) WITHOUT ROWID;",
                )
                .map_err(db_error)?;
            self.connection = Some(connection);
        }
        Ok(self.connection.as_mut())
    }
}

fn db_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn owner(partition: &NetworkClientContext) -> Result<(String, String), String> {
    let Site::Tuple { scheme, host } = &partition.top_level_site else {
        return Err("Opaque registration partition".into());
    };
    if !partition.origin.is_tuple() {
        return Err("Opaque registration origin".into());
    }
    Ok((
        partition.origin.ascii_serialization().into_owned(),
        format!("{scheme}://{host}"),
    ))
}

fn site_name(origin: &str) -> Option<String> {
    let url = ServoUrl::parse(origin).ok()?;
    (url.origin().ascii_serialization() == origin)
        .then(|| registered_domain_name(&url))?
        .map(|host| host.to_string())
}

const MAX_PARTITION_BYTES: i64 = 64 * 1024 * 1024;
const MAX_PROFILE_BYTES: i64 = 256 * 1024 * 1024;

fn check_write_deadline(deadline: CrossProcessInstant) -> Result<(), String> {
    if CrossProcessInstant::now() >= deadline {
        return Err("Registration write timed out".into());
    }
    Ok(())
}

impl WorkerRegistrationStore for RegistrationStore {
    fn load(&mut self, partition: &NetworkClientContext) -> Result<Vec<InstalledWorker>, String> {
        let (origin, site) = owner(partition)?;
        let Some(db) = self.database(false)? else {
            return Ok(Vec::new());
        };
        let mut stmt = db.prepare("SELECT scope,record FROM registrations
            WHERE origin=?1 AND top_site=?2 AND cross_site=?3 AND length(record)<=?4 ORDER BY scope LIMIT 257").map_err(db_error)?;
        let mut rows = stmt
            .query(params![
                origin,
                site,
                partition.cross_site,
                InstalledWorker::MAX_SIZE + 65536
            ])
            .map_err(db_error)?;
        let mut result = Vec::new();
        let mut size = 0;
        while let Some(row) = rows.next().map_err(db_error)? {
            let bytes = row
                .get_ref(1)
                .map_err(db_error)?
                .as_blob()
                .map_err(db_error)?;
            size += bytes.len();
            if size > MAX_PARTITION_BYTES as usize || result.len() >= 256 {
                return Err("Oversized registration partition".into());
            }
            let scope: String = row.get(0).map_err(db_error)?;
            let Ok(worker) = postcard::from_bytes::<InstalledWorker>(bytes) else {
                continue;
            };
            if worker.scope.as_str() == scope && worker.valid_for(&partition.origin) {
                result.push(worker);
            }
        }
        Ok(result)
    }

    fn save(
        &mut self,
        partition: &NetworkClientContext,
        worker: &InstalledWorker,
        deadline: CrossProcessInstant,
    ) -> Result<(), String> {
        check_write_deadline(deadline)?;
        let (origin, site) = owner(partition)?;
        if !worker.valid_for(&partition.origin) {
            return Err("Invalid installed worker".into());
        }
        let record = postcard::to_stdvec(worker).map_err(db_error)?;
        if record.len() > InstalledWorker::MAX_SIZE + 65536 {
            return Err("Registration exceeds quota".into());
        }
        let db = self.database(true)?.expect("open database");
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Exclusive)
            .map_err(db_error)?;
        check_write_deadline(deadline)?;
        tx.execute(
            "INSERT OR REPLACE INTO registrations VALUES (?1,?2,?3,?4,?5)",
            params![
                origin,
                site,
                partition.cross_site,
                worker.scope.as_str(),
                record
            ],
        )
        .map_err(db_error)?;
        let (count, size): (i64,i64) = tx.query_row("SELECT COUNT(*),SUM(length(record)) FROM registrations WHERE origin=?1 AND top_site=?2 AND cross_site=?3",
            params![origin,site,partition.cross_site], |row| Ok((row.get(0)?,row.get(1)?))).map_err(db_error)?;
        let total: i64 = tx
            .query_row("SELECT SUM(length(record)) FROM registrations", [], |row| {
                row.get(0)
            })
            .map_err(db_error)?;
        if count > 256 || size > MAX_PARTITION_BYTES || total > MAX_PROFILE_BYTES {
            return Err("Registration exceeds quota".into());
        }
        check_write_deadline(deadline)?;
        tx.commit().map_err(db_error)
    }

    fn remove(
        &mut self,
        partition: &NetworkClientContext,
        scope: &ServoUrl,
        deadline: CrossProcessInstant,
    ) -> Result<(), String> {
        check_write_deadline(deadline)?;
        let (origin, site) = owner(partition)?;
        if scope.origin() != partition.origin {
            return Err("Foreign registration scope".into());
        }
        if let Some(db) = self.database(false)? {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Exclusive)
                .map_err(db_error)?;
            check_write_deadline(deadline)?;
            tx.execute("DELETE FROM registrations WHERE origin=?1 AND top_site=?2 AND cross_site=?3 AND scope=?4",
                params![origin,site,partition.cross_site,scope.as_str()]).map_err(db_error)?;
            check_write_deadline(deadline)?;
            tx.commit().map_err(db_error)?;
        }
        Ok(())
    }

    fn sites(&mut self) -> Result<Vec<String>, String> {
        let Some(db) = self.database(false)? else {
            return Ok(vec![]);
        };
        let mut stmt = db
            .prepare("SELECT origin FROM registrations UNION SELECT top_site FROM registrations")
            .map_err(db_error)?;
        let mut names = BTreeSet::new();
        for origin in stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(db_error)?
        {
            if let Some(name) = site_name(&origin.map_err(db_error)?) {
                names.insert(name);
            }
        }
        Ok(names.into_iter().collect())
    }

    fn clear_sites(&mut self, sites: &[String]) -> Result<(), String> {
        let Some(db) = self.database(false)? else {
            return Ok(());
        };
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let keys = {
            let mut stmt = tx
                .prepare(
                    "SELECT origin FROM registrations UNION SELECT top_site FROM registrations",
                )
                .map_err(db_error)?;
            stmt.query_map([], |row| row.get::<_, String>(0))
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?
        };
        for key in keys {
            if site_name(&key).is_some_and(|name| sites.contains(&name)) {
                tx.execute(
                    "DELETE FROM registrations WHERE origin=?1 OR top_site=?1",
                    [key],
                )
                .map_err(db_error)?;
            }
        }
        tx.commit().map_err(db_error)
    }
}

#[cfg(test)]
mod tests {
    use servo_default_resources as _;
    use storage_traits::service_worker::{WorkerUpdateCache, registration_write_deadline};

    use super::*;

    #[test]
    fn registrations_survive_reopen_and_clear_by_either_site() {
        let temp = tempfile::tempdir().unwrap();
        let directory = crate::DataDirectory::from_path(temp.path().into());
        let key = |site: &str| NetworkClientContext {
            origin: ServoUrl::parse("https://widgets.example/")
                .unwrap()
                .origin(),
            top_level_site: Site::from_origin(&ServoUrl::parse(site).unwrap().origin()),
            cross_site: true,
        };
        let a = key("https://first.test");
        let b = key("https://second.test");
        let worker = |bytes: &[u8]| InstalledWorker {
            scope: ServoUrl::parse("https://widgets.example/app/").unwrap(),
            script_url: ServoUrl::parse("https://widgets.example/sw.js").unwrap(),
            imports: vec![],
            headers: vec![],
            update_via_cache: WorkerUpdateCache::None,
            bytes: bytes.to_vec(),
        };
        let mut store = RegistrationStore::new(&directory);
        assert!(store.load(&a).unwrap().is_empty());
        assert!(!store.path.exists());
        store
            .save(&a, &worker(b"first"), registration_write_deadline())
            .unwrap();
        store
            .save(&b, &worker(b"second"), registration_write_deadline())
            .unwrap();
        let mut foreign = worker(b"foreign");
        foreign.scope = ServoUrl::parse("https://second.test/").unwrap();
        assert!(
            store
                .save(&a, &foreign, registration_write_deadline())
                .is_err()
        );
        let expired = CrossProcessInstant::epoch();
        assert!(store.save(&a, &worker(b"late"), expired).is_err());
        assert!(store.remove(&a, &worker(b"first").scope, expired).is_err());
        // Hold the database lock past the deadline after the writer actually tries to enter SQLite.
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        static WAITING: AtomicBool = AtomicBool::new(false);
        store
            .connection
            .as_mut()
            .unwrap()
            .busy_handler(Some(|_| {
                WAITING.store(true, Ordering::Release);
                std::thread::sleep(Duration::from_millis(2));
                true
            }))
            .unwrap();
        let mut lock = Connection::open(&store.path).unwrap();
        for remove in [false, true] {
            let held = lock
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            WAITING.store(false, Ordering::Release);
            std::thread::scope(|threads| {
                let (started, start) = std::sync::mpsc::channel();
                let store = &mut store;
                let partition = &a;
                let w = worker(b"late");
                let attempt = threads.spawn(move || {
                    let deadline =
                        CrossProcessInstant::now() + Duration::from_millis(500).try_into().unwrap();
                    started.send(deadline).unwrap();
                    if remove {
                        store.remove(partition, &w.scope, deadline)
                    } else {
                        store.save(partition, &w, deadline)
                    }
                });
                let deadline = start.recv_timeout(Duration::from_secs(5)).unwrap();
                while CrossProcessInstant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
                drop(held);
                assert!(attempt.join().unwrap().is_err());
                assert!(WAITING.load(Ordering::Acquire));
            });
        }
        drop(store);
        let mut store = RegistrationStore::new(&directory);
        assert_eq!(store.load(&a).unwrap()[0].bytes, b"first");
        assert_eq!(store.load(&b).unwrap()[0].bytes, b"second");
        store.clear_sites(&["first.test".into()]).unwrap();
        assert!(store.load(&a).unwrap().is_empty());
        assert_eq!(store.sites().unwrap(), ["second.test", "widgets.example"]);
        store.clear_sites(&["widgets.example".into()]).unwrap();
        assert!(store.load(&b).unwrap().is_empty());
        assert!(store.sites().unwrap().is_empty());
    }
}
