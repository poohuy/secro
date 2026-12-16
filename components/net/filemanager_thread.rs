/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use embedder_traits::{
    EmbedderControlId, EmbedderControlResponse, GenericEmbedderProxy, SelectedFile,
};
use headers::{ContentLength, ContentRange, ContentType, HeaderMap, HeaderMapExt};
use log::warn;
use mime::Mime;
use net_traits::blob_url_store::{BlobBuf, BlobTokenCommunicator, BlobURLStoreError};
use net_traits::filemanager_thread::{
    FileManagerResult, FileManagerThreadError, FileManagerThreadMsg, FileTokenCheck,
    GetTokenForFileReply, ReadFileProgress, RelativePos,
};
use net_traits::response::{Response, ResponseBody};
use parking_lot::{Mutex, RwLock};
use profile_traits::generic_callback::GenericCallback;
use rustc_hash::{FxHashMap, FxHashSet};
use servo_arc::Arc as ServoArc;
use servo_base::generic_channel::GenericSender;
use servo_url::ImmutableOrigin;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::mpsc::UnboundedSender as TokioSender;
use uuid::Uuid;
use walkdir::WalkDir;

use crate::async_runtime::{runtime_handle, spawn_task};
use crate::embedder::NetToEmbedderMsg;
use crate::fetch::methods::{CancellationListener, Data};
use crate::protocols::file_byte_range;

pub const FILE_CHUNK_SIZE: usize = 32768; // 32 KB

/// FileManagerStore's entry
struct FileStoreEntry {
    /// Origin of the entry's "creator"
    origin: ImmutableOrigin,
    partition: Option<Arc<net_traits::request::NetworkClientContext>>,
    creator: Option<net_traits::filemanager_thread::BlobClient>,
    file: BlobView,
    /// One script-side File holds this entry until its first DecRef.
    held: bool,
    is_valid_url: bool,
    /// UUIDs of fetch instances that acquired an interest in this file,
    /// when the url was still valid.
    outstanding_tokens: FxHashSet<Uuid>,
}

struct FileMetaData {
    directory: Arc<cap_std::fs::Dir>,
    path: PathBuf,
    size: u64,
    modified: std::time::SystemTime,
    created: Option<std::time::SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(windows)]
    identity: same_file::Handle,
}

impl FileMetaData {
    fn open_regular(directory: &cap_std::fs::Dir, path: &Path) -> std::io::Result<File> {
        let mut options = cap_std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
        }
        let file = directory.open_with(path, &options)?.into_std();
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::other("Not a regular file"));
        }
        Ok(file)
    }

    fn capture(directory: Arc<cap_std::fs::Dir>, path: &Path) -> std::io::Result<Self> {
        let file = Self::open_regular(&directory, path)?;
        let metadata = file.metadata()?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            directory,
            path: path.to_owned(),
            size: metadata.len(),
            modified: metadata.modified()?,
            created: metadata.created().ok(),
            #[cfg(unix)]
            identity: (metadata.dev(), metadata.ino()),
            #[cfg(windows)]
            identity: same_file::Handle::from_file(file)?,
        })
    }

    fn open(&self) -> Result<File, BlobURLStoreError> {
        let file = Self::open_regular(&self.directory, &self.path)
            .map_err(|_| BlobURLStoreError::InvalidEntry)?;
        let metadata = file
            .metadata()
            .map_err(|_| BlobURLStoreError::InvalidEntry)?;
        if self.size != metadata.len() ||
            metadata.modified().ok() != Some(self.modified) ||
            metadata.created().ok() != self.created
        {
            return Err(BlobURLStoreError::InvalidEntry);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if self.identity != (metadata.dev(), metadata.ino()) {
                return Err(BlobURLStoreError::InvalidEntry);
            }
        }
        #[cfg(windows)]
        {
            let identity = file
                .try_clone()
                .and_then(same_file::Handle::from_file)
                .map_err(|_| BlobURLStoreError::InvalidEntry)?;
            if self.identity != identity {
                return Err(BlobURLStoreError::InvalidEntry);
            }
        }
        Ok(file)
    }
}

enum BlobBacking {
    File(FileMetaData),
    Memory(BlobBuf),
}

#[derive(Clone)]
struct BlobView {
    backing: Arc<BlobBacking>,
    bytes: Range<u64>,
}

impl BlobView {
    fn len(&self) -> u64 {
        self.bytes.end - self.bytes.start
    }

    fn subrange(&self, range: Range<u64>) -> Self {
        debug_assert!(range.start <= range.end && range.end <= self.len());
        Self {
            backing: self.backing.clone(),
            bytes: (self.bytes.start + range.start)..(self.bytes.start + range.end),
        }
    }

    fn slice(&self, position: RelativePos) -> Self {
        self.subrange(position.byte_range(self.len()))
    }
}

