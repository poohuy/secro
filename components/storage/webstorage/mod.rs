/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod engines;

use std::borrow::ToOwned;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::hash_map::Entry;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use log::warn;
use malloc_size_of::{MallocConditionalSizeOf, MallocSizeOf, MallocSizeOfOps};
use malloc_size_of_derive::MallocSizeOf;
use net_traits::pub_domains::{Site, registered_domain_name};
use profile_traits::mem::{
    ProcessReports, ProfilerChan as MemProfilerChan, Report, ReportKind, perform_memory_report,
};
use profile_traits::path;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
use servo_base::id::WebViewId;
use servo_base::threadpool::ThreadPool;
use servo_base::{read_bounded_json, try_write_bounded_json_to_file};
use servo_url::ServoUrl;
use storage_traits::webstorage_thread::{
    OriginDescriptor, WebStorageArea, WebStorageOperation, WebStorageThreadMsg, WebStorageType,
};
use uuid::Uuid;

use crate::webstorage::engines::WebStorageEngine;
use crate::webstorage::engines::sqlite::SqliteEngine;

const QUOTA_SIZE_LIMIT: usize = 5 * 1024 * 1024;

pub trait WebStorageThreadFactory {
    fn new(
        storage_directory: Option<PathBuf>,
        mem_profiler_chan: MemProfilerChan,
        reporter_name: String,
    ) -> Self;
}

impl WebStorageThreadFactory for GenericSender<WebStorageThreadMsg> {
    fn new(
        storage_directory: Option<PathBuf>,
        mem_profiler_chan: MemProfilerChan,
        reporter_name: String,
    ) -> GenericSender<WebStorageThreadMsg> {
        let (chan, port) = generic_channel::channel().unwrap();
        let chan2 = chan.clone();
        thread::Builder::new()
            .name("WebStorageManager".to_owned())
            .spawn(move || {
                mem_profiler_chan.run_with_memory_reporting(
                    || WebStorageManager::new(port, storage_directory).start(),
                    reporter_name,
                    chan2,
                    WebStorageThreadMsg::CollectMemoryReport,
                );
            })
            .expect("Thread spawning failed");
        chan
    }
}

#[derive(Default, Deserialize, MallocSizeOf, Serialize)]
pub struct StorageOrigins {
    // Keep the original first-party index readable by existing profiles.
    origin_descriptors: FxHashMap<String, OriginDescriptor>,
    #[serde(default, skip_serializing_if = "FxHashSet::is_empty")]
    partitions: FxHashSet<(String, String)>,
    #[serde(skip)]
    transient: FxHashSet<WebStorageArea>,
}

fn site_name(site: &Site) -> Option<String> {
    match site {
        Site::Tuple { scheme, host } => Some(format!("{scheme}://{host}")),
        Site::Opaque(_) => None,
    }
}

fn matches_site(origin: &str, sites: &[String]) -> bool {
    ServoUrl::parse(origin)
        .ok()
        .and_then(|url| registered_domain_name(&url))
        .is_some_and(|domain| sites.contains(&domain.to_string()))
}

// Listing and clearing must agree about which entries in a restored index identify an area.
fn indexed_descriptor(key: &str, descriptor: &OriginDescriptor) -> Option<ServoUrl> {
    if descriptor.name != key {
        return None;
    }
    let url = ServoUrl::parse(key).ok()?;
    (url.origin().ascii_serialization() == key).then_some(url)
}

fn indexed_partition(site: &str, origin: &str) -> Option<WebStorageArea> {
    let owner = Site::from_origin(&ServoUrl::parse(site).ok()?.origin());
    let parsed = ServoUrl::parse(origin).ok()?.origin();
    if site_name(&owner).as_deref() != Some(site) || parsed.ascii_serialization() != origin {
        return None;
    }
    Some(WebStorageArea {
        origin: parsed,
        top_level_site: Some(owner),
    })
}

