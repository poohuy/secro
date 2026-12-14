/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#[cfg(feature = "subtlecrypto")]
use js::context::JSContext;
#[cfg(feature = "subtlecrypto")]
use script_webcrypto::traits::{SendableCryptoTaskSource, WebCryptoGlobalTrait};

#[cfg(feature = "subtlecrypto")]
use crate::dom::GlobalScope;
#[cfg(feature = "subtlecrypto")]
use crate::tasks::task::{TaskBox, TaskOnce};

pub(crate) mod crypto {
    pub(crate) type Crypto = script_webcrypto::crypto::Crypto<crate::DomTypeHolder>;
}
#[cfg(feature = "subtlecrypto")]
pub(crate) mod cryptokey {
    pub(crate) type CryptoKey = script_webcrypto::cryptokey::CryptoKey<crate::DomTypeHolder>;
}
#[cfg(feature = "subtlecrypto")]
pub(crate) mod subtlecrypto {
    pub(crate) type SubtleCrypto =
        script_webcrypto::subtlecrypto::SubtleCrypto<crate::DomTypeHolder>;
}

#[cfg(feature = "subtlecrypto")]
impl WebCryptoGlobalTrait<crate::DomTypeHolder> for GlobalScope {
    fn queue_crypto_task_source(&self, task: impl TaskOnce + 'static) {
        self.task_manager().crypto_task_source().queue(task);
    }

    fn queue_dom_manipulation_task_source(&self, task: impl TaskOnce + 'static) {
        self.task_manager()
            .dom_manipulation_task_source()
            .queue(task);
    }

    fn sendable_crypto_task_source(&self) -> SendableCryptoTaskSource {
        let source = self.task_manager().crypto_task_source().to_sendable();
        let source = std::sync::Arc::new(std::sync::Mutex::new(source));
        SendableCryptoTaskSource::new(move |task| {
            source
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .queue(BoxedTask(task));
        })
    }
}

#[cfg(feature = "subtlecrypto")]
struct BoxedTask(Box<dyn TaskBox>);

#[cfg(feature = "subtlecrypto")]
impl TaskOnce for BoxedTask {
    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn run_once(self, cx: &mut JSContext) {
        self.0.run_box(cx);
    }
}