impl FileStoreEntry {
    fn unused(&self) -> bool {
        !self.held && !self.is_valid_url && self.outstanding_tokens.is_empty()
    }
}

#[derive(Clone)]
pub struct FileManager {
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    store: FileManagerStore,
    blob_token_communicator: Arc<Mutex<BlobTokenCommunicator>>,
}

impl FileManager {
    pub fn new(
        embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
        blob_token_communicator: Arc<Mutex<BlobTokenCommunicator>>,
    ) -> FileManager {
        FileManager {
            embedder_proxy,
            store: FileManagerStore::new(),
            blob_token_communicator,
        }
    }

    pub(crate) fn for_client(
        &self,
        client: net_traits::filemanager_thread::BlobClient,
        owner: &net_traits::request::NetworkClientContext,
    ) -> Self {
        let mut manager = self.clone();
        manager.store.partition = Some(Arc::new(owner.clone()));
        manager.store.creator = Some(client);
        manager
    }

    pub(crate) fn revoke_client(&self, client: net_traits::filemanager_thread::BlobClient) {
        self.store.entries.write().retain(|_, entry| {
            if entry.creator == Some(client) {
                entry.held = false;
                entry.is_valid_url = false;
            }
            !entry.unused()
        });
    }

    pub(crate) fn deny(&self, msg: FileManagerThreadMsg) {
        match msg {
            FileManagerThreadMsg::SelectFiles(_, _, _, reply) => {
                let _ = reply.send(EmbedderControlResponse::FilePicker(None));
            },
            FileManagerThreadMsg::ReadFile(reply, _, _) => {
                let _ = reply.send(Err(FileManagerThreadError::BlobURLStoreError(
                    BlobURLStoreError::InvalidOrigin,
                )));
            },
            FileManagerThreadMsg::AddSlicedURLEntry(_, _, reply, _) => {
                let _ = reply.send(Err(BlobURLStoreError::InvalidOrigin));
            },
            FileManagerThreadMsg::ActivateBlobURL(_, reply, _) |
            FileManagerThreadMsg::RevokeBlobURL(_, _, reply) |
            FileManagerThreadMsg::DecRef(_, _, reply) => {
                let _ = reply.send(Err(BlobURLStoreError::InvalidOrigin));
            },
            FileManagerThreadMsg::GetTokenForFile(_, _, reply) => {
                let communicator = self.blob_token_communicator.lock();
                let _ = reply.send(GetTokenForFileReply {
                    token: None,
                    revoke_sender: communicator.revoke_sender.clone(),
                    refresh_sender: communicator.refresh_token_sender.clone(),
                });
            },
            FileManagerThreadMsg::PromoteMemory(..) |
            FileManagerThreadMsg::RevokeTokenForFile(..) => {},
        }
    }

    /// Redeem a URL in the browser's selected profile. Only explicit browser
    /// navigations can select the owning partition from the URL itself.
    pub(crate) fn navigation_claim(
        &self,
        url: &servo_url::ServoUrl,
        owner: Option<&net_traits::request::NetworkClientContext>,
    ) -> Option<(Self, net_traits::blob_url_store::TokenSerializationGuard)> {
        let id = net_traits::blob_url_store::parse_blob_url(url).ok()?;
        let (serialized_origin, _) = url.path().rsplit_once('/')?;
        let mut entries = self.store.entries.write();
        let entry = entries.get_mut(&id)?;
        if !entry.is_valid_url ||
            serialized_origin != entry.origin.ascii_serialization().as_ref() ||
            owner.is_some_and(|o| entry.partition.as_deref() != Some(o))
        {
            return None;
        }
        let token = Uuid::new_v4();
        entry.outstanding_tokens.insert(token);
        let mut manager = self.clone();
        manager.store.partition.clone_from(&entry.partition);
        let guard = net_traits::blob_url_store::TokenSerializationGuard::new(
            net_traits::blob_url_store::BlobToken {
                token,
                file_id: id,
                disowned: false,
                origin: entry.origin.clone(),
                communicator: self.blob_token_communicator.clone(),
            },
        );
        Some((manager, guard))
    }

    fn read_file(
        &self,
        sender: GenericCallback<FileManagerResult<ReadFileProgress>>,
        id: Uuid,
        origin: ImmutableOrigin,
    ) {
        let store = self.store.clone();
        spawn_task(async move {
            if let Err(e) = store.try_read_file(&sender, id, origin).await {
                let _ = sender.send(Err(FileManagerThreadError::BlobURLStoreError(e)));
            }
        });
    }

    pub(crate) fn get_token_for_file(
        &self,
        file_id: &Uuid,
        origin: &ImmutableOrigin,
    ) -> FileTokenCheck {
        self.store.get_token_for_file(file_id, origin)
    }

