/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use malloc_size_of_derive::MallocSizeOf;
use net_traits::request::NetworkClientContext;
use serde::{Deserialize, Serialize};
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_url::{ImmutableOrigin, ServoUrl};

pub const REGISTRATION_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub fn registration_write_deadline() -> CrossProcessInstant {
    CrossProcessInstant::now() + REGISTRATION_WRITE_TIMEOUT.try_into().expect("five seconds")
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum WorkerUpdateCache {
    #[default]
    Imports,
    All,
    None,
}

/// Only headers used to reconstruct the installed worker's policy can enter the profile.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum WorkerPolicyHeader {
    ContentSecurityPolicy,
    ContentSecurityPolicyReportOnly,
    ReferrerPolicy,
    ReportingEndpoints,
    ServiceWorkerAllowed,
}

impl WorkerPolicyHeader {
    pub const ALL: [Self; 5] = [
        Self::ContentSecurityPolicy,
        Self::ContentSecurityPolicyReportOnly,
        Self::ReferrerPolicy,
        Self::ReportingEndpoints,
        Self::ServiceWorkerAllowed,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::ContentSecurityPolicy => "content-security-policy",
            Self::ContentSecurityPolicyReportOnly => "content-security-policy-report-only",
            Self::ReferrerPolicy => "referrer-policy",
            Self::ReportingEndpoints => "reporting-endpoints",
            Self::ServiceWorkerAllowed => "service-worker-allowed",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct InstalledImport {
    pub url: ServoUrl,
    pub final_url: ServoUrl,
    pub muted_errors: bool,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct InstalledWorker {
    pub scope: ServoUrl,
    pub script_url: ServoUrl,
    pub bytes: Vec<u8>,
    pub headers: Vec<(WorkerPolicyHeader, Vec<u8>)>,
    pub imports: Vec<InstalledImport>,
    pub update_via_cache: WorkerUpdateCache,
}

impl InstalledWorker {
    pub const MAX_SIZE: usize = 16 * 1024 * 1024;

    pub fn valid_for(&self, origin: &ImmutableOrigin) -> bool {
        if !origin.is_potentially_trustworthy() ||
            self.scope.origin() != *origin ||
            self.script_url.origin() != *origin ||
            !self.scope.is_service_worker_url() ||
            !self.script_url.is_service_worker_url() ||
            self.imports.len() > 1024 ||
            self.headers.len() > 256
        {
            return false;
        }
        let mut size = self
            .bytes
            .len()
            .saturating_add(self.scope.as_str().len())
            .saturating_add(self.script_url.as_str().len());
        let mut seen = std::collections::HashSet::new();
        for import in &self.imports {
            if [&import.url, &import.final_url].into_iter().any(|url| {
                !matches!(url.scheme(), "http" | "https" | "data") ||
                    !url.username().is_empty() ||
                    url.password().is_some()
            }) || import.url == self.script_url ||
                !seen.insert(&import.url)
            {
                return false;
            }
            size = size
                .saturating_add(import.url.as_str().len())
                .saturating_add(import.final_url.as_str().len())
                .saturating_add(import.bytes.len());
        }
        for (_, header) in &self.headers {
            size = size.saturating_add(header.len());
        }
        size <= Self::MAX_SIZE
    }
}

/// Held by the browser process. Content receives only records selected for its own partition.
pub trait WorkerRegistrationStore: Send {
    fn load(&mut self, partition: &NetworkClientContext) -> Result<Vec<InstalledWorker>, String>;
    fn save(
        &mut self,
        partition: &NetworkClientContext,
        worker: &InstalledWorker,
        deadline: CrossProcessInstant,
    ) -> Result<(), String>;
    fn remove(
        &mut self,
        partition: &NetworkClientContext,
        scope: &ServoUrl,
        deadline: CrossProcessInstant,
    ) -> Result<(), String>;
    fn sites(&mut self) -> Result<Vec<String>, String>;
    fn clear_sites(&mut self, sites: &[String]) -> Result<(), String>;
}
