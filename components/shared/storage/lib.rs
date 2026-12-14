/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use malloc_size_of::malloc_size_of_is_0;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericCallback, GenericSend, GenericSender, SendResult};

use crate::cache_storage::CacheStorageThreadMessage;
use crate::client_storage::{ClientStorageThreadHandle, ClientStorageThreadMessage};
use crate::indexeddb::IndexedDBCommand;
use crate::webstorage_thread::{
    OriginDescriptor, WebStorageArea, WebStorageThreadMsg, WebStorageType,
};

pub mod cache_storage;
pub mod client_storage;
pub mod indexeddb;
pub mod service_worker;
pub mod webstorage_thread;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StorageThreads {
    client_storage_thread: GenericSender<ClientStorageThreadMessage>,
    idb_thread: GenericSender<IndexedDBCommand>,
    web_storage_thread: GenericSender<WebStorageThreadMsg>,
    cache_storage_thread: GenericSender<CacheStorageThreadMessage<WebStorageArea>>,
}

impl StorageThreads {
    pub fn new(
        client_storage_thread: GenericSender<ClientStorageThreadMessage>,
        idb_thread: GenericSender<IndexedDBCommand>,
        web_storage_thread: GenericSender<WebStorageThreadMsg>,
        cache_storage_thread: GenericSender<CacheStorageThreadMessage<WebStorageArea>>,
    ) -> StorageThreads {
        StorageThreads {
            client_storage_thread,
            idb_thread,
            web_storage_thread,
            cache_storage_thread,
        }
    }

    pub fn persisted(
        &self,
        origin: WebStorageArea,
        sender: GenericCallback<Result<bool, String>>,
    ) -> SendResult {
        self.client_storage_thread
            .send(ClientStorageThreadMessage::Persisted { origin, sender })
    }

    pub fn persist(
        &self,
        origin: WebStorageArea,
        permission_granted: bool,
        sender: GenericCallback<Result<bool, String>>,
    ) -> SendResult {
        self.client_storage_thread
            .send(ClientStorageThreadMessage::Persist {
                origin,
                permission_granted,
                sender,
            })
    }

    pub fn estimate(
        &self,
        origin: WebStorageArea,
        sender: GenericCallback<Result<(u64, u64), String>>,
    ) -> SendResult {
        self.client_storage_thread
            .send(ClientStorageThreadMessage::Estimate { origin, sender })
    }

    pub fn client_storage_handle(&self) -> ClientStorageThreadHandle {
        self.client_storage_thread.clone().into()
    }
}

impl StorageThreads {
    // TODO: Consider changing to `webstorage_sites`
    pub fn webstorage_origins(&self, storage_type: WebStorageType) -> Vec<OriginDescriptor> {
        self.try_webstorage_origins(storage_type)
            .unwrap_or_else(|error| {
                log::warn!("Could not list Web Storage origins: {error}");
                Vec::new()
            })
    }

    pub fn try_webstorage_origins(
        &self,
        storage_type: WebStorageType,
    ) -> Result<Vec<OriginDescriptor>, net_traits::SiteDataError> {
        let (sender, receiver) =
            generic_channel::channel().ok_or(net_traits::SiteDataError::Unavailable)?;
        self.web_storage_thread
            .send(WebStorageThreadMsg::ListOrigins(sender, storage_type))
            .map_err(|_| net_traits::SiteDataError::Unavailable)?;
        receiver.try_recv_timeout(std::time::Duration::from_secs(5))?
    }

    pub fn clear_webstorage_for_sites(
        &self,
        storage_type: WebStorageType,
        sites: &[&str],
    ) -> Result<(), net_traits::SiteDataError> {
        let sites = sites.iter().map(|site| site.to_string()).collect();
        let (sender, receiver) =
            generic_channel::channel().ok_or(net_traits::SiteDataError::Unavailable)?;
        self.web_storage_thread
            .send(WebStorageThreadMsg::ClearDataForSites(
                sender,
                storage_type,
                sites,
            ))
            .map_err(|_| net_traits::SiteDataError::Unavailable)?;
        receiver.try_recv_timeout(std::time::Duration::from_secs(5))?
    }
}

impl GenericSend<ClientStorageThreadMessage> for StorageThreads {
    fn send(&self, msg: ClientStorageThreadMessage) -> SendResult {
        self.client_storage_thread.send(msg)
    }

    fn sender(&self) -> GenericSender<ClientStorageThreadMessage> {
        self.client_storage_thread.clone()
    }
}

impl GenericSend<IndexedDBCommand> for StorageThreads {
    fn send(&self, msg: IndexedDBCommand) -> SendResult {
        self.idb_thread.send(msg)
    }

    fn sender(&self) -> GenericSender<IndexedDBCommand> {
        self.idb_thread.clone()
    }
}

impl GenericSend<WebStorageThreadMsg> for StorageThreads {
    fn send(&self, msg: WebStorageThreadMsg) -> SendResult {
        self.web_storage_thread.send(msg)
    }

    fn sender(&self) -> GenericSender<WebStorageThreadMsg> {
        self.web_storage_thread.clone()
    }
}

impl GenericSend<CacheStorageThreadMessage<WebStorageArea>> for StorageThreads {
    fn send(&self, msg: CacheStorageThreadMessage<WebStorageArea>) -> SendResult {
        self.cache_storage_thread.send(msg)
    }

    fn sender(&self) -> GenericSender<CacheStorageThreadMessage<WebStorageArea>> {
        self.cache_storage_thread.clone()
    }
}

// Ignore the sub-fields
malloc_size_of_is_0!(StorageThreads);
