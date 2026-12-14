/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Script-visible parts of an intercepted request. The network client token,
//! browser-added credentials and redirect history never cross this interface.

use http::{HeaderMap, Method};
use malloc_size_of_derive::MallocSizeOf;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::GenericCallback;
use servo_url::ServoUrl;

use crate::http_status::HttpStatus;
use crate::request::{
    CacheMode, CredentialsMode, Destination, RedirectMode, RequestBody, RequestMode,
};

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct WorkerFetch {
    pub url: ServoUrl,
    #[serde(with = "hyper_serde")]
    pub method: Method,
    #[serde(with = "hyper_serde")]
    pub headers: HeaderMap,
    pub destination: Destination,
    pub mode: RequestMode,
    pub credentials: CredentialsMode,
    pub cache: CacheMode,
    pub redirect: RedirectMode,
    pub integrity: String,
    pub body: Option<servo_base::generic_channel::GenericSharedMemory>,
    pub reply: GenericCallback<WorkerFetchReply>,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum WorkerFetchReply {
    Network,
    Failed,
    Response(Box<WorkerResponse>),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct WorkerResponse {
    pub status: HttpStatus,
    #[serde(with = "hyper_serde")]
    pub headers: HeaderMap,
    pub response_url: Option<ServoUrl>,
    pub redirected: bool,
    pub cors: bool,
    pub body: Option<RequestBody>,
    /// Holds the worker awake until the network consumer finishes or disconnects.
    pub finished: GenericCallback<()>,
}