    pub(crate) fn accepts_claim(
        &self,
        id: &Uuid,
        token: &FileTokenCheck,
        origin: &ImmutableOrigin,
    ) -> bool {
        matches!(token, FileTokenCheck::Required(_)) &&
            self.store.get_view(id, token, origin).is_ok()
    }

    pub(crate) fn refresh_token(&self, id: &Uuid, previous: &Uuid) -> Option<Uuid> {
        self.store.refresh_token(id, previous)
    }

    pub(crate) fn invalidate_token(&self, token: &FileTokenCheck, file_id: &Uuid) {
        self.store.invalidate_token(token, file_id);
    }

    /// Read a file for the Fetch implementation.
    /// It gets the required headers synchronously and reads the actual content
    /// in a separate thread.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn fetch_file(
        &self,
        done_sender: &mut TokioSender<Data>,
        cancellation_listener: Arc<CancellationListener>,
        id: Uuid,
        file_token: &FileTokenCheck,
        origin: ImmutableOrigin,
        response: &mut Response,
        range_header: Option<&http::HeaderValue>,
    ) -> Result<(), BlobURLStoreError> {
        let view = self.store.get_view(&id, file_token, &origin)?;
        let size = view.len();
        let range =
            file_byte_range(range_header, size).ok_or(BlobURLStoreError::InvalidRange(size))?;
        let content_range = if range_header.is_some() {
            ContentRange::bytes(range.clone(), size).ok()
        } else {
            None
        };
        let view = view.subrange(range);
        match view.backing.as_ref() {
            BlobBacking::Memory(buf) => {
                let bytes = buf
                    .bytes
                    .get(view.bytes.start as usize..view.bytes.end as usize)
                    .ok_or(BlobURLStoreError::InvalidEntry)?;
                set_blob_response_headers(
                    &mut response.headers,
                    view.len(),
                    buf.type_string.parse().unwrap_or(mime::TEXT_PLAIN),
                    content_range,
                );
                let _ = done_sender.send(Data::Payload(Bytes::copy_from_slice(bytes), None));
                let _ = done_sender.send(Data::Done);
            },
            BlobBacking::File(metadata) => {
                let mut reader = BufReader::with_capacity(FILE_CHUNK_SIZE, metadata.open()?);
                reader
                    .seek(SeekFrom::Start(view.bytes.start))
                    .map_err(|_| BlobURLStoreError::InvalidEntry)?;
                set_blob_response_headers(
                    &mut response.headers,
                    view.len(),
                    mime_guess::from_path(&metadata.path)
                        .first()
                        .unwrap_or(mime::TEXT_PLAIN),
                    content_range,
                );
                self.fetch_file_bytes(
                    done_sender,
                    reader,
                    response.body.clone(),
                    cancellation_listener,
                    Some(view.len()),
                );
            },
        }
        Ok(())
    }

    pub fn promote_memory(
        &self,
        id: Uuid,
        blob_buf: BlobBuf,
        set_valid: bool,
        origin: ImmutableOrigin,
    ) {
        self.store.promote_memory(id, blob_buf, set_valid, origin);
    }

    /// Message handler
    pub fn handle(&self, msg: FileManagerThreadMsg) {
        match msg {
            FileManagerThreadMsg::SelectFiles(control_id, token, origin, response_sender) => {
                let store = self.store.clone();
                let embedder = self.embedder_proxy.clone();
                spawn_task(async move {
                    let embedder_control_msg = store
                        .select_files(control_id, token, origin.clone(), embedder)
                        .await;
                    let files = match &embedder_control_msg {
                        EmbedderControlResponse::FilePicker(Some(files)) => {
                            files.iter().map(|file| file.id).collect::<Vec<_>>()
                        },
                        _ => Vec::new(),
                    };
                    if response_sender.send(embedder_control_msg).is_err() {
                        for id in files {
                            let _ = store.dec_ref(&id, &origin);
                        }
                    }
                });
            },
            FileManagerThreadMsg::ReadFile(sender, id, origin) => {
                self.read_file(sender, id, origin);
            },
            FileManagerThreadMsg::PromoteMemory(id, blob_buf, set_valid, origin) => {
                self.promote_memory(id, blob_buf, set_valid, origin);
            },
            FileManagerThreadMsg::AddSlicedURLEntry(id, rel_pos, sender, origin) => {
                self.store.add_sliced_url_entry(id, rel_pos, sender, origin);
            },
            FileManagerThreadMsg::DecRef(id, origin, sender) => {
                let _ = sender.send(self.store.dec_ref(&id, &origin));
            },
            FileManagerThreadMsg::RevokeBlobURL(id, origin, sender) => {
                let _ = sender.send(self.store.set_blob_url_validity(false, &id, &origin));
            },
            FileManagerThreadMsg::ActivateBlobURL(id, sender, origin) => {
                let _ = sender.send(self.store.set_blob_url_validity(true, &id, &origin));
            },
            FileManagerThreadMsg::GetTokenForFile(id, origin, sender) => {
                let token = match self.get_token_for_file(&id, &origin) {
                    FileTokenCheck::Required(token) => Some(token),
                    _ => None,
                };

                let communicator = self.blob_token_communicator.lock();
                if sender
                    .send(GetTokenForFileReply {
                        token,
                        revoke_sender: communicator.revoke_sender.clone(),
                        refresh_sender: communicator.refresh_token_sender.clone(),
                    })
                    .is_err() &&
                    let Some(token) = token
                {
                    self.invalidate_token(&FileTokenCheck::Required(token), &id);
                }
            },
            FileManagerThreadMsg::RevokeTokenForFile(token, id) => {
                self.invalidate_token(&FileTokenCheck::Required(token), &id);
            },
        }
    }

    /// Stream a reader already positioned at the requested start. HTTP end offsets are inclusive.
    pub fn fetch_file_in_chunks(
        &self,
        sender: &mut TokioSender<Data>,
        reader: impl BufRead + Send + 'static,
        body: ServoArc<Mutex<ResponseBody>>,
        cancellation: Arc<CancellationListener>,
        range: RelativePos,
    ) {
        let limit = match range.end {
            None if range.start >= 0 => None,
            Some(end) if range.start >= 0 && end >= range.start => {
                Some((end - range.start) as u64 + 1)
            },
            _ => {
                *body.lock() = ResponseBody::Done(Vec::new());
                let _ = sender.send(Data::Error(net_traits::NetworkError::ResourceLoadError(
                    "Invalid file range".into(),
                )));
                return;
            },
        };
        self.fetch_file_bytes(sender, reader, body, cancellation, limit);
    }

    pub(crate) fn fetch_file_bytes(
        &self,
        done_sender: &mut TokioSender<Data>,
        mut reader: impl BufRead + Send + 'static,
        res_body: ServoArc<Mutex<ResponseBody>>,
        cancellation_listener: Arc<CancellationListener>,
        mut remaining: Option<u64>,
    ) {
        use net_traits::NetworkError;
        let sender = done_sender.clone();
        // File reads are blocking syscalls; keep them off the async runtime
        // worker threads so other fetches are not starved by large files.
        let _ = runtime_handle().spawn_blocking(move || {
            while remaining != Some(0) {
                if cancellation_listener.cancelled() {
                    *res_body.lock() = ResponseBody::Done(vec![]);
                    let _ = sender.send(Data::Cancelled);
                    return;
                }
                let buffer = match reader.fill_buf() {
                    Ok([]) if remaining.is_none() => break,
                    Ok(buffer) if !buffer.is_empty() => buffer,
                    _ => {
                        *res_body.lock() = ResponseBody::Done(vec![]);
                        let _ = sender.send(Data::Error(NetworkError::ResourceLoadError(
                            "Could not read selected file".into(),
                        )));
                        return;
                    },
                };
                let count = remaining
                    .unwrap_or(u64::MAX)
                    .min(FILE_CHUNK_SIZE as u64)
                    .min(buffer.len() as u64) as usize;
                let chunk = &buffer[..count];
                if let ResponseBody::Receiving(body) = &mut *res_body.lock() {
                    body.extend_from_slice(chunk);
                }
                if sender
                    .send(Data::Payload(Bytes::copy_from_slice(chunk), None))
                    .is_err()
                {
                    return;
                }
                reader.consume(count);
                if let Some(left) = &mut remaining {
                    *left -= count as u64;
                }
            }
            let mut body = res_body.lock();
            if let ResponseBody::Receiving(bytes) = &mut *body {
                *body = ResponseBody::Done(std::mem::take(bytes));
            }
            let _ = sender.send(Data::Done);
        });
    }
}

