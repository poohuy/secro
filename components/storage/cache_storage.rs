/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::{HashMap, VecDeque};
use std::fmt::Debug;
use std::thread;

use indexmap::IndexMap;
use log::error;
use net_traits::request::Request;
use net_traits::response::Response;
use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
use storage_traits::cache_storage::{
    CacheStorageError, CacheStorageThreadHandle, CacheStorageThreadMessage,
    CacheStorageThreadResponse, MAX_CACHE_NAME_BYTES, MAX_CACHE_NAMES, MAX_CACHE_NAMES_BYTES,
};
use storage_traits::client_storage::{
    ClientStorageThreadHandle, StorageIdentifier, StorageProxyMap,
};
use storage_traits::webstorage_thread::WebStorageArea;

trait CacheStorageEngine {
    type Error: Debug;

    fn restore_cache_names(
        &mut self,
        area: &WebStorageArea,
        client: &ClientStorageThreadHandle,
    ) -> Result<(), String>;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    fn has_cache(
        &self,
        origin: &WebStorageArea,
        cache_name: &str,
    ) -> Result<bool, CacheStorageError<Self::Error>>;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    fn open_cache(
        &mut self,
        origin: WebStorageArea,
        cache_name: String,
        proxy_map: &StorageProxyMap,
    ) -> Result<(), CacheStorageError<Self::Error>>;

    /// <https://w3c.github.io/ServiceWorker/#cache-keys>
    fn keys(
        &mut self,
        origin: WebStorageArea,
        cache_name: &str,
    ) -> Result<Vec<String>, CacheStorageError<Self::Error>>;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
    fn cache_names(&self, origin: &WebStorageArea) -> Vec<String>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
    fn delete_cache(
        &mut self,
        origin: WebStorageArea,
        cache_name: &str,
        proxy_map: &StorageProxyMap,
    ) -> Result<bool, CacheStorageError<Self::Error>>;
}

/// <https://w3c.github.io/ServiceWorker/#dfn-request-response-list>
pub struct RequestResponseList {
    /// A list of tuples consisting of a request (a request) and a response (a response)
    pub list: Vec<(Request, Response)>,
}

pub struct MemCacheStorageEngine {
    /// “A name to cache map is an ordered map”
    /// <https://w3c.github.io/ServiceWorker/#dfn-name-to-cache-map>
    caches_by_origin: HashMap<WebStorageArea, IndexMap<String, RequestResponseList>>,
    empty_areas: VecDeque<WebStorageArea>,
}

impl MemCacheStorageEngine {
    fn remember_empty(&mut self, area: WebStorageArea) {
        const MAX_EMPTY_AREAS: usize = 64;
        if self.empty_areas.len() == MAX_EMPTY_AREAS {
            self.empty_areas.pop_front();
        }
        self.empty_areas.push_back(area);
    }
}

impl CacheStorageEngine for MemCacheStorageEngine {
    type Error = ();