impl StorageOrigins {
    fn ensure_origin_descriptor(&mut self, area: &WebStorageArea) -> bool {
        let origin = &area.origin;
        if let Some(site) = &area.top_level_site {
            if let Some(owner) = site_name(site) {
                return self
                    .partitions
                    .insert((owner, origin.ascii_serialization().into_owned()));
            }
            self.transient.insert(area.clone());
            return false;
        }
        let origin = origin.ascii_serialization().into_owned();
        match self.origin_descriptors.entry(origin.clone()) {
            Entry::Occupied(_) => false,
            Entry::Vacant(entry) => {
                entry.insert(OriginDescriptor::new(origin));
                true
            },
        }
    }

    fn forget_descriptor(&mut self, area: &WebStorageArea) {
        let origin = area.origin.ascii_serialization();
        match &area.top_level_site {
            None => {
                self.origin_descriptors.remove(origin.as_ref());
            },
            Some(site) => {
                if let Some(owner) = site_name(site) {
                    self.partitions.remove(&(owner, origin.into_owned()));
                } else {
                    self.transient.remove(area);
                }
            },
        }
    }

    fn origin_descriptors(&self) -> Vec<OriginDescriptor> {
        let mut names: FxHashSet<_> = self
            .origin_descriptors
            .iter()
            .filter(|(key, descriptor)| indexed_descriptor(key, descriptor).is_some())
            .map(|(key, _)| key.clone())
            .collect();
        for (site, origin) in &self.partitions {
            if indexed_partition(site, origin).is_some() {
                names.insert(site.clone());
                names.insert(origin.clone());
            }
        }
        names.extend(
            self.transient
                .iter()
                .map(|area| area.origin.ascii_serialization().into_owned()),
        );
        names.into_iter().map(OriginDescriptor::new).collect()
    }

    fn take_origins_for_sites(&mut self, sites: &[String]) -> Vec<WebStorageArea> {
        let mut result = Vec::new();

        self.origin_descriptors.retain(|stored_name, descriptor| {
            // Profiles may contain interrupted or manually restored metadata. A malformed
            // descriptor must never select another origin or stop the cleanup thread.
            let Some(url) = indexed_descriptor(stored_name, descriptor) else {
                return true;
            };
            let Some(domain) = registered_domain_name(&url) else {
                return true;
            };
            let domain = domain.to_string();

            if sites.contains(&domain) {
                result.push(url.origin().into());
                false
            } else {
                true
            }
        });

        self.partitions.retain(|(site, origin)| {
            if !matches_site(site, sites) && !matches_site(origin, sites) {
                return true;
            }
            let Some(area) = indexed_partition(site, origin) else {
                return true;
            };
            result.push(area);
            false
        });
        self.transient.retain(|area| {
            if matches_site(&area.origin.ascii_serialization(), sites) {
                result.push(area.clone());
                false
            } else {
                true
            }
        });
        result
    }
}

#[derive(Default, MallocSizeOf)]
pub struct OriginEntry {
    tree: BTreeMap<String, String>,
    size: usize,
    /// Cached sorted key sequence used by indexed `key(i)` lookups. It is
    /// interior-mutable so read-only lookups can populate it without forcing
    /// the shared session entry to clone itself.
    #[ignore_malloc_size_of = "Cache of keys already stored in the tree"]
    keys_cache: RefCell<Option<Vec<String>>>,
}

impl Clone for OriginEntry {
    fn clone(&self) -> Self {
        Self {
            tree: self.tree.clone(),
            size: self.size,
            // The cache is derived from `tree`; rebuilding it lazily is
            // cheaper than cloning it on copy-on-write paths.
            keys_cache: RefCell::new(None),
        }
    }
}

impl OriginEntry {
    pub fn inner(&self) -> &BTreeMap<String, String> {
        &self.tree
    }