/// File manager's data store. It maintains a thread-safe mapping
/// from FileID to FileStoreEntry which might have different backend implementation.
/// Access to the content is encapsulated as methods of this struct.
#[derive(Clone)]
struct FileManagerStore {
    entries: Arc<RwLock<FxHashMap<Uuid, FileStoreEntry>>>,
    partition: Option<Arc<net_traits::request::NetworkClientContext>>,
    creator: Option<net_traits::filemanager_thread::BlobClient>,
}

impl FileManagerStore {
    fn new() -> Self {
        FileManagerStore {
            entries: Default::default(),
            partition: None,
            creator: None,
        }
    }

    fn get_view(
        &self,
        id: &Uuid,
        token: &FileTokenCheck,
        origin: &ImmutableOrigin,
    ) -> Result<BlobView, BlobURLStoreError> {
        let entries = self.entries.read();
        let entry = entries.get(id).ok_or(BlobURLStoreError::InvalidFileID)?;
        if entry.origin != *origin || entry.partition != self.partition {
            return Err(BlobURLStoreError::InvalidOrigin);
        }
        match token {
            FileTokenCheck::NotRequired => Ok(entry.file.clone()),
            FileTokenCheck::Required(token) if entry.outstanding_tokens.contains(token) => {
                Ok(entry.file.clone())
            },
            _ => Err(BlobURLStoreError::InvalidFileID),
        }
    }

