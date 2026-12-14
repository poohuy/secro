/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::{Deref, DerefMut};

use malloc_size_of_derive::MallocSizeOf;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{GenericCallback, GenericSender};
use servo_url::ImmutableOrigin;
pub use vedro_types::{MAX_CACHE_NAME_BYTES, MAX_CACHE_NAMES, MAX_CACHE_NAMES_BYTES};

use crate::webstorage_thread::WebStorageArea;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CacheStorageError<T> {
    QuotaExceeded,
    Internal(T),
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CacheStorageThreadHandle {
    sender: GenericSender<CacheStorageThreadMessage<WebStorageArea>>,
}

impl CacheStorageThreadHandle {
    pub fn new(sender: GenericSender<CacheStorageThreadMessage<WebStorageArea>>) -> Self {
        CacheStorageThreadHandle { sender }
    }
}

impl From<CacheStorageThreadHandle> for GenericSender<CacheStorageThreadMessage<WebStorageArea>> {
    fn from(handle: CacheStorageThreadHandle) -> Self {
        handle.sender
    }
}

impl From<GenericSender<CacheStorageThreadMessage<WebStorageArea>>> for CacheStorageThreadHandle {
    fn from(sender: GenericSender<CacheStorageThreadMessage<WebStorageArea>>) -> Self {
        CacheStorageThreadHandle::new(sender)
    }
}

impl Deref for CacheStorageThreadHandle {
    type Target = GenericSender<CacheStorageThreadMessage<WebStorageArea>>;

    fn deref(&self) -> &Self::Target {
        &self.sender
    }
}

impl DerefMut for CacheStorageThreadHandle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.sender
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CacheStorageThreadMessage<K = ImmutableOrigin> {
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    HasCache {
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: K,
    },
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    OpenCache {
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: K,
    },
    /// <https://w3c.github.io/ServiceWorker/#cache-keys>
    Keys {
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: K,
    },
    DeleteCache {
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: K,
    },
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
    CacheNames {
        origin: K,
        callback: GenericCallback<CacheStorageThreadResponse>,
    },
    Exit(GenericSender<()>),
}

impl CacheStorageThreadMessage {
    pub fn in_area(self, area: WebStorageArea) -> CacheStorageThreadMessage<WebStorageArea> {
        match self {
            Self::HasCache {
                cache_name,
                callback,
                ..
            } => CacheStorageThreadMessage::HasCache {
                origin: area,
                cache_name,
                callback,
            },
            Self::OpenCache {
                cache_name,
                callback,
                ..
            } => CacheStorageThreadMessage::OpenCache {
                origin: area,
                cache_name,
                callback,
            },
            Self::Keys {
                cache_name,
                callback,
                ..
            } => CacheStorageThreadMessage::Keys {
                origin: area,
                cache_name,
                callback,
            },
            Self::DeleteCache {
                cache_name,
                callback,
                ..
            } => CacheStorageThreadMessage::DeleteCache {
                origin: area,
                cache_name,
                callback,
            },
            Self::CacheNames { callback, .. } => CacheStorageThreadMessage::CacheNames {
                origin: area,
                callback,
            },
            Self::Exit(sender) => CacheStorageThreadMessage::Exit(sender),
        }
    }
}

impl<K> CacheStorageThreadMessage<K> {
    pub fn content_origin(&self) -> Option<&K> {
        match self {
            Self::HasCache { origin, .. } |
            Self::OpenCache { origin, .. } |
            Self::Keys { origin, .. } |
            Self::DeleteCache { origin, .. } |
            Self::CacheNames { origin, .. } => Some(origin),
            Self::Exit(_) => None,
        }
    }

    pub fn reject(self) {
        use CacheStorageThreadResponse as R;
        let error = "Storage access denied".to_owned();
        let (reply, response) = match self {
            Self::HasCache { callback, .. } => (callback, R::HasCacheResult(Err(error))),
            Self::OpenCache {
                callback,
                cache_name,
                ..
            } => (
                callback,
                R::OpenCacheResult {
                    cache_name,
                    result: Err(CacheStorageError::Internal(error)),
                },
            ),
            Self::DeleteCache { callback, .. } => (callback, R::DeleteCacheResult(Err(error))),
            Self::Keys { callback, .. } => (callback, R::KeysResult(Err(error))),
            Self::CacheNames { callback, .. } => (callback, R::CacheNames(Err(error))),
            Self::Exit(_) => return,
        };
        let _ = reply.send(response);
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CacheStorageThreadResponse {
    HasCacheResult(Result<bool, String>),
    OpenCacheResult {
        result: Result<(), CacheStorageError<String>>,
        cache_name: String,
    },
    KeysResult(Result<Vec<String>, String>),
    DeleteCacheResult(Result<bool, String>),
    CacheNames(Result<Vec<String>, String>),
}