    fn restore_cache_names(
        &mut self,
        area: &WebStorageArea,
        client: &ClientStorageThreadHandle,
    ) -> Result<(), String> {
        if !self.caches_by_origin.contains_key(area) && !self.empty_areas.contains(area) {
            let bottle = client.local_bottle(StorageIdentifier::Caches, area)?;
            let caches: IndexMap<_, _> = bottle
                .databases()?
                .into_iter()
                .map(|(name, _)| (name, RequestResponseList { list: Vec::new() }))
                .collect();
            if caches.is_empty() {
                self.remember_empty(area.clone());
            } else {
                self.caches_by_origin.insert(area.clone(), caches);
            }
        }
        Ok(())
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    /// The parallel steps.
    fn has_cache(
        &self,
        origin: &WebStorageArea,
        cache_name: &str,
    ) -> Result<bool, CacheStorageError<Self::Error>> {
        // Step 2.1:For each key → value of the relevant name to cache map:
        // Step 2.1.1: If cacheName matches key, resolve promise with true and abort these steps.
        // Step 2.2: Resolve promise with false.
        // Note: promise resolved in the callback in CacheStorage.
        Ok(self
            .caches_by_origin
            .get(origin)
            .is_some_and(|caches| caches.contains_key(cache_name)))
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    /// The parallel steps.
    fn open_cache(
        &mut self,
        origin: WebStorageArea,
        cache_name: String,
        proxy_map: &StorageProxyMap,
    ) -> Result<(), CacheStorageError<Self::Error>> {
        // Step 2.1: For each key → value of the relevant name to cache map:
        // Step 2.1.1: If cacheName matches key, then:
        // Resolve promise with a new Cache object that represents value.
        // Note: promise resolved in script.
        if self.has_cache(&origin, &cache_name)? {
            // Step 2.1.2: Abort these steps.
            return Ok(());
        }

        // Step 2.2: Let cache be a new request response list.
        let cache = RequestResponseList { list: Vec::new() };

        // Step 2.3: Set the relevant name to cache map[cacheName] to cache.
        // If this cache write operation failed due to exceeding the granted quota limit,
        // reject promise with a QuotaExceededError and abort these steps.
        if cache_name.len() > MAX_CACHE_NAME_BYTES ||
            self.caches_by_origin.get(&origin).is_some_and(|caches| {
                caches.len() >= MAX_CACHE_NAMES ||
                    caches.keys().map(String::len).sum::<usize>() + cache_name.len() >
                        MAX_CACHE_NAMES_BYTES
            })
        {
            return Err(CacheStorageError::QuotaExceeded);
        }
        let Ok(response) = proxy_map
            .handle
            .create_database(proxy_map.bottle_id, cache_name.clone())
            .recv()
        else {
            return Err(CacheStorageError::Internal(()));
        };
        if response.is_err() {
            return Err(CacheStorageError::Internal(()));
        }
        self.empty_areas.retain(|area| *area != origin);
        self.caches_by_origin
            .entry(origin)
            .or_default()
            .insert(cache_name, cache);

        // Step 2.4: Resolve promise with a new Cache object that represents cache.
        // Note: promise resolved in script.
        Ok(())
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-keys>
    /// The parallel steps.
    fn keys(
        &mut self,
        origin: WebStorageArea,
        cache_name: &str,
    ) -> Result<Vec<String>, CacheStorageError<Self::Error>> {
        // Step 5.1: Let requests be an empty list.
        let mut requests: Vec<String> = Vec::new();

        // Step 5.2: If the optional argument request is omitted, then:
        // Step 5.2.1: For each requestResponse of the relevant request response list:
        let Some(relevant_cache) = self
            .caches_by_origin
            .get(&origin)
            .and_then(|caches| caches.get(cache_name))
        else {
            return Err(CacheStorageError::Internal(()));
        };
        // Step 5.2.2: Add requestResponse’s request to requests.
        for (request, _response) in &relevant_cache.list {
            requests.push(request.url().to_string());
        }

        // Step 5.3: Else:
        // Note: implementing this steps depends on Query Cache; todo.

        Ok(requests)
    }

    fn cache_names(&self, origin: &WebStorageArea) -> Vec<String> {
        // Step 2.1: Let cacheKeys be the result of getting the keys of the relevant name to cache map.
        // Note: The items in the result ordered set are in the order that their corresponding entry
        // was added to the name to cache map.
        self.caches_by_origin
            .get(origin)
            .map(|caches| caches.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
    /// The "running the algorithm specified in has" part, and the parallel steps.
    fn delete_cache(
        &mut self,
        origin: WebStorageArea,
        cache_name: &str,
        proxy: &StorageProxyMap,
    ) -> Result<bool, CacheStorageError<Self::Error>> {
        // Step 1: Let promise be the result of running the algorithm specified in has(cacheName) method with cacheName.
        // Step 2: Return the result of reacting to promise with a fulfillment handler that,
        // when called with argument cacheExists,
        // performs the following substeps:
        // Note: skipping th promise here.

        // Step 2.1: If cacheExists is false, then:
        // Step 2.1.1: Return false.
        let Some(caches) = self.caches_by_origin.get_mut(&origin) else {
            return Ok(false);
        };

        // Step 2.3: Run the following substeps in parallel:
        // Step 2.3.1: Remove the relevant name to cache map[cacheName].
        if !caches.contains_key(cache_name) {
            return Ok(false);
        }
        proxy
            .handle
            .delete_database(proxy.bottle_id, cache_name.to_owned())
            .recv()
            .map_err(|_| CacheStorageError::Internal(()))?
            .map_err(|_| CacheStorageError::Internal(()))?;
        caches.shift_remove(cache_name);
        if caches.is_empty() {
            self.caches_by_origin.remove(&origin);
            self.remember_empty(origin);
        }
        Ok(true)
    }
}

pub trait CacheStorageThreadFactory {
    fn new(client: ClientStorageThreadHandle) -> Self;
}

impl CacheStorageThreadFactory for CacheStorageThreadHandle {
    // Current memory-only implementation needs no tempdir or config dir.
    fn new(client: ClientStorageThreadHandle) -> CacheStorageThreadHandle {
        let (generic_sender, generic_receiver) = generic_channel::channel().unwrap();
        let sender_clone = generic_sender.clone();
        thread::Builder::new()
            .name("CacheStorageThread".to_owned())
            .spawn(move || {
                let engine = MemCacheStorageEngine {
                    caches_by_origin: Default::default(),
                    empty_areas: Default::default(),
                };
                let mut cache_storage_thread =
                    CacheStorageThread::new(sender_clone, generic_receiver, engine, client);
                cache_storage_thread.start();
            })
            .expect("Thread spawning failed");

        CacheStorageThreadHandle::new(generic_sender)
    }
}

struct CacheStorageThread<E: CacheStorageEngine> {
    client: ClientStorageThreadHandle,
    receiver: GenericReceiver<CacheStorageThreadMessage<WebStorageArea>>,
    // Note: a sender to self might be required later for the storage engine.
    _sender: GenericSender<CacheStorageThreadMessage<WebStorageArea>>,
    engine: E,
}

impl<E> CacheStorageThread<E>
where
    E: CacheStorageEngine,
{
    pub fn new(
        _sender: GenericSender<CacheStorageThreadMessage<WebStorageArea>>,
        receiver: GenericReceiver<CacheStorageThreadMessage<WebStorageArea>>,
        engine: E,
        client: ClientStorageThreadHandle,
    ) -> CacheStorageThread<E> {
        CacheStorageThread {
            client,
            _sender,
            receiver,
            engine,
        }
    }

    pub fn start(&mut self) {
        while let Ok(message) = self.receiver.recv() {
            if let Some(area) = message.content_origin() &&
                self.engine.restore_cache_names(area, &self.client).is_err()
            {
                message.reject();
                continue;
            }
            match message {
                CacheStorageThreadMessage::HasCache {
                    cache_name,
                    callback,
                    origin,
                } => {
                    let result = self.engine.has_cache(&origin, &cache_name);
                    if callback
                        .send(CacheStorageThreadResponse::HasCacheResult(
                            result.map_err(|e| format!("{:?}", e)),
                        ))
                        .is_err()
                    {
                        error!("Failed to send response to script for HasCache message.");
                    }
                },
                CacheStorageThreadMessage::OpenCache {
                    cache_name,
                    callback,
                    origin,
                } => {
                    let result = self
                        .client
                        .local_bottle(StorageIdentifier::Caches, &origin)
                        .map_err(CacheStorageError::Internal)
                        .and_then(|proxy| {
                            self.engine
                                .open_cache(origin.clone(), cache_name.clone(), &proxy)
                                .map_err(|e| match e {
                                    CacheStorageError::QuotaExceeded => {
                                        CacheStorageError::QuotaExceeded
                                    },
                                    CacheStorageError::Internal(_) => CacheStorageError::Internal(
                                        "Cache creation failed".to_owned(),
                                    ),
                                })
                        });
                    if callback
                        .send(CacheStorageThreadResponse::OpenCacheResult { result, cache_name })
                        .is_err()
                    {
                        error!("Failed to send response to script for OpenCache message.");
                    }
                },
                CacheStorageThreadMessage::Keys {
                    cache_name,
                    callback,
                    origin,
                } => {
                    let result = self.engine.keys(origin.clone(), &cache_name);
                    if callback
                        .send(CacheStorageThreadResponse::KeysResult(
                            result.map_err(|e| format!("{:?}", e)),
                        ))
                        .is_err()
                    {
                        error!("Failed to send response to script for Keys message.");
                    }
                },
                CacheStorageThreadMessage::CacheNames { origin, callback } => {
                    let names = self.engine.cache_names(&origin);
                    if callback
                        .send(CacheStorageThreadResponse::CacheNames(Ok(names)))
                        .is_err()
                    {
                        error!("Failed to send response to script for CacheNames message.");
                    }
                },
                CacheStorageThreadMessage::DeleteCache {
                    cache_name,
                    callback,
                    origin,
                } => {
                    let result = self
                        .client
                        .local_bottle(StorageIdentifier::Caches, &origin)
                        .and_then(|proxy| {
                            self.engine
                                .delete_cache(origin.clone(), &cache_name, &proxy)
                                .map_err(|e| format!("{e:?}"))
                        });
                    if callback
                        .send(CacheStorageThreadResponse::DeleteCacheResult(result))
                        .is_err()
                    {
                        error!("Failed to send response to script for DeleteCache message.");
                    }
                },
                CacheStorageThreadMessage::Exit(sender) => {
                    let _ = sender.send(());
                    break;
                },
            }
        }
    }
}