    pub fn insert(&mut self, key: String, value: String) -> Option<String> {
        let key_len = key.len();
        let value_len = value.len();
        let old_value = self.tree.insert(key, value);
        if old_value.is_none() {
            *self.keys_cache.borrow_mut() = None;
        }
        let size_change = match &old_value {
            Some(old) => value_len as isize - old.len() as isize,
            None => (key_len + value_len) as isize,
        };
        self.size = (self.size as isize + size_change) as usize;
        old_value
    }

    pub fn remove(&mut self, key: &str) -> Option<String> {
        let old_value = self.tree.remove(key);
        if let Some(old) = &old_value {
            *self.keys_cache.borrow_mut() = None;
            self.size -= key.len() + old.len();
        }
        old_value
    }

    pub fn clear(&mut self) {
        self.tree.clear();
        *self.keys_cache.borrow_mut() = None;
        self.size = 0;
    }

    pub fn key_at(&self, index: usize) -> Option<String> {
        let mut cache = self.keys_cache.borrow_mut();
        if cache.is_none() {
            *cache = Some(self.tree.keys().cloned().collect());
        }
        cache.as_ref()?.get(index).cloned()
    }

    pub fn keys_snapshot(&self) -> Vec<String> {
        let mut cache = self.keys_cache.borrow_mut();
        if cache.is_none() {
            *cache = Some(self.tree.keys().cloned().collect());
        }
        cache.as_ref().cloned().unwrap_or_default()
    }

    pub fn size(&self) -> usize {
        self.size
    }
}

struct WebStorageEnvironment<E: WebStorageEngine> {
    engine: E,
    data: OriginEntry,
}

/// Copy-on-write storage for one origin's session entries. Cloning a derived
/// view shares the allocation until that area is mutated.
#[derive(Clone, Default)]
struct SharedOriginEntry(Arc<OriginEntry>);

impl SharedOriginEntry {
    fn make_mut(&mut self) -> &mut OriginEntry {
        Arc::make_mut(&mut self.0)
    }
}

impl MallocSizeOf for SharedOriginEntry {
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        self.0.conditional_size_of(ops)
    }
}

impl<E: WebStorageEngine> MallocSizeOf for WebStorageEnvironment<E> {
    fn size_of(&self, ops: &mut malloc_size_of::MallocSizeOfOps) -> usize {
        self.data.size_of(ops)
    }
}

struct WebStorageManager {
    port: GenericReceiver<WebStorageThreadMsg>,
    session_storage_origins: StorageOrigins,
    local_storage_origins: StorageOrigins,
    local_index_loaded: bool,
    session_data: FxHashMap<WebViewId, FxHashMap<WebStorageArea, SharedOriginEntry>>,
    storage_directory: Option<PathBuf>,
    thread_pool: Arc<ThreadPool>,
    environments: FxHashMap<WebStorageArea, WebStorageEnvironment<SqliteEngine>>,
}

impl WebStorageManager {
    fn new(
        port: GenericReceiver<WebStorageThreadMsg>,
        storage_directory: Option<PathBuf>,
    ) -> WebStorageManager {
        WebStorageManager {
            port,
            session_storage_origins: StorageOrigins::default(),
            local_storage_origins: StorageOrigins::default(),
            local_index_loaded: storage_directory.is_none(),
            session_data: FxHashMap::default(),
            storage_directory,
            thread_pool: ThreadPool::global(),
            environments: FxHashMap::default(),
        }
    }
}