    fn invalidate_token(&self, token: &FileTokenCheck, id: &Uuid) {
        let FileTokenCheck::Required(token) = token else {
            return;
        };
        let mut entries = self.entries.write();
        if let Some(entry) = entries.get_mut(id) {
            entry.outstanding_tokens.remove(token);
            if entry.unused() {
                entries.remove(id);
            }
        }
    }

    fn get_token_for_file(&self, id: &Uuid, origin: &ImmutableOrigin) -> FileTokenCheck {
        let mut entries = self.entries.write();
        let Some(entry) = entries.get_mut(id) else {
            return FileTokenCheck::ShouldFail;
        };
        if &entry.origin != origin || entry.partition != self.partition || !entry.is_valid_url {
            return FileTokenCheck::ShouldFail;
        }
        let token = Uuid::new_v4();
        entry.outstanding_tokens.insert(token);
        FileTokenCheck::Required(token)
    }

    /// A previously claimed URL stays usable after revokeObjectURL until its last claim is released.
    fn refresh_token(&self, id: &Uuid, previous: &Uuid) -> Option<Uuid> {
        let mut entries = self.entries.write();
        let entry = entries.get_mut(id)?;
        if !entry.outstanding_tokens.contains(previous) {
            return None;
        }
        let token = Uuid::new_v4();
        entry.outstanding_tokens.insert(token);
        Some(token)
    }

    fn insert(&self, id: Uuid, origin: ImmutableOrigin, file: BlobView, valid: bool) -> bool {
        use std::collections::hash_map::Entry;
        if let Entry::Vacant(slot) = self.entries.write().entry(id) {
            slot.insert(FileStoreEntry {
                origin,
                creator: self.creator,
                partition: self.partition.clone(),
                file,
                held: true,
                is_valid_url: valid,
                outstanding_tokens: Default::default(),
            });
            return true;
        }
        false
    }

    fn add_sliced_url_entry(
        &self,
        parent_id: Uuid,
        pos: RelativePos,
        sender: GenericSender<Result<Uuid, BlobURLStoreError>>,
        origin: ImmutableOrigin,
    ) {
        let result = self
            .get_view(&parent_id, &FileTokenCheck::NotRequired, &origin)
            .and_then(|parent| {
                let id = Uuid::new_v4();
                self.insert(id, origin, parent.slice(pos), true)
                    .then_some(id)
                    .ok_or(BlobURLStoreError::InvalidEntry)
            });
        let inserted = result.as_ref().ok().copied();
        if sender.send(result).is_err() &&
            let Some(id) = inserted
        {
            self.entries.write().remove(&id);
        }
    }

    async fn select_files(
        &self,
        control_id: EmbedderControlId,
        token: embedder_traits::FileSelectionToken,
        origin: ImmutableOrigin,
        embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    ) -> EmbedderControlResponse {
        let (sender, receiver) = tokio::sync::oneshot::channel();

        embedder_proxy.send(NetToEmbedderMsg::SelectFiles(
            control_id,
            token,
            origin.clone(),
            sender,
        ));

        let selection = match receiver.await {
            Ok(Some(result)) => result,
            Ok(None) => {
                return EmbedderControlResponse::FilePicker(None);
            },
            Err(error) => {
                warn!("Failed to receive files from embedder ({:?}).", error);
                return EmbedderControlResponse::FilePicker(None);
            },
        };

        let mut files = Vec::new();
        let mut failed = false;
        for path in selection.paths {
            if !selection.active.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            if let Err(error) = self.create_entries(&path, origin.clone(), &mut files) {
                failed = true;
                warn!("Failed to create entries for selected path: {error:?}");
            }
        }

        // From <https://w3c.github.io/webdriver/#dfn-element-send-keys>:
        //
        // > Step 8.5: Verify that each file given by the user exists. If any do not,
        // > return error with error code invalid argument.
        //
        // WebDriver expects that if any of the files isn't found we don't select any files.
        let revoked = !selection.active.load(std::sync::atomic::Ordering::Acquire);
        if failed || revoked {
            let mut entries = self.entries.write();
            for file in &files {
                entries.remove(&file.id);
            }
            if revoked {
                return EmbedderControlResponse::FilePicker(None);
            }
            return EmbedderControlResponse::FilePicker(Some(Vec::new()));
        }

        EmbedderControlResponse::FilePicker(Some(files))
    }

