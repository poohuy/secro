/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#[cfg(feature = "subtlecrypto")]
use std::sync::Arc;

use script_bindings::DomTypes;
#[cfg(feature = "subtlecrypto")]
use script_bindings::reflector::DomObject;
#[cfg(feature = "subtlecrypto")]
use script_bindings::tasks::{TaskBox, TaskOnce};

use crate::crypto::Crypto;
#[cfg(feature = "subtlecrypto")]
use crate::cryptokey::CryptoKey;
#[cfg(feature = "subtlecrypto")]
use crate::subtlecrypto::SubtleCrypto;

// This trait enforces the equivalence of all local types with the types in DomTypes.
#[cfg(feature = "subtlecrypto")]
trait_set::trait_set! {
    pub trait Equivalence = DomTypes<
        Crypto = Crypto<Self>,
        CryptoKey = CryptoKey<Self>,
        SubtleCrypto = SubtleCrypto<Self>,
        // General Bounds
        GlobalScope: WebCryptoGlobalTrait<Self>>;
}

#[cfg(not(feature = "subtlecrypto"))]
trait_set::trait_set! {
    pub trait Equivalence = DomTypes<Crypto = Crypto<Self>>;
}

#[cfg(feature = "subtlecrypto")]
/// A handle that can queue tasks on a global's crypto task source from another
/// thread. WebCrypto worker threads use it to settle promises on the script
/// thread.
#[derive(Clone)]
pub struct SendableCryptoTaskSource {
    queue: Arc<dyn Fn(Box<dyn TaskBox>) + Send + Sync>,
}

#[cfg(feature = "subtlecrypto")]
impl SendableCryptoTaskSource {
    pub fn new(queue: impl Fn(Box<dyn TaskBox>) + Send + Sync + 'static) -> Self {
        Self {
            queue: Arc::new(queue),
        }
    }

    pub fn queue(&self, task: impl TaskOnce + 'static) {
        (self.queue)(Box::new(task));
    }
}

#[cfg(feature = "subtlecrypto")]
pub trait WebCryptoGlobalTrait<D: DomTypes>: Sized + DomObject {
    fn queue_crypto_task_source(&self, task: impl TaskOnce + 'static);
    fn queue_dom_manipulation_task_source(&self, task: impl TaskOnce + 'static);
    /// Returns a sendable handle for queuing tasks on this global's crypto task
    /// source from a worker thread.
    fn sendable_crypto_task_source(&self) -> SendableCryptoTaskSource;
}
