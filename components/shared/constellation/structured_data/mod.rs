/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! This module contains implementations of structured data as described in
//! <https://html.spec.whatwg.org/multipage/#safe-passing-of-structured-data>

mod serializable;
mod transferable;

use std::sync::Arc;

use log::warn;
use malloc_size_of_derive::MallocSizeOf;
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::{Deserialize, Serialize};
pub use serializable::*;
use servo_base::id::{
    BlobId, CryptoKeyId, DomExceptionId, DomMatrixId, DomPointId, DomQuadId, DomRectId, FileId,
    FileListId, ImageBitmapId, ImageDataId, MessagePortDataId, MessagePortId, OffscreenCanvasId,
    QuotaExceededErrorId,
};
use strum::IntoEnumIterator;
pub use transferable::*;

use crate::PortToken;

/// Immutable serialized bytes shared by broadcast clones. Cloning the
/// container is cheap; the backing buffer is only duplicated if an exclusive
/// mutable copy is ever required.
#[derive(Clone, Default)]
pub struct SerializedBytes(Arc<Vec<u8>>);

impl SerializedBytes {
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }
}

impl std::ops::Deref for SerializedBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for SerializedBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(Arc::new(bytes))
    }
}

impl From<SerializedBytes> for Vec<u8> {
    fn from(bytes: SerializedBytes) -> Self {
        Arc::try_unwrap(bytes.0).unwrap_or_else(|shared| (*shared).clone())
    }
}

impl Serialize for SerializedBytes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.as_ref().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SerializedBytes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<u8>::deserialize(deserializer).map(SerializedBytes::from)
    }
}

impl malloc_size_of::MallocSizeOf for SerializedBytes {
    fn size_of(&self, ops: &mut malloc_size_of::MallocSizeOfOps) -> usize {
        use malloc_size_of::MallocConditionalSizeOf;
        self.0.conditional_size_of(ops)
    }
}

/// A data-holder for serialized data and transferred objects.
/// <https://html.spec.whatwg.org/multipage/#structuredserializewithtransfer>
#[derive(Default, Deserialize, MallocSizeOf, Serialize)]
pub struct StructuredSerializedData {
    /// Data serialized by SpiderMonkey.
    pub serialized: SerializedBytes,
    /// Serialized in a structured callback,
    pub blobs: Option<FxHashMap<BlobId, BlobImpl>>,
    /// Serialized files.
    pub files: Option<FxHashMap<FileId, SerializableFile>>,
    /// Serialized file lists.
    pub file_lists: Option<FxHashMap<FileListId, SerializableFileList>>,
    /// Serialized point objects.
    pub points: Option<FxHashMap<DomPointId, DomPoint>>,
    /// Serialized rect objects.
    pub rects: Option<FxHashMap<DomRectId, DomRect>>,
    /// Serialized quad objects.
    pub quads: Option<FxHashMap<DomQuadId, DomQuad>>,
    /// Serialized matrix objects.
    pub matrices: Option<FxHashMap<DomMatrixId, DomMatrix>>,
    /// Serialized exception objects.
    pub exceptions: Option<FxHashMap<DomExceptionId, DomException>>,
    /// Serialized quota exceeded errors.
    pub quota_exceeded_errors:
        Option<FxHashMap<QuotaExceededErrorId, SerializableQuotaExceededError>>,
    /// Transferred objects.
    pub ports: Option<FxHashMap<MessagePortDataId, MessagePortImpl>>,
    /// Transform streams transferred objects.
    pub transform_streams: Option<FxHashMap<MessagePortDataId, TransformStreamData>>,
    /// Serialized image bitmap objects.
    pub image_bitmaps: Option<FxHashMap<ImageBitmapId, SerializableImageBitmap>>,
    /// Transferred image bitmap objects.
    pub transferred_image_bitmaps: Option<FxHashMap<ImageBitmapId, SerializableImageBitmap>>,
    /// Transferred offscreen canvas objects.
    pub offscreen_canvases: Option<FxHashMap<OffscreenCanvasId, TransferableOffscreenCanvas>>,
    /// Serialized image data objects.
    pub image_data: Option<FxHashMap<ImageDataId, SerializableImageData>>,
    /// Serialized crypto key objects.
    pub crypto_keys: Option<FxHashMap<CryptoKeyId, SerializableCryptoKey>>,
}