    /// Appends the entries for `path`, expanding a directory into its files.
    ///
    /// <https://wicg.github.io/entries-api/#html-forms>
    fn create_entries(
        &self,
        path: &Path,
        origin: ImmutableOrigin,
        files: &mut Vec<SelectedFile>,
    ) -> Result<(), FileManagerThreadError> {
        use net_traits::filemanager_thread::FileManagerThreadError::FileSystemError;
        if !path.is_dir() {
            // A directly chosen symlink names an explicit file grant. Record its
            // resolved parent and target while preserving the user-visible name.
            let target = path
                .canonicalize()
                .map_err(|_| FileSystemError("Could not resolve selected file".into()))?;
            let parent = target
                .parent()
                .ok_or_else(|| FileSystemError("Invalid file path".into()))?;
            let target_name = target
                .file_name()
                .ok_or_else(|| FileSystemError("Missing file name".into()))?;
            let name = path
                .file_name()
                .ok_or_else(|| FileSystemError("Missing file name".into()))?;
            let directory =
                cap_std::fs::Dir::open_ambient_dir(parent, cap_std::ambient_authority())
                    .map_err(|_| FileSystemError("Could not open selected directory".into()))?;
            files.push(self.create_entry(
                Arc::new(directory),
                Path::new(target_name),
                Path::new(name),
                origin,
                None,
            )?);
            return Ok(());
        }
        let root_name = path
            .file_name()
            .ok_or_else(|| FileSystemError("Invalid directory name".into()))?;
        let directory = Arc::new(
            cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority())
                .map_err(|_| FileSystemError("Could not open selected directory".into()))?,
        );
        for entry in WalkDir::new(path) {
            let entry =
                entry.map_err(|_| FileSystemError("Could not read selected directory".into()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(path)
                .map_err(|_| FileSystemError("Invalid directory entry".into()))?;
            let display_path = Path::new(root_name)
                .join(relative)
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            files.push(self.create_entry(
                directory.clone(),
                relative,
                Path::new(entry.file_name()),
                origin.clone(),
                Some(display_path),
            )?);
        }
        Ok(())
    }

    fn create_entry(
        &self,
        directory: Arc<cap_std::fs::Dir>,
        relative: &Path,
        filename_path: &Path,
        origin: ImmutableOrigin,
        relative_path: Option<String>,
    ) -> Result<SelectedFile, FileManagerThreadError> {
        use net_traits::filemanager_thread::FileManagerThreadError::FileSystemError;
        let metadata = FileMetaData::capture(directory, relative)
            .map_err(|_| FileSystemError("Could not open selected file".into()))?;
        let file_size = metadata.size;
        let modified = metadata.modified;
        let view = BlobView {
            backing: Arc::new(BlobBacking::File(metadata)),
            bytes: 0..file_size,
        };
        let id = Uuid::new_v4();
        if !self.insert(id, origin, view, false) {
            return Err(FileSystemError("Could not register file".into()));
        }
        let type_string = mime_guess::from_path(filename_path)
            .first_raw()
            .unwrap_or("")
            .to_owned();
        Ok(SelectedFile {
            id,
            filename: filename_path.to_path_buf(),
            modified,
            size: file_size,
            type_string,
            relative_path,
        })
    }

    async fn try_read_file(
        &self,
        sender: &GenericCallback<FileManagerResult<ReadFileProgress>>,
        id: Uuid,
        origin: ImmutableOrigin,
    ) -> Result<(), BlobURLStoreError> {
        let view = self.get_view(&id, &FileTokenCheck::NotRequired, &origin)?;
        match view.backing.as_ref() {
            BlobBacking::Memory(buf) => {
                let bytes = buf
                    .bytes
                    .get(view.bytes.start as usize..view.bytes.end as usize)
                    .ok_or(BlobURLStoreError::InvalidEntry)?;
                let data = BlobBuf {
                    filename: None,
                    type_string: buf.type_string.clone(),
                    size: view.len(),
                    bytes: bytes.to_vec(),
                };
                let _ = sender.send(Ok(ReadFileProgress::Meta(data)));
            },
            BlobBacking::File(metadata) => {
                let mut file = tokio::fs::File::from_std(metadata.open()?);
                file.seek(SeekFrom::Start(view.bytes.start))
                    .await
                    .map_err(|_| BlobURLStoreError::InvalidEntry)?;
                let mut file = file.take(view.len());
                let mut remaining = view.len();
                let mut first = true;
                loop {
                    let mut bytes = vec![0; remaining.min(FILE_CHUNK_SIZE as u64) as usize];
                    let read = file
                        .read(&mut bytes)
                        .await
                        .map_err(|_| BlobURLStoreError::InvalidEntry)?;
                    if read == 0 && remaining != 0 {
                        return Err(BlobURLStoreError::InvalidEntry);
                    }
                    bytes.truncate(read);
                    let progress = if first {
                        ReadFileProgress::Meta(BlobBuf {
                            filename: metadata
                                .path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .map(str::to_owned),
                            type_string: mime_guess::from_path(&metadata.path)
                                .first_raw()
                                .unwrap_or("")
                                .to_owned(),
                            size: view.len(),
                            bytes,
                        })
                    } else {
                        ReadFileProgress::Partial(bytes)
                    };
                    if sender.send(Ok(progress)).is_err() {
                        return Ok(());
                    }
                    remaining -= read as u64;
                    if remaining == 0 {
                        break;
                    }
                    first = false;
                }
            },
        }
        let _ = sender.send(Ok(ReadFileProgress::EOF));
        Ok(())
    }

    fn dec_ref(&self, id: &Uuid, origin: &ImmutableOrigin) -> Result<(), BlobURLStoreError> {
        let mut entries = self.entries.write();
        let entry = entries
            .get_mut(id)
            .ok_or(BlobURLStoreError::InvalidFileID)?;
        if entry.origin != *origin || entry.partition != self.partition {
            return Err(BlobURLStoreError::InvalidOrigin);
        }
        if !entry.held {
            return Err(BlobURLStoreError::InvalidFileID);
        }
        entry.held = false;
        if entry.unused() {
            entries.remove(id);
        }
        Ok(())
    }

    fn promote_memory(&self, id: Uuid, buf: BlobBuf, valid: bool, origin: ImmutableOrigin) {
        let size = buf.bytes.len() as u64;
        if size != buf.size {
            return;
        }
        let view = BlobView {
            backing: Arc::new(BlobBacking::Memory(buf)),
            bytes: 0..size,
        };
        self.insert(id, origin, view, valid);
    }

    fn set_blob_url_validity(
        &self,
        validity: bool,
        id: &Uuid,
        origin: &ImmutableOrigin,
    ) -> Result<(), BlobURLStoreError> {
        let mut entries = self.entries.write();
        let entry = entries
            .get_mut(id)
            .ok_or(BlobURLStoreError::InvalidFileID)?;
        if entry.origin != *origin || entry.partition != self.partition {
            return Err(BlobURLStoreError::InvalidOrigin);
        }
        entry.is_valid_url = validity;
        if entry.unused() {
            entries.remove(id);
        }
        Ok(())
    }
}

fn set_blob_response_headers(
    headers: &mut HeaderMap,
    content_length: u64,
    mime: Mime,
    content_range: Option<ContentRange>,
) {
    headers.typed_insert(ContentLength(content_length));
    if let Some(content_range) = content_range {
        headers.typed_insert(content_range);
    }
    headers.typed_insert(ContentType::from(mime));
}

#[cfg(test)]
mod file_view_tests {
    use servo_url::ServoUrl;

