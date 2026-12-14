/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use malloc_size_of_derive::MallocSizeOf;
use net_traits::pub_domains::Site;
use profile_traits::mem::ReportsChan;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::GenericSender;
use servo_base::id::WebViewId;
use servo_url::ImmutableOrigin;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, MallocSizeOf, Serialize)]
pub enum WebStorageType {
    Session,
    Local,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct OriginDescriptor {
    pub name: String,
}

impl OriginDescriptor {
    pub fn new(name: String) -> Self {
        OriginDescriptor { name }
    }
}

/// The browser derives the optional partition from the committed document's ancestor chain.
#[derive(Clone, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub struct WebStorageArea {
    pub origin: ImmutableOrigin,
    pub top_level_site: Option<Site>,
}

impl From<WebStorageArea> for ImmutableOrigin {
    fn from(area: WebStorageArea) -> Self {
        area.origin
    }
}

impl From<ImmutableOrigin> for WebStorageArea {
    fn from(origin: ImmutableOrigin) -> Self {
        Self {
            origin,
            top_level_site: None,
        }
    }
}

/// A document can request operations, but cannot select their storage area.
#[derive(Debug, Deserialize, Serialize)]
pub enum WebStorageOperation {
    Length(GenericSender<usize>),
    Key(GenericSender<Option<String>>, u32),
    Keys(GenericSender<Vec<String>>),
    GetItem(GenericSender<Option<String>>, String),
    SetItem(
        GenericSender<Result<(bool, Option<String>), ()>>,
        String,
        String,
    ),
    RemoveItem(GenericSender<Option<String>>, String),
    Clear(GenericSender<bool>),
}

#[derive(Debug, Deserialize, Serialize)]
pub enum WebStorageThreadMsg {
    Access(
        WebStorageType,
        WebViewId,
        WebStorageArea,
        WebStorageOperation,
    ),
    /// clones all storage data of the given top-level browsing context for a new browsing context.
    /// should only be used for sessionStorage.
    Clone { src: WebViewId, dest: WebViewId },

    /// gets the list of origin descriptors for given storage type
    ///
    /// TODO: Consider returning `Vec<SiteDescriptor>`
    ListOrigins(
        GenericSender<Result<Vec<OriginDescriptor>, net_traits::SiteDataError>>,
        WebStorageType,
    ),

    /// clears storage data for given storage type and sites, affecting all matching origins
    ClearDataForSites(
        GenericSender<Result<(), net_traits::SiteDataError>>,
        WebStorageType,
        Vec<String>,
    ),

    /// send a reply when done cleaning up thread resources and then shut it down
    Exit(GenericSender<()>),

    /// Measure memory used by this thread and send the report over the provided channel.
    CollectMemoryReport(ReportsChan),
}