impl WebStorageManager {
    fn start(&mut self) {
        loop {
            match self.port.recv().unwrap() {
                WebStorageThreadMsg::Access(storage, view, area, operation) => match operation {
                    WebStorageOperation::Length(sender) => self.length(sender, storage, view, area),
                    WebStorageOperation::Key(sender, index) => {
                        self.key(sender, storage, view, area, index)
                    },
                    WebStorageOperation::Keys(sender) => self.keys(sender, storage, view, area),
                    WebStorageOperation::SetItem(sender, name, value) => {
                        self.set_item(sender, storage, view, area, name, value)
                    },
                    WebStorageOperation::GetItem(sender, name) => {
                        self.request_item(sender, storage, view, area, name)
                    },
                    WebStorageOperation::RemoveItem(sender, name) => {
                        self.remove_item(sender, storage, view, area, name)
                    },
                    WebStorageOperation::Clear(sender) => self.clear(sender, storage, view, area),
                },
                WebStorageThreadMsg::Clone { src, dest } => self.clone(src, dest),
                WebStorageThreadMsg::ListOrigins(sender, storage_type) => {
                    let _ = sender.send(self.origin_descriptors(storage_type));
                },
                WebStorageThreadMsg::ClearDataForSites(sender, storage_type, sites) => {
                    let _ = sender.send(self.clear_data_for_sites(storage_type, &sites));
                },
                WebStorageThreadMsg::CollectMemoryReport(sender) => {
                    let reports = self.collect_memory_reports();
                    sender.send(ProcessReports::new(reports));
                },
                WebStorageThreadMsg::Exit(sender) => {
                    self.environments.clear();
                    let _ = sender.send(());
                    break;
                },
            }
        }
    }