    use super::*;

    fn origin() -> ImmutableOrigin {
        ServoUrl::parse("https://file.example").unwrap().origin()
    }

    fn buffer(bytes: &[u8]) -> BlobBuf {
        BlobBuf {
            bytes: bytes.to_vec(),
            size: bytes.len() as u64,
            type_string: "application/octet-stream".into(),
            filename: None,
        }
    }

    fn read(store: &FileManagerStore, id: Uuid) -> (Vec<u8>, u64) {
        let (tx, rx) = std::sync::mpsc::channel();
        let callback = GenericCallback::<FileManagerResult<ReadFileProgress>>::new(move |reply| {
            tx.send(reply.unwrap().unwrap()).unwrap();
        })
        .unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(store.try_read_file(&callback, id, origin()))
            .unwrap();
        let mut bytes = Vec::new();
        let mut size = None;
        loop {
            match rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap() {
                ReadFileProgress::Meta(buf) => {
                    assert!(size.is_none());
                    size = Some(buf.size);
                    bytes.extend(buf.bytes);
                },
                ReadFileProgress::Partial(chunk) => bytes.extend(chunk),
                ReadFileProgress::EOF => return (bytes, size.unwrap()),
            }
        }
    }

    fn sliced(store: &FileManagerStore, id: Uuid, start: i64, end: Option<i64>) -> Uuid {
        let (tx, rx) = servo_base::generic_channel::channel().unwrap();
        store.add_sliced_url_entry(id, RelativePos::from_opts(Some(start), end), tx, origin());
        rx.recv().unwrap().unwrap()
    }

