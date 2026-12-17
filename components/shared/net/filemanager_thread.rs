/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::Range;

use embedder_traits::{EmbedderControlId, EmbedderControlResponse};
use malloc_size_of_derive::MallocSizeOf;
use profile_traits::generic_callback::GenericCallback;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::GenericSender;
use servo_url::ImmutableOrigin;
use uuid::Uuid;

use crate::CoreResourceMsg;
use crate::blob_url_store::{BlobBuf, BlobURLStoreError};

/// Browser-issued identity of a Blob URL store client in one network profile.
#[derive(Clone, Copy, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum BlobClient {
    Document(crate::request::NetworkDocumentToken),
    Worker(crate::request::NetworkWorkerToken),
    Unbound,
}

impl BlobClient {
    pub fn from_tokens(
        document: Option<crate::request::NetworkDocumentToken>,
        worker: Option<crate::request::NetworkWorkerToken>,
    ) -> Self {
        match (document, worker) {
            // Dedicated workers carry both their creator document token and a
            // per-worker network token; blob attribution stays with the document.
            (Some(token), _) => Self::Document(token),
            (None, Some(token)) => Self::Worker(token),
            _ => Self::Unbound,
        }
    }
}

/// A token modulating access to a file for a blob URL.
#[derive(Clone, Debug)]
pub enum FileTokenCheck {
    /// Checking against a token not required,
    /// used for accessing a file
    /// that isn't linked to from a blob URL.
    NotRequired,
    /// Checking against token required.
    Required(Uuid),
    /// Request should always fail,
    /// used for cases when a check is required,
    /// but no token could be acquired.
    ShouldFail,
}

/// Relative slice positions of a sequence,
/// whose semantic should be consistent with (start, end) parameters in
/// <https://w3c.github.io/FileAPI/#dfn-slice>
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct RelativePos {
    /// Relative to first byte if non-negative,
    /// relative to one past last byte if negative,
    pub start: i64,
    /// Relative offset from first byte if Some(non-negative),
    /// relative to one past last byte if Some(negative),
    /// None if one past last byte
    pub end: Option<i64>,
}

impl RelativePos {
    /// Full range from start to end
    pub fn full_range() -> RelativePos {
        RelativePos {
            start: 0,
            end: None,
        }
    }

    /// Instantiate optional slice position parameters
    pub fn from_opts(start: Option<i64>, end: Option<i64>) -> RelativePos {
        RelativePos {
            start: start.unwrap_or(0),
            end,
        }
    }

    /// The exclusive range of Blob.slice(), measured within its immediate parent.
    pub fn byte_range(&self, size: u64) -> Range<u64> {
        let offset = |position: i64| {
            if position < 0 {
                size.saturating_sub(position.unsigned_abs())
            } else {
                size.min(position as u64)
            }
        };
        let start = offset(self.start);
        start..self.end.map_or(size, offset).max(start)
    }

    pub fn to_abs_range(&self, size: usize) -> Range<usize> {
        let bytes = self.byte_range(size as u64);
        bytes.start as usize..bytes.end as usize
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub enum FileManagerThreadMsg {
    /// Select a file or files.
    SelectFiles(
        EmbedderControlId,
        embedder_traits::FileSelectionToken,
        ImmutableOrigin,
        GenericCallback<EmbedderControlResponse>,
    ),

    /// Read FileID-indexed file in chunks, optionally check URL validity based on boolean flag
    ReadFile(
        GenericCallback<FileManagerResult<ReadFileProgress>>,
        Uuid,
        ImmutableOrigin,
    ),

    /// Add an entry as promoted memory-based blob
    PromoteMemory(Uuid, BlobBuf, bool, ImmutableOrigin),

    /// Add a sliced entry pointing to the parent FileID, and send back the associated FileID
    /// as part of a valid Blob URL
    AddSlicedURLEntry(
        Uuid,
        RelativePos,
        GenericSender<Result<Uuid, BlobURLStoreError>>,
        ImmutableOrigin,
    ),

    /// Decrease reference count and send back the acknowledgement
    DecRef(
        Uuid,
        ImmutableOrigin,
        GenericSender<Result<(), BlobURLStoreError>>,
    ),

    /// Activate an internal FileID so it becomes valid as part of a Blob URL
    ActivateBlobURL(
        Uuid,
        GenericSender<Result<(), BlobURLStoreError>>,
        ImmutableOrigin,
    ),

    /// Revoke Blob URL and send back the acknowledgement
    RevokeBlobURL(
        Uuid,
        ImmutableOrigin,
        GenericSender<Result<(), BlobURLStoreError>>,
    ),

    GetTokenForFile(Uuid, ImmutableOrigin, GenericSender<GetTokenForFileReply>),
    RevokeTokenForFile(Uuid, Uuid),
}

impl FileManagerThreadMsg {
    pub fn origin(&self) -> Option<&ImmutableOrigin> {
        match self {
            Self::SelectFiles(_, _, origin, _) |
            Self::ReadFile(_, _, origin) |
            Self::PromoteMemory(_, _, _, origin) |
            Self::AddSlicedURLEntry(_, _, _, origin) |
            Self::ActivateBlobURL(_, _, origin) |
            Self::DecRef(_, origin, _) |
            Self::RevokeBlobURL(_, origin, _) |
            Self::GetTokenForFile(_, origin, _) => Some(origin),
            Self::RevokeTokenForFile(..) => None,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GetTokenForFileReply {
    pub token: Option<Uuid>,
    pub revoke_sender: GenericSender<CoreResourceMsg>,
    pub refresh_sender: GenericSender<CoreResourceMsg>,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum ReadFileProgress {
    Meta(BlobBuf),
    Partial(Vec<u8>),
    EOF,
}

pub type FileManagerResult<T> = Result<T, FileManagerThreadError>;

#[derive(Debug, Deserialize, Serialize)]
pub enum FileManagerThreadError {
    /// The selection action is invalid due to exceptional reason
    InvalidSelection,
    /// The selection action is cancelled by user
    UserCancelled,
    /// Errors returned from file system request
    FileSystemError(String),
    /// Blob URL Store error
    BlobURLStoreError(BlobURLStoreError),
}