    fn collect_memory_reports(&self) -> Vec<Report> {
        let mut reports = vec![];
        perform_memory_report(|ops| {
            reports.push(Report {
                path: path!["storage", "local"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: self.environments.size_of(ops) + self.local_storage_origins.size_of(ops),
            });

            reports.push(Report {
                path: path!["storage", "session"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: self.session_data.size_of(ops) + self.session_storage_origins.size_of(ops),
            });
        });
        reports
    }

    const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;

    fn ensure_local_index(&mut self) -> Result<(), net_traits::SiteDataError> {
        if self.local_index_loaded {
            return Ok(());
        }
        if let Some(directory) = &self.storage_directory {
            match std::fs::File::open(directory.join("localstorage.json"))
                .and_then(|file| read_bounded_json(file, Self::MAX_INDEX_BYTES))
            {
                Ok(origins) => self.local_storage_origins = origins,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
                Err(_) => return Err(net_traits::SiteDataError::Storage),
            }
        }
        self.local_index_loaded = true;
        Ok(())
    }

    fn save_local_storage_origins(&self) -> std::io::Result<()> {
        if let Some(directory) = &self.storage_directory {
            try_write_bounded_json_to_file(
                &self.local_storage_origins,
                directory,
                "localstorage.json",
                Self::MAX_INDEX_BYTES,
            )?;
        }
        Ok(())
    }

    fn get_origin_location(&self, area: &WebStorageArea) -> Option<PathBuf> {
        const NAMESPACE: Uuid = Uuid::from_bytes([
            0x37, 0x9e, 0x56, 0xb0, 0x1a, 0x76, 0x44, 0xc5, 0xa4, 0xdb, 0xe2, 0x18, 0xc5, 0xc8,
            0xa3, 0x5d,
        ]);
        let root = self.storage_directory.as_ref()?.join("webstorage");
        let origin = area.origin.ascii_serialization();
        if let Some(site) = &area.top_level_site {
            // Opaque top-level sites have no persistent identifier.
            let owner = site_name(site)?;
            let key = format!("{owner}\0{origin}");
            let id = Uuid::new_v5(&NAMESPACE, key.as_bytes());
            Some(root.join("partitioned").join(id.to_string()))
        } else {
            let id = Uuid::new_v5(&NAMESPACE, origin.as_bytes());
            Some(root.join(id.to_string()))
        }
    }

    /// Return the cached data together with the database that must commit before
    /// a local change becomes visible. Reads of unused areas do not create a file.
    fn entry(
        &mut self,
        storage: WebStorageType,
        view: WebViewId,
        area: &WebStorageArea,
        create: bool,
    ) -> Option<(&mut OriginEntry, Option<&mut SqliteEngine>)> {
        if storage == WebStorageType::Session {
            if create {
                self.session_storage_origins.ensure_origin_descriptor(area);
                let entry = self
                    .session_data
                    .entry(view)
                    .or_default()
                    .entry(area.clone())
                    .or_default();
                return Some((entry.make_mut(), None));
            }
            let entry = self.session_data.get_mut(&view)?.get_mut(area)?;
            return Some((entry.make_mut(), None));
        }

        self.ensure_local_index().ok()?;
        if !self.environments.contains_key(area) {
            let location = self.get_origin_location(area);
            if !create &&
                !location
                    .as_ref()
                    .is_some_and(|p| p.join("webstorage.sqlite").is_file())
            {
                return None;
            }
            // Publish the area in the cleanup index before creating its database.
            let added_to_index = self.local_storage_origins.ensure_origin_descriptor(area);
            if added_to_index && let Err(error) = self.save_local_storage_origins() {
                self.local_storage_origins.forget_descriptor(area);
                warn!("Could not index local storage: {:?}", error.kind());
                return None;
            }
            let environment =
                SqliteEngine::new(&location, self.thread_pool.clone()).and_then(|engine| {
                    Ok(WebStorageEnvironment {
                        data: engine.load()?,
                        engine,
                    })
                });
            match environment {
                Ok(env) => {
                    self.environments.insert(area.clone(), env);
                },
                Err(error) => {
                    warn!("Could not open local storage: {error}");
                    if added_to_index {
                        // Do not leave a phantom origin in the cleanup index if
                        // its database could not be created.
                        self.local_storage_origins.forget_descriptor(area);
                        if let Err(save_error) = self.save_local_storage_origins() {
                            warn!(
                                "Could not update local storage index: {:?}",
                                save_error.kind()
                            );
                        }
                    }
                    return None;
                },
            }
        }
        let env = self.environments.get_mut(area)?;
        Some((&mut env.data, Some(&mut env.engine)))
    }

    /// Read-only lookup that never forces a shared session entry to clone.
    fn read_entry(
        &mut self,
        storage: WebStorageType,
        view: WebViewId,
        area: &WebStorageArea,
    ) -> Option<&OriginEntry> {
        if storage == WebStorageType::Session {
            return self
                .session_data
                .get(&view)
                .and_then(|entries| entries.get(area))
                .map(|entry| &*entry.0);
        }
        let (entry, _) = self.entry(storage, view, area, false)?;
        Some(entry)
    }

    fn length(
        &mut self,
        sender: GenericSender<usize>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: WebStorageArea,
    ) {
        let data = self.read_entry(storage_type, webview_id, &origin);
        let _ = sender.send(data.map_or(0, |entry| entry.inner().len()));
    }

    fn key(
        &mut self,
        sender: GenericSender<Option<String>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: WebStorageArea,
        index: u32,
    ) {
        let key = self
            .read_entry(storage_type, webview_id, &origin)
            .and_then(|entry| entry.key_at(index as usize));
        let _ = sender.send(key);
    }

    fn keys(
        &mut self,
        sender: GenericSender<Vec<String>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: WebStorageArea,
    ) {
        let data = self.read_entry(storage_type, webview_id, &origin);
        let keys = data.map_or(vec![], |entry| entry.keys_snapshot());

        let _ = sender.send(keys);
    }

    /// Sends Ok(changed, Some(old_value)) in case there was a previous
    /// value with the same key name but with different value name
    /// otherwise sends Err(()) to indicate that the operation would result in
    /// exceeding the quota limit
    fn set_item(
        &mut self,
        sender: GenericSender<Result<(bool, Option<String>), ()>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: WebStorageArea,
        name: String,
        value: String,
    ) {
        if name.len().saturating_add(value.len()) > QUOTA_SIZE_LIMIT {
            let _ = sender.send(Err(()));
            return;
        }
        let Some((entry, db)) = self.entry(storage_type, webview_id, &origin, true) else {
            let _ = sender.send(Err(()));
            return;
        };
        let total_size = entry.size();

        let mut new_total_size = total_size + value.len();
        if let Some(old_value) = entry.inner().get(&name) {
            if old_value == &value {
                let _ = sender.send(Ok((false, None)));
                return;
            }
            new_total_size -= old_value.len();
        } else {
            new_total_size += name.len();
        }

        let message = if new_total_size > QUOTA_SIZE_LIMIT ||
            db.is_some_and(|db| db.set(&name, &value).is_err())
        {
            Err(())
        } else {
            Ok((true, entry.insert(name, value)))
        };
        let _ = sender.send(message);
    }

    fn request_item(
        &mut self,
        sender: GenericSender<Option<String>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: WebStorageArea,
        name: String,
    ) {
        let data = self.read_entry(storage_type, webview_id, &origin);
        let _ = sender.send(data.and_then(|entry| entry.inner().get(&name)).cloned());
    }

    /// Sends Some(old_value) in case there was a previous value with the key name, otherwise sends None
    fn remove_item(
        &mut self,
        sender: GenericSender<Option<String>>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: WebStorageArea,
        name: String,
    ) {
        let old = self
            .entry(storage_type, webview_id, &origin, false)
            .and_then(|(entry, db)| {
                if db.is_some_and(|db| db.delete(&name).is_err()) {
                    return None;
                }
                entry.remove(&name)
            });
        let _ = sender.send(old);
    }

    fn clear(
        &mut self,
        sender: GenericSender<bool>,
        storage_type: WebStorageType,
        webview_id: WebViewId,
        origin: WebStorageArea,
    ) {
        let changed = self
            .entry(storage_type, webview_id, &origin, false)
            .is_some_and(|(entry, db)| {
                if entry.inner().is_empty() || db.is_some_and(|db| db.clear().is_err()) {
                    return false;
                }
                entry.clear();
                true
            });
        let _ = sender.send(changed);
    }

    fn clone(&mut self, src_webview_id: WebViewId, dest_webview_id: WebViewId) {
        let Some(src_origin_entries) = self.session_data.get(&src_webview_id) else {
            return;
        };

        // Entries are shared per origin and copied only when one of the views
        // mutates its area, so opening a derived view copies no stored values.
        let dest_origin_entries = src_origin_entries.clone();
        self.session_data
            .insert(dest_webview_id, dest_origin_entries);
    }

    fn origin_descriptors(
        &mut self,
        storage_type: WebStorageType,
    ) -> Result<Vec<OriginDescriptor>, net_traits::SiteDataError> {
        Ok(match storage_type {
            WebStorageType::Session => self.session_storage_origins.origin_descriptors(),
            WebStorageType::Local => {
                self.ensure_local_index()?;
                self.local_storage_origins.origin_descriptors()
            },
        })
    }

    fn clear_data_for_sites(
        &mut self,
        storage_type: WebStorageType,
        sites: &[String],
    ) -> Result<(), net_traits::SiteDataError> {
        let mut result = Ok(());
        match storage_type {
            WebStorageType::Session => {
                let origins = self.session_storage_origins.take_origins_for_sites(sites);

                self.session_data.retain(|_, origins_map| {
                    for origin in &origins {
                        origins_map.remove(origin);
                    }
                    !origins_map.is_empty()
                });
            },
            WebStorageType::Local => {
                self.ensure_local_index()?;
                let origins = self.local_storage_origins.take_origins_for_sites(sites);

                for origin in origins {
                    self.environments.remove(&origin);
                    if let Some(path) = self.get_origin_location(&origin) &&
                        let Err(error) = std::fs::remove_dir_all(path) &&
                        error.kind() != std::io::ErrorKind::NotFound
                    {
                        warn!("Failed to delete origin location: {:?}", error);
                        self.local_storage_origins.ensure_origin_descriptor(&origin);
                        result = Err(net_traits::SiteDataError::Storage);
                    }
                }
                if let Err(error) = self.save_local_storage_origins() {
                    result = Err(net_traits::SiteDataError::Storage);
                    warn!(
                        "Could not update the local storage cleanup index: {:?}",
                        error.kind()
                    );
                }
            },
        }
        result
    }
}