    #[test]
    fn nested_blob_slices_bound_memory_and_disk_reads() {
        let store = FileManagerStore::new();
        let data: Vec<_> = (0..FILE_CHUNK_SIZE * 3).map(|n| (n % 251) as u8).collect();
        let mem = Uuid::new_v4();
        store.promote_memory(mem, buffer(&data), true, origin());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.bin");
        std::fs::write(&path, &data).unwrap();
        let mut selected = Vec::new();
        store
            .create_entries(&path, origin(), &mut selected)
            .unwrap();
        let file = selected[0].id;
        for parent in [file, mem] {
            let middle = sliced(&store, parent, 1, Some((FILE_CHUNK_SIZE + 9) as i64));
            let tail = sliced(&store, middle, -8, None);
            assert_eq!(
                read(&store, tail),
                (data[FILE_CHUNK_SIZE + 1..FILE_CHUNK_SIZE + 9].to_vec(), 8)
            );
            assert_eq!(
                read(&store, middle),
                (
                    data[1..FILE_CHUNK_SIZE + 9].to_vec(),
                    (FILE_CHUNK_SIZE + 8) as u64
                )
            );
            let empty = sliced(&store, tail, i64::MAX, Some(i64::MIN));
            assert_eq!(read(&store, empty), (vec![], 0));
            let token = store.get_token_for_file(&tail, &origin());
            store
                .set_blob_url_validity(false, &tail, &origin())
                .unwrap();
            assert!(matches!(
                store.get_token_for_file(&tail, &origin()),
                FileTokenCheck::ShouldFail
            ));
            let FileTokenCheck::Required(previous) = token else {
                panic!("expected a claim");
            };
            assert!(store.refresh_token(&middle, &previous).is_none());
            let copy = store.refresh_token(&tail, &previous).unwrap();
            store.invalidate_token(&FileTokenCheck::Required(copy), &tail);
            assert!(store.refresh_token(&tail, &copy).is_none());
            assert!(store.get_view(&tail, &token, &origin()).is_ok());
            assert!(store.get_view(&middle, &token, &origin()).is_err());
            store.dec_ref(&tail, &origin()).unwrap();
            store.invalidate_token(&token, &tail);
            assert!(store.get_view(&tail, &token, &origin()).is_err());
        }
    }

    #[test]
    fn blob_promotions_preserve_the_original_owner_and_bytes() {
        let store = FileManagerStore::new();
        let id = Uuid::new_v4();
        let mut bad = buffer(b"sample");
        bad.size = u64::MAX;
        store.promote_memory(id, bad, true, origin());
        assert!(store.entries.read().is_empty());
        store.promote_memory(id, buffer(b"kept"), true, origin());
        let other = ServoUrl::parse("https://other.example").unwrap().origin();
        store.promote_memory(id, buffer(b"ignored"), true, other.clone());
        assert!(
            store
                .get_view(&id, &FileTokenCheck::NotRequired, &other)
                .is_err()
        );
        assert_eq!(read(&store, id), (b"kept".to_vec(), 4));
    }

    #[test]
    fn directory_selection_remains_bound_to_its_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("chosen");
        let moved = tmp.path().join("moved");
        std::fs::create_dir_all(root.join("child")).unwrap();
        std::fs::write(root.join("child/sample"), b"selected").unwrap();
        let store = FileManagerStore::new();
        let mut selected = vec![];
        store
            .create_entries(&root, origin(), &mut selected)
            .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(
            selected[0].relative_path.as_deref(),
            Some("chosen/child/sample")
        );
        std::fs::rename(&root, &moved).unwrap();
        std::fs::create_dir_all(root.join("child")).unwrap();
        std::fs::write(root.join("child/sample"), b"external").unwrap();
        let id = selected[0].id;
        assert_eq!(read(&store, id), (b"selected".to_vec(), 8));
        #[cfg(unix)]
        {
            std::fs::rename(moved.join("child"), moved.join("before")).unwrap();
            std::os::unix::fs::symlink(root.join("child"), moved.join("child")).unwrap();
            let view = store
                .get_view(&id, &FileTokenCheck::NotRequired, &origin())
                .unwrap();
            let BlobBacking::File(meta) = view.backing.as_ref() else {
                panic!("expected file");
            };
            assert!(meta.open().is_err());
        }
    }

    #[test]
    fn changed_file_is_rejected_before_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample");
        std::fs::write(&path, b"first").unwrap();
        let store = FileManagerStore::new();
        let mut selected = Vec::new();
        store
            .create_entries(&path, origin(), &mut selected)
            .unwrap();
        let id = selected[0].id;
        std::fs::write(&path, b"different length").unwrap();
        let view = store
            .get_view(&id, &FileTokenCheck::NotRequired, &origin())
            .unwrap();
        let BlobBacking::File(meta) = view.backing.as_ref() else {
            panic!("expected file");
        };
        assert!(meta.open().is_err());
    }
}