// Structured clones can include private history, file contents and cryptographic keys.
impl std::fmt::Debug for StructuredSerializedData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StructuredSerializedData")
            .finish_non_exhaustive()
    }
}

impl StructuredSerializedData {
    /// Credentials held by a clone, including the two ports of a transform stream.
    pub fn port_transfers(&self) -> impl Iterator<Item = (MessagePortId, PortToken)> + '_ {
        self.ports
            .iter()
            .flat_map(|ports| ports.values())
            .chain(
                self.transform_streams
                    .iter()
                    .flat_map(|streams| streams.values())
                    .flat_map(|stream| [&stream.readable.1, &stream.writable.1]),
            )
            .filter_map(|port| Some((*port.message_port_id(), port.transfer_token?)))
    }

    /// Retained heap plus mapped bitmap storage. The main byte buffer requires no traversal.
    ///
    /// Broadcast clones share [`SerializedBytes`] through an `Arc`, but each
    /// queued message is conservatively charged the capacity of its logical
    /// payload so one port cannot exceed its queue quota through fan-out.
    pub fn queued_bytes(&mut self) -> usize {
        use malloc_size_of::MallocSizeOf;
        let serialized = std::mem::take(&mut self.serialized);
        let mut bytes = serialized.capacity();
        profile_traits::mem::perform_memory_report(|ops| {
            bytes = bytes.saturating_add(self.size_of(ops));
        });
        self.serialized = serialized;
        for bitmap in self
            .image_bitmaps
            .iter()
            .chain(&self.transferred_image_bitmaps)
            .flat_map(|table| table.values())
        {
            bytes = bytes.saturating_add(bitmap.bitmap_data.mapped_bytes());
        }
        bytes
    }

    fn is_empty(&self, val: Transferrable) -> bool {
        fn is_field_empty<K, V>(field: &Option<FxHashMap<K, V>>) -> bool {
            field.as_ref().is_none_or(|h| h.is_empty())
        }
        match val {
            Transferrable::ImageBitmap => is_field_empty(&self.transferred_image_bitmaps),
            Transferrable::MessagePort => is_field_empty(&self.ports),
            Transferrable::OffscreenCanvas => is_field_empty(&self.offscreen_canvases),
            Transferrable::ReadableStream => is_field_empty(&self.ports),
            Transferrable::WritableStream => is_field_empty(&self.ports),
            Transferrable::TransformStream => is_field_empty(&self.transform_streams),
        }
    }

    pub fn contains_transferables(&self) -> bool {
        Transferrable::iter().any(|kind| !self.is_empty(kind))
    }

    /// Clone all values of the same type stored in this StructuredSerializedData
    /// into another instance.
    fn clone_all_of_type<T: BroadcastClone>(&self, cloned: &mut StructuredSerializedData) {
        let existing = T::source(self);
        let Some(existing) = existing else { return };
        let mut clones = FxHashMap::with_capacity_and_hasher(existing.len(), FxBuildHasher);

        for (original_id, obj) in existing.iter() {
            if let Some(clone) = obj.clone_for_broadcast() {
                clones.insert(*original_id, clone);
            }
        }

        *T::destination(cloned) = Some(clones);
    }

    /// Clone the serialized data for use with broadcast-channels.
    pub fn clone_for_broadcast(&self) -> StructuredSerializedData {
        for transferrable in Transferrable::iter() {
            if !self.is_empty(transferrable) {
                // Not panicking only because this is called from the constellation.
                warn!(
                    "Attempt to broadcast structured serialized data including {:?} (should never happen).",
                    transferrable,
                );
            }
        }

        self.clone_serializable_data()
    }

    /// Clone a structured value without transferring ownership of any objects.
    pub fn clone_serializable_data(&self) -> Self {
        let serialized = self.serialized.clone();

        let mut cloned = StructuredSerializedData {
            serialized,
            ..Default::default()
        };

        for serializable in Serializable::iter() {
            let clone_impl = serializable.clone_values();
            clone_impl(self, &mut cloned);
        }

        cloned
    }
}
