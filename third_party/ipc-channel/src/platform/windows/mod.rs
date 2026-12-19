// Copyright 2016 The Servo Project Developers. See the COPYRIGHT
// file at the top-level directory of this distribution.
//
// Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.
use crate::ipc::IpcMessage;
use postcard;
use serde_core;
use thiserror::Error;

use std::{
    cell::RefCell,
    cmp::PartialEq,
    convert::TryInto,
    env,
    ffi::CString,
    fmt, io,
    marker::{Send, Sync},
    mem,
    ops::{Deref, DerefMut, RangeFrom},
    ptr, slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock,
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;
use windows::{
    core::{Error as WinError, HRESULT, PCSTR},
    Win32::{
        Foundation::{
            CloseHandle, CompareObjectHandles, DuplicateHandle, GetLastError,
            DUPLICATE_CLOSE_SOURCE, DUPLICATE_HANDLE_OPTIONS, DUPLICATE_SAME_ACCESS,
            ERROR_BROKEN_PIPE, ERROR_INVALID_DATA, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING,
            ERROR_NOT_FOUND, ERROR_NO_DATA, ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED,
            ERROR_TIMEOUT, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT, WIN32_ERROR,
        },
        Storage::FileSystem::{
            CreateFileA, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED,
            FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_MODE, OPEN_EXISTING,
            PIPE_ACCESS_DUPLEX,
        },
        System::{
            Memory::{
                CreateFileMappingA, MapViewOfFile, UnmapViewOfFile, VirtualQuery,
                FILE_MAP_ALL_ACCESS, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS,
                MEM_COMMIT, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
                PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
                SEC_COMMIT,
            },
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeA, GetNamedPipeServerProcessId,
                PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
            },
            Threading::{
                CreateEventA, GetCurrentProcess, OpenProcess, ResetEvent, INFINITE,
                PROCESS_DUP_HANDLE,
            },
            IO::{
                CancelIoEx, CreateIoCompletionPort, GetOverlappedResult, GetOverlappedResultEx,
                GetQueuedCompletionStatus, OVERLAPPED,
            },
        },
    },
};

mod aliased_cell;

use self::aliased_cell::AliasedCell;

#[cfg(test)]
mod tests;

#[derive(Debug, Error)]
pub enum OsTrySelectError {
    #[error("Error in IO: {0}.")]
    IoError(#[from] WinIpcError),
    #[error("No messages were received and no disconnections occurred.")]
    Empty,
}

static CURRENT_PROCESS_ID: LazyLock<u32> = LazyLock::new(std::process::id);
static CURRENT_PROCESS_HANDLE: LazyLock<WinHandle> =
    LazyLock::new(|| WinHandle::new(unsafe { GetCurrentProcess() }));

// Added to overcome build error where Box<OVERLAPPED> was used and
// struct had a trait of #[derive(Debug)].  Adding NoDebug<> overrode the Debug() trait.
// e.g. - NoDebug<Box<OVERLAPPED>>,
struct NoDebug<T>(T);

impl<T> Deref for NoDebug<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for NoDebug<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T> fmt::Debug for NoDebug<T> {
    fn fmt(&self, _f: &mut fmt::Formatter) -> fmt::Result {
        Ok(())
    }
}

static DEBUG_TRACE_ENABLED: LazyLock<bool> =
    LazyLock::new(|| env::var_os("IPC_CHANNEL_WIN_DEBUG_TRACE").is_some());

/// Debug macro to better track what's going on in case of errors.
macro_rules! win32_trace {
    ($($rest:tt)*) => {
        if cfg!(feature = "win32-trace") {
            if *DEBUG_TRACE_ENABLED { println!($($rest)*); }
        }
    }
}

/// When we create the pipe, how big of a write buffer do we specify?
///
/// This is reserved in the nonpaged pool.  The fragment size is the
/// max we can write to the pipe without fragmentation, and the
/// buffer size is what we tell the pipe it is, so we have room
/// for out of band data etc.
const MAX_FRAGMENT_SIZE: usize = 64 * 1024;

/// Largest timeout accepted by `GetOverlappedResultEx` / `CancelIoEx` paths.
/// `u32::MAX` is the Windows `INFINITE` sentinel, so keep the timeout finite.
const MAX_TIMEOUT_MS: u32 = u32::MAX - 1;

/// Size of the pipe's write buffer, with excess room for the header.
const PIPE_BUFFER_SIZE: usize = MAX_FRAGMENT_SIZE + 4 * 1024;

pub fn channel() -> Result<(OsIpcSender, OsIpcReceiver), WinError> {
    let pipe_id = make_pipe_id();
    let pipe_name = make_pipe_name(&pipe_id);

    let receiver = OsIpcReceiver::new_named(&pipe_name)?;
    let sender = OsIpcSender::connect_named(&pipe_name)?;

    Ok((sender, receiver))
}

/// Unify the creation of sender and receiver duplex pipes to allow for either to be spawned first.
/// Requires the use of a duplex and therefore lets both sides read and write.
unsafe fn create_duplex(pipe_name: &CString) -> Result<HANDLE, WinError> {
    CreateFileA(
        PCSTR::from_raw(pipe_name.as_ptr() as *const u8),
        FILE_GENERIC_WRITE.0 | FILE_GENERIC_READ.0,
        FILE_SHARE_MODE(0),
        None, // lpSecurityAttributes
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
        None,
    )
    .or_else(|_| {
        CreateNamedPipeA(
            PCSTR::from_raw(pipe_name.as_ptr() as *const u8),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
            // 1 max instance of this pipe
            1,
            // out/in buffer sizes
            0,
            PIPE_BUFFER_SIZE as u32,
            0, // default timeout for WaitNamedPipe (0 == 50ms as default)
            None,
        )
    })
}

struct MessageHeader {
    data_len: u32,
    oob_len: u32,
}

impl MessageHeader {
    fn total_message_bytes_needed(&self) -> usize {
        mem::size_of::<MessageHeader>() + self.data_len as usize + self.oob_len as usize
    }
}

/// Build one in-band frame with the serialized OOB payload as its trailing
/// bytes.
///
/// Progress-based remote-handle cleanup in `WriteStepFailure::after_write`
/// relies on this layout: a confirmed short write cannot have delivered the
/// complete OOB payload, so sender-created remote handles are safe to release.
fn build_in_band_frame(header: &MessageHeader, data: &[u8], oob_data: &[u8]) -> Vec<u8> {
    debug_assert_eq!(header.data_len as usize, data.len());
    debug_assert_eq!(header.oob_len as usize, oob_data.len());
    let full_in_band_len = header.total_message_bytes_needed();
    assert!(full_in_band_len <= PIPE_BUFFER_SIZE);
    let mut full_message = Vec::<u8>::with_capacity(full_in_band_len);

    let header_bytes = unsafe {
        slice::from_raw_parts(
            header as *const _ as *const u8,
            mem::size_of_val(header),
        )
    };
    full_message.extend_from_slice(header_bytes);
    full_message.extend_from_slice(data);
    full_message.extend_from_slice(oob_data);
    assert_eq!(full_message.len(), full_in_band_len);
    full_message
}

struct Message<'data> {
    data_len: usize,
    oob_len: usize,
    bytes: &'data [u8],
}

fn invalid_message(message: &'static str) -> WinIpcError {
    WinIpcError::WinError(WinError::new(
        HRESULT::from_win32(ERROR_INVALID_DATA.0),
        message,
    ))
}

/// Reject oversized outgoing messages before writing any header or transferring
/// handles, matching the receiver's MAX_MESSAGE_SIZE check. Without this,
/// an honest oversized send could write the in-band header and then block on
/// the big-data helper pipe after the receiver rejects the message.
fn validate_outgoing_message_size(len: usize) -> Result<(), WinIpcError> {
    if len > crate::MAX_MESSAGE_SIZE {
        return Err(invalid_message("IPC message exceeds the maximum size"));
    }
    Ok(())
}

fn ensure_send_deadline(deadline: Option<Instant>) -> Result<(), WinIpcError> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(WinError::new(
            HRESULT::from_win32(WAIT_TIMEOUT.0),
            "IPC send deadline elapsed",
        )
        .into());
    }
    Ok(())
}

/// Extract the Win32 error code from a `windows` error created from a Win32
/// failure (`HRESULT_FROM_WIN32`), or a plain positive Win32 error code.
fn win32_error_code(error: &WinError) -> Option<u32> {
    if let Some(error) = WIN32_ERROR::from_error(error) {
        Some(error.0)
    } else {
        let raw = error.code().0 as u32;
        (raw > 0 && raw <= u16::MAX as u32).then_some(raw)
    }
}

/// Timeout-like Win32 errors that high-level callers must observe as
/// `io::ErrorKind::TimedOut`, including the cancellation completion produced
/// when a send deadline cancels an overlapped write.
fn is_timeout_win32_error(error: &WinError) -> bool {
    matches!(
        win32_error_code(error),
        Some(code)
            if code == WAIT_TIMEOUT.0
                || code == ERROR_TIMEOUT.0
                || code == ERROR_OPERATION_ABORTED.0
    )
}

/// Validate the peer-supplied message header before waiting for or copying the
/// declared payload. In-band frames are bounded by `PIPE_BUFFER_SIZE`: larger
/// payloads are always sent through the big-data helper channel, so a peer
/// cannot force a large in-band allocation or OOB parse from a tiny header.
fn message_total_len(bytes: &[u8]) -> Result<Option<usize>, WinIpcError> {
    if bytes.len() < mem::size_of::<MessageHeader>() {
        return Ok(None);
    }
    unsafe {
        let header = ptr::read_unaligned(bytes.as_ptr() as *const MessageHeader);
        let total = (mem::size_of::<MessageHeader>() as u64)
            .checked_add(header.data_len as u64)
            .and_then(|total| total.checked_add(header.oob_len as u64))
            .filter(|total| *total <= PIPE_BUFFER_SIZE as u64)
            .ok_or_else(|| invalid_message("IPC in-band message exceeds the pipe buffer size"))?;
        Ok(Some(total as usize))
    }
}

impl<'data> Message<'data> {
    fn from_bytes(bytes: &'data [u8]) -> Option<Message<'data>> {
        if bytes.len() < mem::size_of::<MessageHeader>() {
            return None;
        }

        unsafe {
            let header = ptr::read_unaligned(bytes.as_ptr() as *const MessageHeader);
            let needed = (mem::size_of::<MessageHeader>())
                .checked_add(header.data_len as usize)?
                .checked_add(header.oob_len as usize)?;
            if bytes.len() < needed {
                return None;
            }

            Some(Message {
                data_len: header.data_len as usize,
                oob_len: header.oob_len as usize,
                bytes: &bytes[0..needed],
            })
        }
    }

    fn data(&self) -> &[u8] {
        &self.bytes
            [mem::size_of::<MessageHeader>()..(mem::size_of::<MessageHeader>() + self.data_len)]
    }

    fn oob_bytes(&self) -> &[u8] {
        &self.bytes[(mem::size_of::<MessageHeader>() + self.data_len)..]
    }

    fn oob_data(&self) -> Result<Option<OutOfBandMessage>, WinIpcError> {
        if self.oob_len > 0 {
            let mut oob = postcard::from_bytes::<OutOfBandMessage>(self.oob_bytes())
                .map_err(|_| invalid_message("invalid IPC out-of-band data"))?;
            if let Err(e) = oob.recover_handles() {
                win32_trace!("Failed to recover handles: {:?}", e);
                return Err(e.into());
            }
            Ok(Some(oob))
        } else {
            Ok(None)
        }
    }

    fn size(&self) -> usize {
        mem::size_of::<MessageHeader>() + self.data_len + self.oob_len
    }

    fn into_pending_message(&self) -> Result<PendingMessage, WinIpcError> {
        let mut channels: Vec<OsOpaqueIpcChannel> = vec![];
        let mut shmems: Vec<OsIpcSharedMemory> = vec![];
        let mut big_data = None;
        let data = if self.data_len == 0 {
            Vec::new()
        } else {
            self.data().to_vec()
        };

        if let Some(oob) = self.oob_data()? {
            win32_trace!(
                "msg with total {} bytes, {} channels, {} shmems, big data handle {:?}",
                self.data_len,
                oob.channel_handles.len(),
                oob.shmem_handles.len(),
                oob.big_data_receiver_handle
            );

            // Take ownership of every recovered handle before any fallible work
            // so every error path closes the recovered handles.
            let channel_handles: Vec<WinHandle> = oob
                .channel_handles
                .into_iter()
                .map(|handle| WinHandle::new(HANDLE(handle as _)))
                .collect();
            let shmem_handles: Vec<(WinHandle, u64)> = oob
                .shmem_handles
                .into_iter()
                .map(|(handle, size)| (WinHandle::new(HANDLE(handle as _)), size))
                .collect();
            let big_data_handle = oob
                .big_data_receiver_handle
                .map(|(handle, size)| (WinHandle::new(HANDLE(handle as _)), size));

            // Shared memory and big-data sizes are peer-controlled. Reject zero
            // and oversized lengths before mapping or allocating any buffer.
            let mut shmem_sizes = Vec::with_capacity(shmem_handles.len());
            for (_, size) in &shmem_handles {
                let size = usize::try_from(*size)
                    .ok()
                    .filter(|size| *size > 0 && *size < u32::MAX as usize)
                    .ok_or_else(|| invalid_message("IPC shared memory region size is out of range"))?;
                shmem_sizes.push(size);
            }
            let big_data_size = match &big_data_handle {
                Some((_, size)) => Some(
                    usize::try_from(*size)
                        .ok()
                        .filter(|size| *size <= crate::MAX_MESSAGE_SIZE)
                        .ok_or_else(|| {
                            invalid_message("IPC big-data message exceeds the maximum size")
                        })?,
                ),
                None => None,
            };

            for handle in channel_handles {
                channels.push(OsOpaqueIpcChannel::new(handle));
            }

            for ((handle, _), size) in shmem_handles.into_iter().zip(shmem_sizes) {
                shmems.push(OsIpcSharedMemory::from_handle(handle, size)?);
            }

            if let (Some((handle, _)), Some(size)) = (big_data_handle, big_data_size) {
                big_data = Some(PendingBigData {
                    receiver: OsIpcReceiver::from_handle(handle),
                    size,
                });
            }
        }

        Ok(PendingMessage {
            message_size: self.size(),
            data,
            channels,
            shmems,
            big_data,
        })
    }
}

/// If we have any channel handles or shmem segments, then we'll send an
/// OutOfBandMessage after the data message.
///
/// This includes the receiver's process ID, which the receiver checks to
/// make sure that the message was originally sent to it, and was not sitting
/// in another channel's buffer when that channel got transferred to another
/// process.  On Windows, we duplicate handles on the sender side to a specific
/// receiver.  If the wrong receiver gets it, those handles are not valid.
/// These handles are recovered by the `recover_handles` method.
#[derive(Debug)]
struct OutOfBandMessage {
    target_process_id: u32,
    channel_handles: Vec<isize>,
    shmem_handles: Vec<(isize, u64)>, // handle and size
    big_data_receiver_handle: Option<(isize, u64)>, // handle and size
}

impl OutOfBandMessage {
    fn new(target_id: u32) -> OutOfBandMessage {
        OutOfBandMessage {
            target_process_id: target_id,
            channel_handles: vec![],
            shmem_handles: vec![],
            big_data_receiver_handle: None,
        }
    }

    fn needs_to_be_sent(&self) -> bool {
        !self.channel_handles.is_empty()
            || !self.shmem_handles.is_empty()
            || self.big_data_receiver_handle.is_some()
    }

    /// Recover handles that are no longer valid in the current process via duplication.
    /// Duplicates the handle from the target process to the current process.
    fn recover_handles(&mut self) -> Result<(), WinError> {
        // Handles are transferred into the target process by the sender. The
        // receiver duplicates them into its own process and owns only those
        // duplicates; the peer-supplied source handle values are untrusted and
        // must not be closed here. Passing DUPLICATE_CLOSE_SOURCE would let a
        // malicious peer close arbitrary handles in the receiving process (or
        // in any process it can open), so source handles are left untouched.
        let target_process = if self.target_process_id == *CURRENT_PROCESS_ID {
            WinHandle::new(CURRENT_PROCESS_HANDLE.as_raw())
        } else {
            WinHandle::new(unsafe {
                OpenProcess(PROCESS_DUP_HANDLE, false, self.target_process_id)?
            })
        };

        // Keep every duplicated handle owned until all of them succeed so an
        // error closes the earlier duplicates instead of leaking them. Stop at
        // the first failure: peer-supplied OOB data can list many handles, and
        // continuing would let a malformed message force one DuplicateHandle
        // call per entry (CPU DoS).
        let mut recovered: Vec<WinHandle> = Vec::new();

        // Duplicate channel handles.
        for handle in &mut self.channel_handles {
            let new_handle = duplicate_handle_from(target_process.as_raw(), HANDLE(*handle as _))?;
            *handle = new_handle.as_raw().0 as isize;
            recovered.push(new_handle);
        }

        // Duplicate any shmem handles.
        for (handle, _) in &mut self.shmem_handles {
            let new_handle = duplicate_handle_from(target_process.as_raw(), HANDLE(*handle as _))?;
            *handle = new_handle.as_raw().0 as isize;
            recovered.push(new_handle);
        }

        // Duplicate any big data receivers.
        if let Some((handle, _)) = &mut self.big_data_receiver_handle {
            let new_handle = duplicate_handle_from(target_process.as_raw(), HANDLE(*handle as _))?;
            *handle = new_handle.as_raw().0 as isize;
            recovered.push(new_handle);
        }

        // On success ownership transfers to the raw handle fields; the caller
        // wraps them in `WinHandle` before any further fallible work.
        for handle in &mut recovered {
            handle.take_raw();
        }
        Ok(())
    }
}

fn duplicate_handle_from(source_process: HANDLE, handle: HANDLE) -> Result<WinHandle, WinError> {
    unsafe {
        let mut new_handle = INVALID_HANDLE_VALUE;
        DuplicateHandle(
            source_process,
            handle,
            GetCurrentProcess(),
            &mut new_handle,
            0,
            false,
            // Do not pass DUPLICATE_CLOSE_SOURCE: the source process and handle
            // values come from the peer-controlled OutOfBandMessage, so closing
            // the source would allow arbitrary handle closure in the receiving
            // process.
            DUPLICATE_SAME_ACCESS,
        )?;
        Ok(WinHandle::new(new_handle))
    }
}

impl serde_core::Serialize for OutOfBandMessage {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde_core::Serializer,
    {
        (
            self.target_process_id,
            &self.channel_handles,
            &self.shmem_handles,
            &self.big_data_receiver_handle,
        )
            .serialize(serializer)
    }
}

impl<'de> serde_core::Deserialize<'de> for OutOfBandMessage {
    fn deserialize<D>(deserializer: D) -> Result<OutOfBandMessage, D::Error>
    where
        D: serde_core::Deserializer<'de>,
    {
        let (target_process_id, channel_handles, shmem_handles, big_data_receiver_handle) =
            serde_core::Deserialize::deserialize(deserializer)?;
        Ok(OutOfBandMessage {
            target_process_id,
            channel_handles,
            shmem_handles,
            big_data_receiver_handle,
        })
    }
}

fn make_pipe_id() -> Uuid {
    Uuid::new_v4()
}

fn make_pipe_name(pipe_id: &Uuid) -> CString {
    CString::new(format!("\\\\.\\pipe\\rust-ipc-{}", pipe_id)).unwrap()
}

/// Duplicate a given handle from this process to the target one, passing the
/// given flags to DuplicateHandle.
///
/// Unlike win32 DuplicateHandle, this will preserve INVALID_HANDLE_VALUE (which is
/// also the pseudohandle for the current process).
fn dup_handle_to_process_with_flags(
    handle: &WinHandle,
    other_process: &WinHandle,
    flags: DUPLICATE_HANDLE_OPTIONS,
) -> Result<WinHandle, WinError> {
    if !handle.is_valid() {
        return Ok(WinHandle::invalid());
    }

    unsafe {
        let mut new_handle: HANDLE = INVALID_HANDLE_VALUE;
        DuplicateHandle(
            CURRENT_PROCESS_HANDLE.as_raw(),
            handle.as_raw(),
            other_process.as_raw(),
            &mut new_handle,
            0,
            false,
            flags,
        )
        .map(|()| WinHandle::new(new_handle))
    }
}

/// Duplicate a handle in the current process.
fn dup_handle(handle: &WinHandle) -> Result<WinHandle, WinError> {
    dup_handle_to_process(handle, &WinHandle::new(CURRENT_PROCESS_HANDLE.as_raw()))
}

/// Duplicate a handle to the target process.
fn dup_handle_to_process(
    handle: &WinHandle,
    other_process: &WinHandle,
) -> Result<WinHandle, WinError> {
    dup_handle_to_process_with_flags(handle, other_process, DUPLICATE_SAME_ACCESS)
}

/// Duplicate a handle to the target process, closing the source handle.
fn move_handle_to_process(
    handle: WinHandle,
    other_process: &WinHandle,
) -> Result<WinHandle, WinError> {
    let result = dup_handle_to_process_with_flags(
        &handle,
        other_process,
        DUPLICATE_CLOSE_SOURCE | DUPLICATE_SAME_ACCESS,
    );
    // Since the handle was moved to another process, the original is no longer valid;
    // so we probably shouldn't try to close it explicitly?
    mem::forget(handle);
    result
}

/// Remote handles duplicated into the peer process during an outgoing send.
///
/// These handles are created by the sender and only become owned by the peer
/// once the in-band header has been written successfully. If the header write
/// fails without delivering the complete frame, dropping the guard closes the
/// remote copies so repeated failed sends cannot accumulate handles in the
/// recipient process. Ownership-uncertain writes disarm the guard and leave
/// the handles in the recipient instead.
///
/// The guard owns its target-process `WinHandle` so cleanup in `Drop` never
/// depends on the relative drop order of locals in `send_until_impl`.
struct RemoteHandles {
    source_process: WinHandle,
    handles: Vec<isize>,
}

impl RemoteHandles {
    fn new(source_process: WinHandle) -> RemoteHandles {
        RemoteHandles {
            source_process,
            handles: Vec::new(),
        }
    }

    fn server_process(&self) -> &WinHandle {
        &self.source_process
    }

    fn set_source_process(&mut self, source_process: WinHandle) {
        debug_assert!(!self.source_process.is_valid());
        self.source_process = source_process;
    }

    fn track(&mut self, handle: isize) {
        self.handles.push(handle);
    }

    /// Ownership transfers to the peer through the written header.
    fn disarm(&mut self) {
        self.handles.clear();
    }

    fn release_all(&mut self) {
        for remote in self.handles.drain(..) {
            if remote == INVALID_HANDLE_VALUE.0 as isize {
                continue;
            }
            unsafe {
                // The sender created this handle in the recipient process, so
                // closing it is safe. Duplicate it back with
                // DUPLICATE_CLOSE_SOURCE to close the remote copy, then close
                // the local copy. The target process handle comes from the
                // sender itself, not from peer-supplied data.
                let mut local = INVALID_HANDLE_VALUE;
                let result = DuplicateHandle(
                    self.source_process.as_raw(),
                    HANDLE(remote as _),
                    GetCurrentProcess(),
                    &mut local,
                    0,
                    false,
                    DUPLICATE_CLOSE_SOURCE,
                );
                match result {
                    Ok(()) => {
                        if local != INVALID_HANDLE_VALUE && local.0 != ptr::null_mut() {
                            if let Err(error) = CloseHandle(local) {
                                win32_trace!(
                                    "failed to close temporary handle for released remote handle {}: {:?}",
                                    remote,
                                    error
                                );
                            }
                        }
                    },
                    Err(error) => {
                        win32_trace!(
                            "failed to release remote handle {}: {:?}",
                            remote,
                            error
                        );
                    },
                }
            }
        }
    }
}

impl Drop for RemoteHandles {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[derive(Debug)]
struct WinHandle {
    handle: HANDLE,
}

unsafe impl Send for WinHandle {}
unsafe impl Sync for WinHandle {}

impl Drop for WinHandle {
    fn drop(&mut self) {
        unsafe {
            if self.is_valid() {
                let result = CloseHandle(self.handle);
                assert!(result.is_ok() || thread::panicking());
            }
        }
    }
}

impl Default for WinHandle {
    fn default() -> WinHandle {
        WinHandle {
            handle: INVALID_HANDLE_VALUE,
        }
    }
}

impl PartialEq for WinHandle {
    fn eq(&self, other: &WinHandle) -> bool {
        unsafe { CompareObjectHandles(self.handle, other.handle).into() }
    }
}

impl WinHandle {
    fn new(handle: HANDLE) -> WinHandle {
        WinHandle { handle }
    }

    fn invalid() -> WinHandle {
        WinHandle {
            handle: INVALID_HANDLE_VALUE,
        }
    }

    fn is_valid(&self) -> bool {
        self.handle != INVALID_HANDLE_VALUE
    }

    fn as_raw(&self) -> HANDLE {
        self.handle
    }

    fn take_raw(&mut self) -> HANDLE {
        mem::replace(&mut self.handle, INVALID_HANDLE_VALUE)
    }

    fn take(&mut self) -> WinHandle {
        WinHandle::new(self.take_raw())
    }
}

/// Helper struct for all data being aliased by the kernel during async reads.
#[derive(Debug)]
struct AsyncData {
    /// File handle of the pipe on which the async operation is performed.
    handle: WinHandle,

    /// Meta-data for this async read operation, filled by the kernel.
    ///
    /// This must be on the heap, in order for its memory location --
    /// which is registered in the kernel during an async read --
    /// to remain stable even when the enclosing structure is passed around.
    ov: NoDebug<Box<Overlapped>>,

    /// Buffer for the kernel to store the results of the async read operation.
    ///
    /// The vector provided here needs to have some allocated yet unused space,
    /// i.e. `capacity()` needs to be larger than `len()`.
    /// If part of the vector is already filled, that is left in place;
    /// the new data will only be written to the unused space.
    buf: Vec<u8>,
}

#[repr(transparent)]
struct Overlapped(OVERLAPPED);

impl Drop for Overlapped {
    fn drop(&mut self) {
        unsafe {
            if !self.0.hEvent.is_invalid() {
                let result = CloseHandle(self.0.hEvent);
                assert!(result.is_ok() || thread::panicking());
            }
        }
    }
}

impl Overlapped {
    fn new(ov: OVERLAPPED) -> Self {
        Self(ov)
    }
}

fn create_overlapped() -> Result<Overlapped, WinError> {
    unsafe {
        let mut overlapped: OVERLAPPED = mem::zeroed();
        // GetOverlappedResultEx docs require a manually reset event.
        overlapped.hEvent = CreateEventA(None, true, false, None)?;
        Ok(Overlapped::new(overlapped))
    }
}

/// Outcome of cancelling an overlapped operation.
enum CancelWriteOutcome {
    /// The operation is finished and its storage may be released. `bytes` is
    /// the number of bytes transferred by the operation.
    Completed {
        result: Result<(), WinError>,
        bytes: u32,
    },
    /// Cancellation could not be confirmed; the kernel may still reference the
    /// OVERLAPPED storage (and the write buffer), so both must be leaked.
    Indeterminate,
}

/// Cancel a pending overlapped operation and report its completion status.
unsafe fn cancel_write_io(
    handle: HANDLE,
    ov: &AliasedCell<Box<Overlapped>>,
) -> CancelWriteOutcome {
    unsafe {
        let overlapped = ov.alias();
        let wait = match CancelIoEx(handle, Some(&***overlapped)) {
            Ok(()) => true,
            Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => false,
            Err(_) => return CancelWriteOutcome::Indeterminate,
        };
        let mut bytes = 0u32;
        let result = GetOverlappedResult(handle, &***overlapped, &mut bytes, wait);
        if let Err(error) = &result {
            if error.code() == ERROR_IO_INCOMPLETE.to_hresult() {
                // Completion could not be confirmed; the kernel may still
                // reference the OVERLAPPED storage and the write buffer.
                return CancelWriteOutcome::Indeterminate;
            }
        }
        CancelWriteOutcome::Completed { result, bytes }
    }
}

/// Cancel a pending overlapped operation and wait until the kernel no longer
/// references its `OVERLAPPED` storage. Returns false if completion cannot be
/// confirmed, in which case the storage must be leaked rather than freed.
unsafe fn cancel_overlapped_io(handle: HANDLE, ov: &AliasedCell<Box<Overlapped>>) -> bool {
    matches!(
        cancel_write_io(handle, ov),
        CancelWriteOutcome::Completed { .. }
    )
}

impl Deref for Overlapped {
    type Target = OVERLAPPED;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Overlapped {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Parsed in-band message whose out-of-band attachments are being received.
#[derive(Debug)]
struct PendingMessage {
    message_size: usize,
    data: Vec<u8>,
    channels: Vec<OsOpaqueIpcChannel>,
    shmems: Vec<OsIpcSharedMemory>,
    big_data: Option<PendingBigData>,
}

/// State for a big-data payload read that may span several receive calls.
#[derive(Debug)]
struct PendingBigData {
    receiver: OsIpcReceiver,
    size: usize,
}

/// Main object keeping track of a receive handle and its associated state.
///
/// Implements blocking/nonblocking reads of messages from the handle.
#[derive(Debug)]
struct MessageReader {
    /// The pipe read handle.
    ///
    /// Note: this is only set while no async read operation
    /// is currently in progress with the kernel.
    /// When an async read is in progress,
    /// it is moved into the `async` sub-structure (see below)
    /// along with the other fields used for the async operation,
    /// to make sure they all stay in sync,
    /// and nothing else can meddle with the the pipe
    /// until the operation is completed.
    handle: WinHandle,

    /// Buffer for outstanding data, that has been received but not yet processed.
    ///
    /// Note: just like `handle` above,
    /// this is only set while no async read is in progress.
    /// When an async read is in progress,
    /// the receive buffer is aliased by the kernel;
    /// so we need to temporarily move it into an `AliasedCell`,
    /// thus making it inaccessible from safe code --
    /// see `async` below.
    /// We only move it back once the kernel signals completion of the async read.
    read_buf: Vec<u8>,

    /// Data used by the kernel during an async read operation.
    ///
    /// Note: Since this field only has a value
    /// when an async read operation is in progress
    /// (i.e. has been issued to the system, and not completed yet),
    /// this also serves as an indicator of the latter.
    ///
    /// WARNING: As the kernel holds mutable aliases of this data
    /// while an async read is in progress,
    /// it is crucial that it is never accessed in user space
    /// from the moment we issue an async read in `start_read()`,
    /// until the moment we process the event
    /// signalling completion of the async read in `notify_completion()`.
    ///
    /// Since Rust's type system is not aware of the kernel aliases,
    /// the compiler cannot guarantee exclusive access the way it normally would,
    /// i.e. any access to this value is inherently unsafe!
    /// We thus wrap it in an `AliasedCell`,
    /// making sure the data is only accessible from code marked `unsafe`;
    /// and only move it out when the kernel signals that the async read is done.
    r#async: Option<AliasedCell<AsyncData>>,

    /// Token identifying the reader/receiver within an `OsIpcReceiverSet`.
    ///
    /// This is returned to callers of `OsIpcReceiverSet.add()` and `OsIpcReceiverSet.select()`.
    ///
    /// `None` if this `MessageReader` is not part of any set.
    entry_id: Option<u64>,

    /// Parsed in-band message waiting for its big-data payload.
    ///
    /// Keeping the recovered attachments and helper-pipe reader here preserves
    /// progress across timed retries instead of duplicating handles again or
    /// losing already-read payload bytes.
    pending_message: Option<Box<PendingMessage>>,
}

// We need to explicitly declare this, because of the raw pointer
// contained in the `OVERLAPPED` structure.
//
// Note: the `Send` claim is only really fulfilled
// as long as nothing can ever alias the aforementioned raw pointer.
// As explained in the documentation of the `async` field,
// this is a tricky condition (because of kernel aliasing),
// which we however need to uphold regardless of the `Send` property --
// so claiming `Send` should not introduce any additional issues.
unsafe impl Send for OsIpcReceiver {}

impl Drop for MessageReader {
    fn drop(&mut self) {
        // Before dropping the `ov` structure and read buffer,
        // make sure the kernel won't do any more async updates to them!
        self.cancel_io();
    }
}

impl MessageReader {
    fn new(handle: WinHandle) -> MessageReader {
        MessageReader {
            handle,
            read_buf: Vec::new(),
            r#async: None,
            entry_id: None,
            pending_message: None,
        }
    }

    fn take(&mut self) -> MessageReader {
        // This is currently somewhat inefficient,
        // because of the initialisation of things that won't be used.
        // Moving the data items of `MessageReader` into an enum will fix this,
        // as that way we will be able to just define a data-less `Invalid` case.
        mem::replace(self, MessageReader::new(WinHandle::invalid()))
    }

    /// Request the kernel to cancel a pending async I/O operation on this reader.
    ///
    /// Note that this only schedules the cancel request;
    /// but doesn't guarantee that the operation is done
    /// (and the buffers are no longer used by the kernel)
    /// before this method returns.
    ///
    /// A caller that wants to ensure the operation is really done,
    /// will need to wait using `fetch_async_result()`.
    /// (Or `fetch_iocp_result()` for readers in a set.)
    ///
    /// The only exception is if the kernel indicates
    /// that no operation was actually outstanding at this point.
    /// In that case, the `async` data is released immediately;
    /// and the caller should not attempt waiting for completion.
    fn issue_async_cancel(&mut self) {
        unsafe {
            let result = CancelIoEx(
                self.r#async.as_ref().unwrap().alias().handle.as_raw(),
                self.r#async
                    .as_ref()
                    .map(|a| std::ptr::addr_of!(a.alias().ov.0.deref().0)),
            );

            if let Err(error) = result {
                // A cancel operation is not expected to fail.
                // If it does, callers are not prepared for that -- so we have to bail.
                //
                // Note that we should never ignore a failed cancel,
                // since that would affect further operations;
                // and the caller definitely must not free the aliased data in that case!
                //
                // Sometimes `CancelIoEx()` fails with `ERROR_NOT_FOUND` though,
                // meaning there is actually no async operation outstanding at this point.
                // (Specifically, this is triggered by the `receiver_set_big_data()` test.)
                // Not sure why that happens -- but I *think* it should be benign...
                //
                // In that case, reap the completed operation to preserve any
                // transferred bytes before releasing the async data. If
                // completion still cannot be confirmed, keep the async data
                // owned so the caller waits for it.
                assert!(error.code() == ERROR_NOT_FOUND.to_hresult());

                let async_data = self.r#async.take().unwrap().into_inner();
                let AsyncData {
                    handle,
                    ov,
                    mut buf,
                } = async_data;
                let mut nbytes: u32 = 0;
                // No operation was outstanding, so the read may already have
                // completed; preserve any bytes it transferred into the buffer.
                let mut result =
                    GetOverlappedResult(handle.as_raw(), &***ov, &mut nbytes, false);
                if let Err(error) = &result {
                    if error.code() == ERROR_IO_INCOMPLETE.to_hresult() {
                        // The completion event is not signaled yet; wait until
                        // the kernel is done with the buffer before reusing it.
                        result = GetOverlappedResult(
                            handle.as_raw(),
                            &***ov,
                            &mut nbytes,
                            true,
                        );
                    }
                }
                if let Err(error) = &result {
                    if error.code() == ERROR_IO_INCOMPLETE.to_hresult() {
                        // Completion still cannot be confirmed; keep the async
                        // storage owned so the caller waits for completion.
                        self.r#async = Some(AliasedCell::new(AsyncData { handle, ov, buf }));
                        return;
                    }
                }
                if result.is_ok() {
                    let new_size = buf.len() + nbytes as usize;
                    assert!(new_size <= buf.capacity());
                    buf.set_len(new_size);
                }
                let _ = ResetEvent(ov.hEvent);
                self.handle = handle;
                self.read_buf = buf;
            }
        }
    }

    fn cancel_io(&mut self) {
        if self.r#async.is_some() {
            // This doesn't work for readers in a receiver set.
            // (`fetch_async_result()` would hang indefinitely.)
            // Receiver sets have to handle cancellation specially,
            // and make sure they always do that *before* dropping readers.
            assert!(self.entry_id.is_none());

            self.issue_async_cancel();

            // If there is an operation still in flight, wait for it to complete.
            //
            // This will usually fail with `ERROR_OPERATION_ABORTED`;
            // but it could also return success, or some other error,
            // if the operation actually completed in the mean time.
            // We don't really care either way --
            // we just want to be certain there is no operation in flight any more.
            if self.r#async.is_some() {
                let _ = self.fetch_async_result(BlockingMode::Blocking);
            }
        }
    }

    /// Kick off an asynchronous read.
    ///
    /// When an async read is started successfully,
    /// the receive buffer is moved out of `read_buf`
    /// into the `AliasedCell<>` in `async`,
    /// thus making it inaccessible from safe code;
    /// it will only be moved back in `notify_completion()`.
    /// (See documentation of the `read_buf` and `async` fields.)
    fn start_read(&mut self) -> Result<(), WinIpcError> {
        // Nothing needs to be done if an async read operation is already in progress.
        if self.r#async.is_some() {
            return Ok(());
        }

        win32_trace!("[$ {:?}] start_read", self.handle);

        if self.read_buf.len() == self.read_buf.capacity() {
            self.read_buf.reserve(PIPE_BUFFER_SIZE);
        }

        unsafe {
            // Temporarily extend the vector to span its entire capacity,
            // so we can safely sub-slice it for the actual read.
            let buf_len = self.read_buf.len();
            let buf_cap = self.read_buf.capacity();
            self.read_buf.set_len(buf_cap);

            // issue the read to the buffer, at the current length offset
            self.r#async = Some(AliasedCell::new(AsyncData {
                handle: self.handle.take(),
                ov: NoDebug(Box::new(create_overlapped()?)),
                buf: std::mem::take(&mut self.read_buf),
            }));
            let result = {
                let async_data = self.r#async.as_mut().unwrap().alias_mut();
                let remaining_buf = &mut async_data.buf[buf_len..];
                ReadFile(
                    async_data.handle.as_raw(),
                    Some(remaining_buf),
                    None,
                    Some(&mut ***async_data.ov.deref_mut()),
                )
            };

            // Reset the vector to only expose the already filled part.
            //
            // This means that the async read
            // will actually fill memory beyond the exposed part of the vector.
            // While this use of a vector is officially sanctioned for such cases,
            // it still feel rather icky to me...
            //
            // On the other hand, this way we make sure
            // the buffer never appears to have more valid data
            // than what is actually present,
            // which could pose a potential danger in its own right.
            // Also, it avoids the need to keep a separate state variable --
            // which would bear some risk of getting out of sync.
            self.r#async
                .as_mut()
                .unwrap()
                .alias_mut()
                .buf
                .set_len(buf_len);

            match result.as_ref().map_err(|e| e.code()) {
                // Normally, for an async operation, a call like
                // `ReadFile` would return `false`, and the error code
                // would be `ERROR_IO_PENDING`.  But in some situations,
                // `ReadFile` can complete synchronously (returns `true`).
                // Even if it does, a notification that the IO completed
                // is still sent to the IO completion port that this
                // handle is part of, meaning that we don't have to do any
                // special handling for sync-completed operations.
                Ok(_) => Ok(()),
                Err(err) => {
                    if err == ERROR_IO_PENDING.to_hresult() {
                        Ok(())
                    } else if err == ERROR_BROKEN_PIPE.to_hresult() {
                        win32_trace!("[$ {:?}] BROKEN_PIPE straight from ReadFile", self.handle);

                        let async_data = self.r#async.take().unwrap().into_inner();
                        self.handle = async_data.handle;
                        self.read_buf = async_data.buf;

                        Err(WinIpcError::ChannelClosed)
                    } else {
                        let async_data = self.r#async.take().unwrap().into_inner();
                        self.handle = async_data.handle;
                        self.read_buf = async_data.buf;

                        result.map_err(|e| e.into())
                    }
                },
            }
        }
    }

    /// Called when we receive an IO Completion Packet for this handle.
    ///
    /// During its course, this method moves `async.buf` back into `read_buf`,
    /// thus making it accessible from normal code again;
    /// so `get_message()` can extract the received messages from the buffer.
    ///
    /// Invoking this is unsafe, since calling it in error
    /// while an async read is actually still in progress in the kernel
    /// would have catastrophic effects,
    /// as the `async` data is still mutably aliased by the kernel in that case!
    /// (See documentation of the `async` field.)
    ///
    /// Also, this method relies on `async` actually having valid data,
    /// i.e. nothing should modify its constituent fields
    /// between receiving the completion notification from the kernel
    /// and invoking this method.
    unsafe fn notify_completion(
        &mut self,
        io_result: Result<(), WinError>,
    ) -> Result<(), WinIpcError> {
        win32_trace!(
            "[$ {:?}] notify_completion",
            self.r#async.as_ref().unwrap().alias().handle
        );

        // Regardless whether the kernel reported success or error,
        // it doesn't have an async read operation in flight at this point anymore.
        // (And it's safe again to access the `async` data.)
        let async_data = self.r#async.take().unwrap().into_inner();
        self.handle = async_data.handle;
        let ov = async_data.ov;
        self.read_buf = async_data.buf;

        match io_result {
            Ok(()) => {},
            Err(err) => {
                if err.code() == ERROR_BROKEN_PIPE.to_hresult() {
                    // Remote end closed the channel.
                    return Err(WinIpcError::ChannelClosed);
                }
                return Err(err.into());
            },
        }

        let nbytes = ov.InternalHigh as u32;
        let offset = ov.Anonymous.Anonymous.Offset;

        assert!(offset == 0);

        let new_size = self.read_buf.len() + nbytes as usize;
        win32_trace!(
            "nbytes: {}, offset {}, buf len {}->{}, capacity {}",
            nbytes,
            offset,
            self.read_buf.len(),
            new_size,
            self.read_buf.capacity()
        );
        assert!(new_size <= self.read_buf.capacity());
        self.read_buf.set_len(new_size);

        Ok(())
    }

    /// Attempt to conclude an already issued async read operation.
    ///
    /// If successful, the result will be ready for picking up by `get_message()`.
    ///
    /// (`get_message()` might still yield nothing though,
    /// in case only part of the message was received in this read,
    /// and further read operations are necessary to get the rest.)
    ///
    /// In non-blocking mode, this may return with `WinError:NoData`,
    /// while the async operation remains in flight.
    /// The read buffer remains unavailable in that case,
    /// since it's still aliased by the kernel.
    /// (And there is nothing new to pick up anyway.)
    /// It will only become available again
    /// when `fetch_async_result()` returns successfully upon retry.
    /// (Or the async read is aborted with `cancel_io()`.)
    fn fetch_async_result(&mut self, blocking_mode: BlockingMode) -> Result<(), WinIpcError> {
        unsafe {
            loop {
                // Get the overlapped result, blocking if we need to.
                let mut nbytes: u32 = 0;
                let timeout = match blocking_mode {
                    BlockingMode::Blocking => INFINITE,
                    BlockingMode::Nonblocking => 0,
                    BlockingMode::Deadline(deadline) => {
                        let now = Instant::now();
                        if now >= deadline {
                            0
                        } else {
                            deadline
                                .saturating_duration_since(now)
                                .as_millis()
                                .clamp(1, MAX_TIMEOUT_MS as u128) as u32
                        }
                    },
                };
                let result = GetOverlappedResultEx(
                    self.r#async.as_ref().unwrap().alias().handle.as_raw(),
                    &***self.r#async.as_mut().unwrap().alias_mut().ov.deref(),
                    &mut nbytes,
                    timeout,
                    false,
                );
                let io_error = if result.is_err() {
                    Some(GetLastError())
                } else {
                    None
                };
                let _ = ResetEvent(
                    self.r#async
                        .as_mut()
                        .unwrap()
                        .alias_mut()
                        .ov
                        .deref_mut()
                        .hEvent,
                );
                let io_result = if let Some(err) = io_error {
                    match blocking_mode {
                        BlockingMode::Nonblocking
                            if err == ERROR_IO_INCOMPLETE || err.0 == WAIT_TIMEOUT.0 =>
                        {
                            // Async read hasn't completed yet; keep it in flight.
                            return Err(WinIpcError::NoData);
                        },
                        BlockingMode::Deadline(deadline)
                            if err == ERROR_IO_INCOMPLETE || err.0 == WAIT_TIMEOUT.0 =>
                        {
                            if Instant::now() >= deadline {
                                self.cancel_io();
                                return Err(WinIpcError::NoData);
                            }
                            continue;
                        },
                        _ => {},
                    }
                    // Timeout has elapsed, so cancel the read before proceeding.
                    if err.0 == WAIT_TIMEOUT.0 {
                        self.cancel_io();
                        return Err(WinIpcError::NoData);
                    }
                    Err(WinError::new(err.to_hresult(), ""))
                } else {
                    Ok(())
                };

                // Notify that the read completed, updating the read pointers.
                return self.notify_completion(io_result);
            }
        }
    }

    fn get_message(
        &mut self,
        blocking_mode: BlockingMode,
    ) -> Result<Option<IpcMessage>, WinIpcError> {
        // Never touch the buffer while it's still mutably aliased by the kernel!
        if self.r#async.is_some() {
            return Ok(None);
        }

        if self.pending_message.is_none() {
            if let Err(error) = message_total_len(&self.read_buf) {
                // The peer-declared total length is unusable; the frame boundary
                // is unknown, so drop the whole buffered stream to avoid
                // repeating this error forever.
                self.read_buf.clear();
                return Err(error);
            }
            let (message_size, prepared) = {
                let Some(message) = Message::from_bytes(&self.read_buf) else {
                    return Ok(None);
                };
                (message.size(), message.into_pending_message())
            };
            match prepared {
                Ok(pending) => {
                    self.pending_message = Some(Box::new(pending));
                }
                Err(error) => {
                    // Malformed, oversized, or truncated messages cannot be
                    // completed; discard the parsed framing so the next read
                    // starts at the next in-band message.
                    self.drain_buffered_message(message_size);
                    return Err(error);
                }
            }
        }

        if let Some(big_data) = self
            .pending_message
            .as_mut()
            .and_then(|pending| pending.big_data.as_mut())
        {
            let size = big_data.size;
            match big_data.receiver.read_raw_progress(size, blocking_mode) {
                Ok(payload) => {
                    let pending = self.pending_message.as_mut().unwrap();
                    pending.data = payload;
                    pending.big_data = None;
                }
                Err(WinIpcError::NoData) => {
                    // Payload is not available yet; keep the pending attachments
                    // and helper reader (including any in-flight read) for retry.
                    return Err(WinIpcError::NoData);
                }
                Err(error) => {
                    let pending = self.pending_message.take().unwrap();
                    self.drain_buffered_message(pending.message_size);
                    return Err(error);
                }
            }
        }

        let pending = self.pending_message.take().unwrap();
        self.drain_buffered_message(pending.message_size);
        win32_trace!(
            "get_message success -> {} bytes, {} channels, {} shmems",
            pending.data.len(),
            pending.channels.len(),
            pending.shmems.len()
        );
        Ok(Some(IpcMessage::new(
            pending.data,
            pending.channels,
            pending.shmems,
        )))
    }

    fn drain_buffered_message(&mut self, size: usize) {
        // If the only valid bytes in the buffer are what we just
        // consumed, then just set the vector's length to 0.  This
        // avoids reallocations as in the drain() case, and is
        // a significant speedup.
        if self.read_buf.len() == size {
            self.read_buf.clear();
        } else {
            self.read_buf.drain(0..size);
        }
    }

    fn add_to_iocp(&mut self, iocp: &WinHandle, entry_id: u64) -> Result<(), WinIpcError> {
        unsafe {
            assert!(self.entry_id.is_none());

            let completion_key = self.handle.as_raw().0;
            CreateIoCompletionPort(
                self.handle.as_raw(),
                Some(iocp.as_raw()),
                completion_key as usize,
                0,
            )?;
        }

        self.entry_id = Some(entry_id);

        // The readers in the IOCP need to have async reads in flight,
        // so they can actually get completion events --
        // otherwise, a subsequent `select()` call would just hang indefinitely.
        self.start_read()
    }

    /// Get raw handle of the receive port.
    ///
    /// This is only for debug tracing purposes, and must not be used for anything else.
    fn get_raw_handle(&self) -> HANDLE {
        self.handle.as_raw()
    }
}

#[derive(Clone, Copy, Debug)]
enum AtomicMode {
    Atomic,
    Nonatomic,
}

fn deadline_elapsed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

fn write_deadline_error() -> WinError {
    WinError::new(HRESULT::from_win32(WAIT_TIMEOUT.0), "WriteFile")
}

/// Write data to a handle, optionally waiting no longer than `deadline` for
/// each write to complete.
///
/// In `Atomic` mode, a partial write is reported as an error (and poisons the
/// owning sender) instead of panicking, because the stream can no longer be
/// framed safely.
#[cfg(test)]
fn write_buf(
    handle: &WinHandle,
    bytes: &[u8],
    atomic: AtomicMode,
    deadline: Option<Instant>,
) -> Result<(), WinError> {
    write_buf_inner(handle, bytes, atomic, deadline).map_err(|failure| failure.error)
}

#[derive(Debug)]
struct WriteBufFailure {
    error: WinError,
    partial_write: bool,
    /// The kernel may have accepted (or may still accept, when the write
    /// storage had to be leaked) the complete frame, so its OOB handle values
    /// must not be closed by the sender.
    ownership_uncertain: bool,
}

#[derive(Debug)]
struct WriteStepFailure {
    error: WinError,
    partial_write: bool,
    leak_storage: bool,
    ownership_uncertain: bool,
}

impl WriteStepFailure {
    /// Failure before `WriteFile` is issued; no bytes were handed to the kernel.
    fn released(error: WinError) -> WriteStepFailure {
        WriteStepFailure {
            error,
            partial_write: false,
            leak_storage: false,
            ownership_uncertain: false,
        }
    }

    /// Failure after `WriteFile` with the number of bytes the completed or
    /// failed operation confirmed were transferred. The OOB payload is
    /// trailing, so fewer than `write_len` bytes cannot carry a complete frame
    /// and sender-created remote handles are safe to release. When
    /// `leak_storage` is set, completion was not confirmed, so ownership stays
    /// uncertain and the sender must not close values the kernel may still
    /// deliver.
    fn after_write(
        error: WinError,
        bytes_transferred: u32,
        write_len: usize,
        leak_storage: bool,
    ) -> WriteStepFailure {
        WriteStepFailure {
            error,
            partial_write: leak_storage || bytes_transferred > 0,
            leak_storage,
            ownership_uncertain: leak_storage || bytes_transferred as usize >= write_len,
        }
    }
}

/// Turn the completed result of a deadline cancellation into either transferred
/// bytes or a write failure. `ERROR_OPERATION_ABORTED` is the expected result of
/// our own `CancelIoEx`, so map it back to the deadline timeout while preserving
/// genuine peer errors such as `ERROR_BROKEN_PIPE` or `ERROR_NO_DATA`.
fn classify_cancelled_write_result(
    result: Result<(), WinError>,
    bytes: u32,
    write_len: usize,
) -> Result<u32, WriteStepFailure> {
    match result {
        Ok(()) => Ok(bytes),
        Err(error) => {
            let error = if win32_error_code(&error) == Some(ERROR_OPERATION_ABORTED.0) {
                write_deadline_error()
            } else {
                error
            };
            Err(WriteStepFailure::after_write(
                error,
                bytes,
                write_len,
                false,
            ))
        }
    }
}

/// Classify a completed `WriteFile` chunk for `write_buf_inner`.
///
/// `written_before` and `chunk_len` describe confirmed progress, `total` is the
/// full buffer length, and `deadline_was_elapsed` is true only when the chunk
/// did not complete the buffer and the deadline has passed. A short atomic
/// write or a deadline stop after progress cannot have delivered the full
/// in-band frame, so sender-created remote handles stay safe to release.
fn classify_written_chunk(
    written_before: usize,
    chunk_len: u32,
    total: usize,
    atomic: AtomicMode,
    deadline_was_elapsed: bool,
) -> Result<usize, WriteBufFailure> {
    if chunk_len == 0 {
        return Err(WriteBufFailure {
            error: WinError::new(ERROR_BROKEN_PIPE.to_hresult(), "WriteFile"),
            partial_write: written_before > 0,
            ownership_uncertain: false,
        });
    }
    let written = written_before.saturating_add(chunk_len as usize);
    if written < total && deadline_was_elapsed {
        return Err(WriteBufFailure {
            error: write_deadline_error(),
            partial_write: true,
            ownership_uncertain: false,
        });
    }
    if matches!(atomic, AtomicMode::Atomic) && written != total {
        // `chunk_len` comes from writing the remaining slice, so `written >
        // total` is impossible; `written != total` means a confirmed short
        // frame that cannot contain the complete trailing OOB payload.
        return Err(WriteBufFailure {
            error: WinError::new(
                HRESULT::from_win32(ERROR_INVALID_DATA.0),
                "atomic IPC write wrote only part of the message",
            ),
            partial_write: true,
            ownership_uncertain: false,
        });
    }
    Ok(written)
}

/// Write bytes to a pipe handle with overlapped I/O and a bounded deadline.
///
/// The write copies the input into owned storage so an unconfirmed
/// cancellation can leak that storage instead of returning while the kernel may
/// still reference caller memory.
fn write_buf_inner(
    handle: &WinHandle,
    bytes: &[u8],
    atomic: AtomicMode,
    deadline: Option<Instant>,
) -> Result<(), WriteBufFailure> {
    let total = bytes.len();
    if deadline_elapsed(deadline) {
        return Err(WriteBufFailure {
            error: write_deadline_error(),
            partial_write: false,
            ownership_uncertain: false,
        });
    }
    if total == 0 {
        return Ok(());
    }

    let owned_bytes: Box<[u8]> = bytes.into();
    let mut written = 0usize;
    while written < total {
        // A WriteFile that completes synchronously does not observe the
        // deadline; enforce the remaining budget before starting each chunk so
        // a paced reader cannot keep a timed send writing past the deadline.
        if deadline_elapsed(deadline) {
            return Err(WriteBufFailure {
                error: write_deadline_error(),
                partial_write: written > 0,
                ownership_uncertain: false,
            });
        }
        let step = {
            let bytes_to_write = &owned_bytes[written..];
            unsafe { write_slice_until(handle, bytes_to_write, deadline) }
        };
        match step {
            Ok(sz) => {
                let deadline_was_elapsed = sz != 0
                    && written.saturating_add(sz as usize) < total
                    && deadline_elapsed(deadline);
                written = classify_written_chunk(
                    written,
                    sz,
                    total,
                    atomic,
                    deadline_was_elapsed,
                )?;
                if matches!(atomic, AtomicMode::Nonatomic) {
                    win32_trace!(
                        "[c {:?}] ... wrote {} bytes, total {}/{}",
                        handle.as_raw(),
                        sz,
                        written,
                        total
                    );
                }
            }
            Err(failure) => {
                let partial_write = failure.partial_write || written > 0;
                if failure.leak_storage {
                    // The kernel may still write from the owned buffer and its
                    // OVERLAPPED storage; leak both instead of freeing them.
                    mem::forget(owned_bytes);
                }
                return Err(WriteBufFailure {
                    error: failure.error,
                    partial_write,
                    ownership_uncertain: failure.ownership_uncertain,
                });
            }
        }
    }

    Ok(())
}

/// Perform one overlapped WriteFile attempt, optionally bounded by `deadline`.
unsafe fn write_slice_until(
    handle: &WinHandle,
    bytes: &[u8],
    deadline: Option<Instant>,
) -> Result<u32, WriteStepFailure> {
    let write_len = bytes.len();
    unsafe {
        if deadline_elapsed(deadline) {
            return Err(WriteStepFailure::released(write_deadline_error()));
        }
        // Client pipe handles are opened with FILE_FLAG_OVERLAPPED as well, so
        // every write must supply a valid OVERLAPPED with a manual-reset event.
        let mut ov = match create_overlapped() {
            Ok(ov) => AliasedCell::new(Box::new(ov)),
            Err(error) => return Err(WriteStepFailure::released(error)),
        };
        // Creating the event can itself take time; do not issue WriteFile once
        // the deadline has elapsed.
        if deadline_elapsed(deadline) {
            let _ = ov.into_inner();
            return Err(WriteStepFailure::released(write_deadline_error()));
        }
        let mut sz: u32 = 0;
        let write_result = WriteFile(
            handle.as_raw(),
            Some(bytes),
            Some(&mut sz),
            Some(&mut ***ov.alias_mut()),
        );
        let mut pending_released = false;
        let mut failure: Option<WriteStepFailure> = None;
        let mut completed_bytes: Option<u32> = None;

        match write_result {
            Ok(()) => {
                pending_released = true;
                completed_bytes = Some(sz);
            }
            Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => match deadline {
                None => {
                    let result =
                        GetOverlappedResult(handle.as_raw(), &***ov.alias(), &mut sz, true);
                    pending_released = true;
                    match result {
                        Ok(()) => completed_bytes = Some(sz),
                        Err(error) => {
                            failure = Some(WriteStepFailure::after_write(
                                error,
                                sz,
                                write_len,
                                false,
                            ))
                        },
                    }
                }
                Some(deadline) => {
                    let mut timed_out = false;
                    loop {
                        let now = Instant::now();
                        let timeout_ms = if now >= deadline {
                            0
                        } else {
                            deadline
                                .saturating_duration_since(now)
                                .as_millis()
                                .clamp(1, MAX_TIMEOUT_MS as u128)
                                as u32
                        };
                        let result = GetOverlappedResultEx(
                            handle.as_raw(),
                            &***ov.alias(),
                            &mut sz,
                            timeout_ms,
                            false,
                        );
                        if result.is_ok() {
                            pending_released = true;
                            completed_bytes = Some(sz);
                            break;
                        }
                        let err = GetLastError();
                        if err == ERROR_IO_INCOMPLETE || err.0 == WAIT_TIMEOUT.0 {
                            if timeout_ms == 0 || Instant::now() >= deadline {
                                timed_out = true;
                                break;
                            }
                            continue;
                        }
                        pending_released = true;
                        failure = Some(WriteStepFailure::after_write(
                            WinError::new(err.to_hresult(), "WriteFile"),
                            sz,
                            write_len,
                            false,
                        ));
                        break;
                    }
                    if timed_out {
                        match cancel_write_io(handle.as_raw(), &ov) {
                            CancelWriteOutcome::Completed { result, bytes } => {
                                pending_released = true;
                                match classify_cancelled_write_result(result, bytes, write_len) {
                                    Ok(bytes) => {
                                        // The write completed before the cancellation
                                        // took effect; count every transferred byte.
                                        completed_bytes = Some(bytes);
                                    }
                                    Err(step_failure) => failure = Some(step_failure),
                                }
                            }
                            CancelWriteOutcome::Indeterminate => {
                                failure = Some(WriteStepFailure::after_write(
                                    WinError::new(
                                        HRESULT::from_win32(WAIT_TIMEOUT.0),
                                        "WriteFile",
                                    ),
                                    0,
                                    write_len,
                                    true,
                                ));
                            }
                        }
                    }
                }
            },
            Err(error) => {
                pending_released = true;
                // An immediate WriteFile failure (anything other than
                // ERROR_IO_PENDING) means the kernel accepted no operation and
                // transferred zero bytes, so the full frame is definitely not
                // in the pipe.
                failure = Some(WriteStepFailure::after_write(error, 0, write_len, false));
            }
        }

        if pending_released {
            let _ = ov.into_inner();
        } else {
            // Only an indeterminate cancellation takes this path. Keep the
            // OVERLAPPED storage leaked so the kernel can never observe freed
            // memory; if a future path forgets to record a failure, fall back
            // conservatively to an ownership-uncertain timeout that also leaks
            // the write buffer in `write_buf_inner`.
            mem::forget(ov);
            if failure.is_none() {
                failure = Some(WriteStepFailure::after_write(
                    write_deadline_error(),
                    0,
                    write_len,
                    true,
                ));
            }
        }
        if let Some(failure) = failure {
            return Err(failure);
        }
        Ok(completed_bytes.expect("released write step must report its completed byte count"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum BlockingMode {
    Blocking,
    Nonblocking,
    Deadline(Instant),
}

#[derive(Debug)]
pub struct OsIpcReceiver {
    /// The receive handle and its associated state.
    ///
    /// We can't just deal with raw handles like in the other platform back-ends,
    /// since this implementation -- using plain pipes with no native packet handling --
    /// requires keeping track of various bits of receiver state,
    /// which must not be separated from the handle itself.
    ///
    /// Note: Inner mutability is necessary,
    /// since the `consume()` method needs to move out the reader
    /// despite only getting a shared reference to `self`.
    reader: RefCell<MessageReader>,
}

impl PartialEq for OsIpcReceiver {
    fn eq(&self, other: &OsIpcReceiver) -> bool {
        self.reader.borrow().handle == other.reader.borrow().handle
    }
}

impl OsIpcReceiver {
    fn from_handle(handle: WinHandle) -> OsIpcReceiver {
        OsIpcReceiver {
            reader: RefCell::new(MessageReader::new(handle)),
        }
    }

    /// Read an exactly-sized raw payload, preserving progress across calls.
    ///
    /// Returns `NoData` when the payload is not ready yet; a partial read is
    /// reported as `PartialMessageTimeout` instead of silently consuming bytes
    /// that a later retry could never recover.
    fn read_raw_progress(
        &self,
        size: usize,
        mut blocking_mode: BlockingMode,
    ) -> Result<Vec<u8>, WinIpcError> {
        let mut reader = self.reader.borrow_mut();
        assert!(reader.entry_id.is_none());

        loop {
            if reader.read_buf.len() >= size {
                reader.read_buf.truncate(size);
                return Ok(mem::take(&mut reader.read_buf));
            }
            if reader.r#async.is_none() {
                // Reserve only when a new read will actually use read_buf; while
                // a read is in flight its buffer lives in r#async, so reserving
                // another full-size buffer here would double the memory held
                // for a pending message.
                let additional = size.saturating_sub(reader.read_buf.len());
                if additional > 0 {
                    reader
                        .read_buf
                        .try_reserve(additional)
                        .map_err(|_| invalid_message("failed to allocate IPC big-data buffer"))?;
                }
                match reader.start_read() {
                    Err(WinIpcError::ChannelClosed) => {
                        // A helper-pipe close is not a main-channel disconnect; fail
                        // with the raw pipe error code.
                        return Err(WinError::new(ERROR_BROKEN_PIPE.to_hresult(), "ReadFile").into());
                    }
                    Err(err) => return Err(err),
                    Ok(()) => {},
                }
            }
            match reader.fetch_async_result(blocking_mode) {
                Ok(()) => {
                    // Once part of the payload has arrived, finish the message
                    // instead of returning mid-payload (same as in-band reads).
                    if matches!(blocking_mode, BlockingMode::Nonblocking)
                        && !reader.read_buf.is_empty()
                    {
                        blocking_mode = BlockingMode::Blocking;
                    }
                }
                Err(WinIpcError::ChannelClosed) => {
                    return Err(WinError::new(ERROR_BROKEN_PIPE.to_hresult(), "ReadFile").into());
                }
                Err(WinIpcError::NoData) => {
                    if reader.r#async.is_some() {
                        // Nonblocking probe: keep the operation in flight so a
                        // later call can reap the bytes without losing them.
                        return Err(WinIpcError::NoData);
                    }
                    if reader.read_buf.len() >= size {
                        reader.read_buf.truncate(size);
                        return Ok(mem::take(&mut reader.read_buf));
                    }
                    if !reader.read_buf.is_empty() {
                        return Err(WinIpcError::PartialMessageTimeout);
                    }
                    return Err(WinIpcError::NoData);
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn new_named(pipe_name: &CString) -> Result<OsIpcReceiver, WinError> {
        unsafe {
            // create the pipe server
            let handle = create_duplex(pipe_name)?;

            Ok(OsIpcReceiver {
                reader: RefCell::new(MessageReader::new(WinHandle::new(handle))),
            })
        }
    }

    fn prepare_for_transfer(&self) -> Result<bool, WinError> {
        let mut reader = self.reader.borrow_mut();
        // cancel any outstanding IO request
        reader.cancel_io();
        // this is only okay if we have nothing in the read buf
        Ok(reader.read_buf.is_empty())
    }

    pub fn consume(&self) -> OsIpcReceiver {
        let mut reader = self.reader.borrow_mut();
        assert!(reader.r#async.is_none());
        // Move the whole reader so messages already read past the first one
        // remain buffered on the returned receiver.
        let moved = reader.take();
        drop(reader);
        OsIpcReceiver {
            reader: RefCell::new(moved),
        }
    }

    // This is only used for recv/try_recv/try_recv_timeout.  When this is added to an IpcReceiverSet, then
    // the implementation in select() is used.  It does much the same thing, but across multiple
    // channels.
    fn receive_message(&self, mut blocking_mode: BlockingMode) -> Result<IpcMessage, WinIpcError> {
        let mut reader = self.reader.borrow_mut();
        assert!(
            reader.entry_id.is_none(),
            "receive_message is only valid before this OsIpcReceiver was added to a Set"
        );
        // This function loops, because in the case of a blocking read, we may need to
        // read multiple sets of bytes from the pipe to receive a complete message.
        loop {
            // First, try to fetch a message, in case we have one pending
            // in the reader's receive buffer
            if let Some(ipc_message) = reader.get_message(blocking_mode)? {
                return Ok(ipc_message);
            }

            // Then, issue a read if we don't have one already in flight.
            reader.start_read()?;

            // Attempt to complete the read. A deadline stays in force across
            // every partial read of the message.
            reader.fetch_async_result(blocking_mode)?;

            // A non-blocking partial read must continue to completion. A
            // deadline already bounds all subsequent reads.
            if matches!(blocking_mode, BlockingMode::Nonblocking) {
                blocking_mode = BlockingMode::Blocking;
            }
        }
    }

    pub fn recv(&self) -> Result<IpcMessage, WinIpcError> {
        win32_trace!("recv");
        self.receive_message(BlockingMode::Blocking)
    }

    pub fn try_recv(&self) -> Result<IpcMessage, WinIpcError> {
        win32_trace!("try_recv");
        self.receive_message(BlockingMode::Nonblocking)
    }

    pub fn try_recv_timeout(&self, duration: Duration) -> Result<IpcMessage, WinIpcError> {
        win32_trace!("try_recv_timeout");
        if duration.is_zero() {
            return self.receive_message(BlockingMode::Nonblocking);
        }
        match Instant::now().checked_add(duration) {
            Some(deadline) => self.receive_message(BlockingMode::Deadline(deadline)),
            None => self.receive_message(BlockingMode::Blocking),
        }
    }

    /// Do a pipe connect.
    ///
    /// Only used for one-shot servers.
    fn accept(&self) -> Result<(), WinError> {
        unsafe {
            let reader_borrow = self.reader.borrow();
            let handle = reader_borrow.handle.as_raw();
            let mut ov = AliasedCell::new(Box::new(create_overlapped()?));
            let result = ConnectNamedPipe(handle, Some(&mut ***ov.alias_mut()));

            let result = if result.is_ok() {
                Ok(())
            } else {
                match GetLastError() {
                    // did we successfully connect? (reported as error with async IO)
                    ERROR_PIPE_CONNECTED => {
                        win32_trace!("[$ {:?}] accept (PIPE_CONNECTED)", handle);
                        Ok(())
                    },

                    // The client connected, sent data, and dropped its handle.
                    ERROR_NO_DATA => {
                        win32_trace!("[$ {:?}] accept (ERROR_NO_DATA)", handle);
                        Ok(())
                    },

                    // the connect is pending; wait for it to complete
                    ERROR_IO_PENDING => {
                        let mut nbytes: u32 = 0;
                        GetOverlappedResult(handle, &***ov.alias(), &mut nbytes, true)
                    },

                    // Anything else signifies some actual I/O error.
                    err => {
                        win32_trace!("[$ {:?}] accept error -> {:?}", handle, err);
                        Err(WinError::new(err.to_hresult(), "ConnectNamedPipe"))
                    },
                }
            };

            let _ = ov.into_inner();
            result
        }
    }

}

#[derive(Debug)]
pub struct OsIpcSender {
    handle: WinHandle,
    poisoned: Arc<AtomicBool>,
}

impl Clone for OsIpcSender {
    fn clone(&self) -> OsIpcSender {
        OsIpcSender {
            handle: dup_handle(&self.handle).unwrap(),
            poisoned: Arc::clone(&self.poisoned),
        }
    }
}

impl OsIpcSender {
    pub fn connect(name: String) -> Result<OsIpcSender, WinError> {
        let pipe_name = make_pipe_name(&Uuid::parse_str(&name).unwrap());
        OsIpcSender::connect_named(&pipe_name)
    }

    pub fn get_max_fragment_size() -> usize {
        MAX_FRAGMENT_SIZE
    }

    fn from_handle(handle: WinHandle) -> OsIpcSender {
        OsIpcSender {
            handle,
            poisoned: Arc::new(AtomicBool::new(false)),
        }
    }

    fn poisoned_error() -> WinError {
        WinError::new(
            HRESULT::from_win32(ERROR_INVALID_DATA.0),
            "IPC sender is unusable after an earlier partial write",
        )
    }

    fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    fn poison(&self) {
        self.poisoned.store(true, Ordering::Release);
    }

    fn apply_write_result(
        &self,
        result: Result<(), WriteBufFailure>,
    ) -> Result<(), WriteBufFailure> {
        if let Err(failure) = &result {
            if failure.partial_write {
                self.poison();
            }
        }
        result
    }

    fn write(
        &self,
        bytes: &[u8],
        atomic: AtomicMode,
        deadline: Option<Instant>,
    ) -> Result<(), WriteBufFailure> {
        if self.is_poisoned() {
            return Err(WriteBufFailure {
                error: Self::poisoned_error(),
                partial_write: false,
                ownership_uncertain: false,
            });
        }
        self.apply_write_result(write_buf_inner(&self.handle, bytes, atomic, deadline))
    }

    /// Connect to a pipe server.
    fn connect_named(pipe_name: &CString) -> Result<OsIpcSender, WinError> {
        unsafe {
            let handle = create_duplex(pipe_name)?;

            win32_trace!("[c {:?}] connect_to_server success", handle);

            Ok(OsIpcSender::from_handle(WinHandle::new(handle)))
        }
    }

    fn get_pipe_server_process_id(&self) -> Result<u32, WinError> {
        unsafe {
            let mut server_pid = 0;
            GetNamedPipeServerProcessId(self.handle.as_raw(), &mut server_pid).map(|()| server_pid)
        }
    }

    fn get_pipe_server_process_handle_and_pid(&self) -> Result<(WinHandle, u32), WinError> {
        unsafe {
            let server_pid = self.get_pipe_server_process_id()?;
            if server_pid == *CURRENT_PROCESS_ID {
                return Ok((WinHandle::new(CURRENT_PROCESS_HANDLE.as_raw()), server_pid));
            }

            let raw_handle = OpenProcess(PROCESS_DUP_HANDLE, false, server_pid)?;

            Ok((WinHandle::new(raw_handle), server_pid))
        }
    }

    fn needs_fragmentation(data_len: usize, oob: &OutOfBandMessage) -> bool {
        let oob_size = if oob.needs_to_be_sent() {
            postcard::experimental::serialized_size(oob).unwrap()
        } else {
            0
        };

        // make sure we don't have too much oob data to begin with
        assert!(
            (oob_size as usize) <= (PIPE_BUFFER_SIZE - mem::size_of::<MessageHeader>()),
            "too much oob data"
        );

        let bytes_left_for_data =
            (PIPE_BUFFER_SIZE - mem::size_of::<MessageHeader>()) - (oob_size as usize);
        data_len >= bytes_left_for_data
    }

    /// An internal-use-only send method that sends just raw data, with no header.
    fn send_raw(&self, data: &[u8], deadline: Option<Instant>) -> Result<(), WinError> {
        if self.is_poisoned() {
            return Err(Self::poisoned_error());
        }
        win32_trace!(
            "[c {:?}] writing {} bytes raw to (pid {}->{})",
            self.handle.as_raw(),
            data.len(),
            *CURRENT_PROCESS_ID,
            self.get_pipe_server_process_id()?
        );

        // Write doesn't need to be atomic,
        // since the pipe is exclusive for this message,
        // so we don't have to fear intermixing with parts of other messages.
        self.write(data, AtomicMode::Nonatomic, deadline)
            .map_err(|failure| failure.error)
    }

    /// Write an in-band frame that carries remote-handle values in its OOB
    /// payload. Remote handles may be released only when the write is
    /// confirmed not to have delivered the complete frame; an ownership-
    /// uncertain write must leave them in place, just like the write storage
    /// that had to be leaked.
    fn write_header(
        &self,
        header: &[u8],
        deadline: Option<Instant>,
        remote_handles: &mut RemoteHandles,
    ) -> Result<(), WinIpcError> {
        let result = self.write(header, AtomicMode::Atomic, deadline);
        Self::finish_header_write(remote_handles, result)
    }

    fn finish_header_write(
        remote_handles: &mut RemoteHandles,
        result: Result<(), WriteBufFailure>,
    ) -> Result<(), WinIpcError> {
        match result {
            Ok(()) => {
                remote_handles.disarm();
                Ok(())
            },
            Err(failure) => {
                if failure.ownership_uncertain {
                    remote_handles.disarm();
                }
                Err(failure.error.into())
            },
        }
    }

    pub fn send(
        &self,
        data: &[u8],
        ports: Vec<OsIpcChannel>,
        shared_memory_regions: Vec<OsIpcSharedMemory>,
    ) -> Result<(), WinIpcError> {
        self.send_until_impl(data, ports, shared_memory_regions, None)
    }

    pub fn send_until(
        &self,
        data: &[u8],
        ports: Vec<OsIpcChannel>,
        shared_memory_regions: Vec<OsIpcSharedMemory>,
        deadline: Instant,
    ) -> Result<(), WinIpcError> {
        self.send_until_impl(data, ports, shared_memory_regions, Some(deadline))
    }

    fn send_until_impl(
        &self,
        data: &[u8],
        ports: Vec<OsIpcChannel>,
        shared_memory_regions: Vec<OsIpcSharedMemory>,
        deadline: Option<Instant>,
    ) -> Result<(), WinIpcError> {
        if self.is_poisoned() {
            return Err(Self::poisoned_error().into());
        }
        validate_outgoing_message_size(data.len())?;
        if shared_memory_regions
            .iter()
            .any(|region| region.length == 0)
        {
            // Incoming OOB zero-length shared memory is rejected, so refuse to
            // transfer it here instead of producing a message the receiver
            // cannot decode. High-level IpcSharedMemory never reaches this
            // path for empty regions (it uses the usize::MAX sentinel).
            return Err(invalid_message(
                "IPC shared memory region must not be empty",
            ));
        }
        ensure_send_deadline(deadline)?;
        // We limit the max size we can send here; we can fix this
        // just by upping the header to be 2x u64 if we really want
        // to.
        assert!(data.len() <= u32::MAX as usize);

        let (server_process, mut server_pid) =
            if !shared_memory_regions.is_empty() || !ports.is_empty() {
                self.get_pipe_server_process_handle_and_pid()?
            } else {
                (WinHandle::invalid(), 0)
            };
        let mut remote_handles = RemoteHandles::new(server_process);
        let mut oob = OutOfBandMessage::new(server_pid);

        for shmem in shared_memory_regions {
            ensure_send_deadline(deadline)?;
            // shmem.handle, shmem.length
            let mut remote_handle =
                dup_handle_to_process(&shmem.handle, remote_handles.server_process())?;
            let raw_remote_handle = remote_handle.take_raw().0 as isize;
            remote_handles.track(raw_remote_handle);
            oob.shmem_handles
                .push((raw_remote_handle, shmem.length as u64));
        }

        for port in ports {
            ensure_send_deadline(deadline)?;
            match port {
                OsIpcChannel::Sender(s) => {
                    let mut raw_remote_handle =
                        move_handle_to_process(s.handle, remote_handles.server_process())?;
                    let raw_remote_handle = raw_remote_handle.take_raw().0 as isize;
                    remote_handles.track(raw_remote_handle);
                    oob.channel_handles.push(raw_remote_handle);
                },
                OsIpcChannel::Receiver(r) => {
                    if !(r.prepare_for_transfer()?) {
                        panic!("Sending receiver with outstanding partial read buffer, noooooo!  What should even happen?");
                    }

                    let handle = r.reader.into_inner().handle.take();
                    let mut raw_remote_handle =
                        move_handle_to_process(handle, remote_handles.server_process())?;
                    let raw_remote_handle = raw_remote_handle.take_raw().0 as isize;
                    remote_handles.track(raw_remote_handle);
                    oob.channel_handles.push(raw_remote_handle);
                },
            }
        }

        // Do we need to fragment?
        let big_data_sender: Option<OsIpcSender> =
            if OsIpcSender::needs_fragmentation(data.len(), &oob) {
                ensure_send_deadline(deadline)?;
                // We need to create a channel for the big data
                let (sender, receiver) = channel()?;

                if !remote_handles.server_process().is_valid() {
                    let (opened_server_h, opened_server_pid) =
                        self.get_pipe_server_process_handle_and_pid()?;
                    remote_handles.set_source_process(opened_server_h);
                    server_pid = opened_server_pid;
                }

                // Put the receiver in the OOB data
                let handle = receiver.reader.into_inner().handle.take();
                let mut raw_receiver_handle =
                    move_handle_to_process(handle, remote_handles.server_process())?;
                let raw_receiver_handle = raw_receiver_handle.take_raw().0 as isize;
                remote_handles.track(raw_receiver_handle);
                oob.big_data_receiver_handle =
                    Some((raw_receiver_handle, data.len() as u64));
                oob.target_process_id = server_pid;

                Some(sender)
            } else {
                None
            };

        // If we need to send OOB data, serialize it
        let mut oob_data: Vec<u8> = vec![];
        if oob.needs_to_be_sent() {
            oob_data = postcard::to_allocvec(&oob).unwrap();
        }

        let in_band_data = if big_data_sender.is_none() {
            data
        } else {
            &[]
        };
        let header = MessageHeader {
            data_len: in_band_data.len() as u32,
            oob_len: oob_data.len() as u32,
        };
        let full_message = build_in_band_frame(&header, in_band_data, &oob_data);

        if let Some(big_data_sender) = big_data_sender {
            self.write_header(&full_message, deadline, &mut remote_handles)?;
            if let Err(error) = big_data_sender.send_raw(data, deadline) {
                // The in-band header is already in the pipe; the receiver cannot
                // parse another message after a failed big-data payload.
                self.poison();
                return Err(error.into());
            }
        } else {
            // Write needs to be atomic, since otherwise concurrent sending
            // could result in parts of different messages getting intermixed,
            // and the receiver would not be able to extract the individual messages.
            self.write_header(&full_message, deadline, &mut remote_handles)?;
        }

        Ok(())
    }
}

pub enum OsIpcSelectionResult {
    DataReceived(u64, IpcMessage),
    ChannelClosed(u64),
}

pub struct OsIpcReceiverSet {
    /// Our incrementor, for unique handle IDs.
    incrementor: RangeFrom<u64>,

    /// The IOCP that we select on.
    iocp: WinHandle,

    /// The set of receivers, stored as MessageReaders.
    readers: Vec<MessageReader>,

    /// Readers that got closed before adding them to the set.
    ///
    /// These need to report a "closed" event on the next `select()` call.
    ///
    /// Only the `entry_id` is necessary for that.
    closed_readers: Vec<u64>,
}

impl Drop for OsIpcReceiverSet {
    fn drop(&mut self) {
        // We need to cancel any in-flight read operations before we drop the receivers,
        // since otherwise the receivers' `Drop` implementation would try to cancel them --
        // but the implementation there doesn't work for receivers in a set...
        for reader in &mut self.readers {
            reader.issue_async_cancel();
        }

        // Wait for any reads still in flight to complete,
        // thus freeing the associated async data.
        self.readers.retain(|r| r.r#async.is_some());
        while !self.readers.is_empty() {
            // We unwrap the outer result (can't deal with the IOCP call failing here),
            // but don't care about the actual results of the completed read operations.
            let _ = self.fetch_iocp_result(INFINITE).unwrap();
        }
    }
}

impl OsIpcReceiverSet {
    pub fn new() -> Result<OsIpcReceiverSet, WinError> {
        unsafe {
            let iocp = CreateIoCompletionPort(INVALID_HANDLE_VALUE, None, 0, 0)?;

            Ok(OsIpcReceiverSet {
                incrementor: 0..,
                iocp: WinHandle::new(iocp),
                readers: vec![],
                closed_readers: vec![],
            })
        }
    }

    pub fn add(&mut self, receiver: OsIpcReceiver) -> Result<u64, WinIpcError> {
        // consume the receiver, and take the reader out
        let mut reader = receiver.reader.into_inner();

        let entry_id = self.incrementor.next().unwrap();

        match reader.add_to_iocp(&self.iocp, entry_id) {
            Ok(()) => {
                win32_trace!(
                    "[# {:?}] ReceiverSet add {:?}, id {}",
                    self.iocp.as_raw(),
                    reader.get_raw_handle(),
                    entry_id
                );
                self.readers.push(reader);
            },
            Err(WinIpcError::ChannelClosed) => {
                // If the sender has already been closed, we need to stash this information,
                // so we can report the corresponding event in the next `select()` call.
                win32_trace!(
                    "[# {:?}] ReceiverSet add {:?} (closed), id {}",
                    self.iocp.as_raw(),
                    reader.get_raw_handle(),
                    entry_id
                );
                self.closed_readers.push(entry_id);
            },
            Err(err) => return Err(err),
        };

        Ok(entry_id)
    }

    /// Conclude an async read operation on any of the receivers in the set.
    ///
    /// This fetches a completion event from the set's IOCP;
    /// finds the matching `MessageReader`;
    /// removes it from the list of active readers
    /// (since no operation is in flight on this reader at this point);
    /// and notifies the reader of the completion event.
    ///
    /// If the IOCP call is successful, this returns the respective reader,
    /// along with an inner status describing the type of event received.
    /// This can be a success status, indicating data has been received,
    /// and is ready to be picked up with `get_message()` on the reader;
    /// an error status indicating that the sender connected to this receiver
    /// has closed the connection;
    /// or some other I/O error status.
    ///
    /// Unless a "closed" status is returned,
    /// the respective reader remains a member of the set,
    /// and the caller should add it back to the list of active readers
    /// after kicking off a new read operation on it.
    fn fetch_iocp_result(
        &mut self,
        wait: u32,
    ) -> Result<(MessageReader, Result<(), WinIpcError>), WinError> {
        unsafe {
            let mut nbytes: u32 = 0;
            let mut completion_key = 0;
            let mut ov_ptr: *mut OVERLAPPED = ptr::null_mut();
            // XXX use GetQueuedCompletionStatusEx to dequeue multiple CP at once!
            // Note: GetQueuedCompletionStatus with a non-zero wait time sometimes
            // returns a timeout error before the wait time has elapsed.
            let result = GetQueuedCompletionStatus(
                self.iocp.as_raw(),
                &mut nbytes,
                &mut completion_key,
                &mut ov_ptr,
                wait,
            );
            win32_trace!(
                "[# {:?}] GetQueuedCS -> ok:{} nbytes:{} key:{:?}",
                self.iocp.as_raw(),
                result.is_ok(),
                nbytes,
                completion_key
            );
            let io_result = if let Err(err) = result {
                // If the OVERLAPPED result is NULL, then the
                // function call itself failed or timed out.
                // Otherwise, the async IO operation failed, and
                // we want to hand the error to notify_completion below.
                if ov_ptr.is_null() {
                    return Err(err);
                }

                Err(err)
            } else {
                Ok(())
            };

            assert!(!ov_ptr.is_null());
            assert!(completion_key != 0);

            // Find the matching receiver
            let (reader_index, _) = self
                .readers
                .iter()
                .enumerate()
                .find(|(_, reader)| {
                    let raw_handle = reader.r#async.as_ref().unwrap().alias().handle.as_raw();
                    raw_handle.0 as usize == completion_key
                })
                .expect(
                    "Windows IPC ReceiverSet got notification for a receiver it doesn't know about",
                );

            // Remove the entry from the set for now -- we will re-add it later,
            // if we can successfully initiate another async read operation.
            let mut reader = self.readers.swap_remove(reader_index);

            win32_trace!(
                "[# {:?}] result for receiver {:?}",
                self.iocp.as_raw(),
                reader.get_raw_handle()
            );

            // tell it about the completed IO op
            let result = reader.notify_completion(io_result);

            Ok((reader, result))
        }
    }

    pub fn select(&mut self) -> Result<Vec<OsIpcSelectionResult>, WinIpcError> {
        assert!(
            self.readers.len() + self.closed_readers.len() > 0,
            "selecting with no objects?"
        );
        win32_trace!(
            "[# {:?}] select() with {} active and {} closed receivers",
            self.iocp.as_raw(),
            self.readers.len(),
            self.closed_readers.len()
        );

        // the ultimate results
        let mut selection_results = vec![];

        // Process any pending "closed" events
        // from channels that got closed before being added to the set,
        // and thus received "closed" notifications while being added.
        self.closed_readers.drain(..).for_each(|entry_id| {
            selection_results.push(OsIpcSelectionResult::ChannelClosed(entry_id))
        });

        // Do this in a loop, because we may need to dequeue multiple packets to
        // read a complete message.
        while selection_results.is_empty() {
            let (mut reader, result) = self.fetch_iocp_result(INFINITE)?;

            let mut closed = match result {
                Ok(()) => false,
                Err(WinIpcError::ChannelClosed) => true,
                Err(err) => return Err(err),
            };

            if !closed {
                // Drain as many messages as we can.
                while let Some(ipc_message) = reader.get_message(BlockingMode::Blocking)? {
                    win32_trace!(
                        "[# {:?}] receiver {:?} ({}) got a message",
                        self.iocp.as_raw(),
                        reader.get_raw_handle(),
                        reader.entry_id.unwrap()
                    );
                    selection_results.push(OsIpcSelectionResult::DataReceived(
                        reader.entry_id.unwrap(),
                        ipc_message,
                    ));
                }
                win32_trace!(
                    "[# {:?}] receiver {:?} ({}) -- no message",
                    self.iocp.as_raw(),
                    reader.get_raw_handle(),
                    reader.entry_id.unwrap()
                );

                // Now that we are done frobbing the buffer,
                // we can safely initiate the next async read operation.
                closed = match reader.start_read() {
                    Ok(()) => {
                        // We just successfully reinstated it as an active reader --
                        // so add it back to the list.
                        //
                        // Note: `take()` is a workaround for the compiler not seeing
                        // that we won't actually be using it anymore after this...
                        self.readers.push(reader.take());
                        false
                    },
                    Err(WinIpcError::ChannelClosed) => true,
                    Err(err) => return Err(err),
                };
            }

            // If we got a "sender closed" notification --
            // either instead of new data,
            // or while trying to re-initiate an async read after receiving data --
            // add an event to this effect to the result list.
            if closed {
                win32_trace!(
                    "[# {:?}] receiver {:?} ({}) -- now closed!",
                    self.iocp.as_raw(),
                    reader.get_raw_handle(),
                    reader.entry_id.unwrap()
                );
                selection_results.push(OsIpcSelectionResult::ChannelClosed(
                    reader.entry_id.unwrap(),
                ));
            }
        }

        win32_trace!("select() -> {} results", selection_results.len());
        Ok(selection_results)
    }

    pub fn try_select(&mut self) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        self.try_select_wait(0)
    }

    pub fn try_select_timeout(
        &mut self,
        duration: Duration,
    ) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        // Since try_select_wait sometimes returns prematurely, loop until it returns
        // an error or the specified duration has elapsed.
        let mut remaining = duration;
        loop {
            let entry = std::time::Instant::now();
            let v = self.try_select_wait(remaining.as_millis().try_into().unwrap_or(INFINITE));
            match v {
                Err(OsTrySelectError::Empty) => {
                    let rem = remaining.checked_sub(entry.elapsed());
                    if rem.is_none() {
                        return v;
                    }
                    remaining = rem.unwrap();
                },
                _ => return v,
            }
        }
    }

    // try_select_wait sometimes returns a timeout error before the wait time has expired.
    fn try_select_wait(
        &mut self,
        wait: u32,
    ) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        if self.readers.is_empty() && self.closed_readers.is_empty() {
            thread::sleep(Duration::from_millis(wait as u64));
            // The set is still empty since the current method is &mut self amd receivers
            // does not have interior mutability.
            win32_trace!(
                "[# {:?}] try_select_wait with 0 active and 0 closed receivers returning Empty",
                self.iocp.as_raw()
            );
            return Err(OsTrySelectError::Empty);
        }
        win32_trace!(
            "[# {:?}] try_select_wait() with {} active and {} closed receivers",
            self.iocp.as_raw(),
            self.readers.len(),
            self.closed_readers.len()
        );

        // the ultimate results
        let mut selection_results = vec![];

        // Process any pending "closed" events
        // from channels that got closed before being added to the set,
        // and thus received "closed" notifications while being added.
        self.closed_readers.drain(..).for_each(|entry_id| {
            selection_results.push(OsIpcSelectionResult::ChannelClosed(entry_id))
        });

        // Do this in a loop, because we may need to dequeue multiple packets to
        // read a complete message.
        while selection_results.is_empty() {
            let r = self.fetch_iocp_result(wait);
            let (mut reader, result) = if let Err(winerr) = r {
                // If operation timed out, return empty vector of results.
                // Note: sometimes fetch_iocp_result returns a timeout error prematurely.
                if winerr.clone().code() == HRESULT::from_win32(WAIT_TIMEOUT.0) {
                    return Err(OsTrySelectError::Empty);
                }
                Err(OsTrySelectError::IoError(winerr.into()))?
            } else {
                r.unwrap()
            };

            let mut closed = match result {
                Ok(()) => false,
                Err(WinIpcError::ChannelClosed) => true,
                Err(e) => return Err(e.into()),
            };

            if !closed {
                // Drain as many messages as we can.
                while let Some(ipc_message) = reader.get_message(BlockingMode::Blocking)? {
                    win32_trace!(
                        "[# {:?}] receiver {:?} ({}) got a message",
                        self.iocp.as_raw(),
                        reader.get_raw_handle(),
                        reader.entry_id.unwrap()
                    );
                    selection_results.push(OsIpcSelectionResult::DataReceived(
                        reader.entry_id.unwrap(),
                        ipc_message,
                    ));
                }
                win32_trace!(
                    "[# {:?}] receiver {:?} ({}) -- no message",
                    self.iocp.as_raw(),
                    reader.get_raw_handle(),
                    reader.entry_id.unwrap()
                );

                // Now that we are done frobbing the buffer,
                // we can safely initiate the next async read operation.
                closed = match reader.start_read() {
                    Ok(()) => {
                        // We just successfully reinstated it as an active reader --
                        // so add it back to the list.
                        //
                        // Note: `take()` is a workaround for the compiler not seeing
                        // that we won't actually be using it anymore after this...
                        self.readers.push(reader.take());
                        false
                    },
                    Err(WinIpcError::ChannelClosed) => true,
                    Err(e) => return Err(e.into()),
                };
            }

            // If we got a "sender closed" notification --
            // either instead of new data,
            // or while trying to re-initiate an async read after receiving data --
            // add an event to this effect to the result list.
            if closed {
                win32_trace!(
                    "[# {:?}] receiver {:?} ({}) -- now closed!",
                    self.iocp.as_raw(),
                    reader.get_raw_handle(),
                    reader.entry_id.unwrap()
                );
                selection_results.push(OsIpcSelectionResult::ChannelClosed(
                    reader.entry_id.unwrap(),
                ));
            }
        }

        if selection_results.is_empty() {
            win32_trace!("try_select_wait() -> Empty");
            Err(OsTrySelectError::Empty)
        } else {
            win32_trace!("try_select_wait() -> {} results", selection_results.len());
            Ok(selection_results)
        }
    }
}

impl OsIpcSelectionResult {
    pub fn unwrap(self) -> (u64, IpcMessage) {
        match self {
            OsIpcSelectionResult::DataReceived(id, ipc_message) => (id, ipc_message),
            OsIpcSelectionResult::ChannelClosed(id) => {
                panic!(
                    "OsIpcSelectionResult::unwrap(): receiver ID {} was closed!",
                    id
                )
            },
        }
    }
}

#[derive(Debug)]
pub struct OsIpcSharedMemory {
    handle: WinHandle,
    view_handle: MEMORY_MAPPED_VIEW_ADDRESS,
    length: usize,
}

unsafe impl Send for OsIpcSharedMemory {}
unsafe impl Sync for OsIpcSharedMemory {}

impl Drop for OsIpcSharedMemory {
    fn drop(&mut self) {
        unsafe {
            let result = UnmapViewOfFile(self.view_handle);
            assert!(result.is_ok() || thread::panicking());
        }
    }
}

impl Clone for OsIpcSharedMemory {
    fn clone(&self) -> OsIpcSharedMemory {
        OsIpcSharedMemory::from_local_handle(dup_handle(&self.handle).unwrap(), self.length)
            .unwrap()
    }
}

impl PartialEq for OsIpcSharedMemory {
    fn eq(&self, other: &OsIpcSharedMemory) -> bool {
        self.handle == other.handle
    }
}

impl Deref for OsIpcSharedMemory {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        assert!(!self.view_handle.Value.is_null() && self.handle.is_valid());
        unsafe { slice::from_raw_parts(self.view_handle.Value as _, self.length) }
    }
}

impl OsIpcSharedMemory {
    /// # Safety
    ///
    /// This is safe if there is only one reader/writer on the data.
    /// User can achieve this by not cloning [`IpcSharedMemory`]
    /// and serializing/deserializing only once.
    #[inline]
    pub unsafe fn deref_mut(&mut self) -> &mut [u8] {
        assert!(!self.view_handle.Value.is_null() && self.handle.is_valid());
        unsafe { slice::from_raw_parts_mut(self.view_handle.Value as _, self.length) }
    }

    pub fn take(self) -> Option<Vec<u8>> {
        Some((*self).to_vec())
    }
}

impl OsIpcSharedMemory {
    fn new(length: usize) -> Result<OsIpcSharedMemory, WinError> {
        unsafe {
            assert!(length < u32::MAX as usize);
            // CreateFileMapping cannot back a zero-size pagefile section; map
            // one byte for empty regions and keep the logical length at zero.
            let mapping_length = length.max(1);
            let (lhigh, llow) = (
                mapping_length.checked_shr(32).unwrap_or(0) as u32,
                mapping_length as u32,
            );
            let handle = CreateFileMappingA(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE | SEC_COMMIT,
                lhigh,
                llow,
                None,
            )?;

            OsIpcSharedMemory::from_local_handle(WinHandle::new(handle), length)
        }
    }

    /// Map a view for a locally created or cloned shared-memory section.
    ///
    /// Zero-length regions map a minimal one-byte section but keep the logical
    /// length zero, so slices are empty. Incoming OOB regions use the strict
    /// `from_handle` path, which rejects zero before mapping.
    fn from_local_handle(
        handle: WinHandle,
        length: usize,
    ) -> Result<OsIpcSharedMemory, WinError> {
        debug_assert!(length < u32::MAX as usize);
        unsafe {
            let mapped_length = length.max(1);
            let address =
                MapViewOfFile(handle.as_raw(), FILE_MAP_ALL_ACCESS, 0, 0, mapped_length);
            if address.Value.is_null() {
                return Err(WinError::from_thread());
            }
            Ok(OsIpcSharedMemory {
                handle,
                view_handle: address,
                length,
            })
        }
    }

    // The declared length of an incoming shared memory region is supplied by
    // the peer. Zero has a special meaning for MapViewOfFile (map the whole
    // section), so reject it together with lengths at or above the platform
    // limit used when creating shared memory. Map exactly the declared length
    // (which fails if it exceeds the section), then verify that every mapped
    // page is committed and readable before building slices over it.
    //
    // This function takes ownership of the handle, and will close it
    // when finished.
    fn from_handle(handle: WinHandle, length: usize) -> Result<OsIpcSharedMemory, WinError> {
        if length == 0 || length >= u32::MAX as usize {
            return Err(WinError::new(
                HRESULT::from_win32(ERROR_INVALID_DATA.0),
                "invalid shared memory region size",
            ));
        }
        unsafe {
            let address = MapViewOfFile(handle.as_raw(), FILE_MAP_ALL_ACCESS, 0, 0, length);
            if address.Value.is_null() {
                return Err(WinError::from_thread());
            }

            let base = address.Value as *const u8;
            let mut offset = 0usize;
            while offset < length {
                let mut info: MEMORY_BASIC_INFORMATION = mem::zeroed();
                let queried = VirtualQuery(
                    Some(base.add(offset) as *const _),
                    &mut info,
                    mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                );
                let readable = info.Protect.contains(PAGE_READONLY)
                    || info.Protect.contains(PAGE_READWRITE)
                    || info.Protect.contains(PAGE_WRITECOPY)
                    || info.Protect.contains(PAGE_EXECUTE_READ)
                    || info.Protect.contains(PAGE_EXECUTE_READWRITE)
                    || info.Protect.contains(PAGE_EXECUTE_WRITECOPY);
                if queried == 0
                    || info.State != MEM_COMMIT
                    || !readable
                    || info.Protect.contains(PAGE_NOACCESS)
                    || info.Protect.contains(PAGE_GUARD)
                    || info.RegionSize == 0
                {
                    let error = if queried == 0 {
                        WinError::from_thread()
                    } else {
                        WinError::new(
                            HRESULT::from_win32(ERROR_INVALID_DATA.0),
                            "shared memory region is not fully committed or readable",
                        )
                    };
                    let _ = UnmapViewOfFile(address);
                    return Err(error);
                }
                offset = offset.saturating_add(info.RegionSize);
            }

            Ok(OsIpcSharedMemory {
                handle,
                view_handle: address,
                length,
            })
        }
    }

    pub fn from_byte(byte: u8, length: usize) -> OsIpcSharedMemory {
        unsafe {
            // panic if we can't create it
            let mem = OsIpcSharedMemory::new(length).unwrap();
            for element in slice::from_raw_parts_mut(mem.view_handle.Value as _, mem.length) {
                *element = byte;
            }
            mem
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> OsIpcSharedMemory {
        unsafe {
            // panic if we can't create it
            let mem = OsIpcSharedMemory::new(bytes.len()).unwrap();
            ptr::copy_nonoverlapping(bytes.as_ptr(), mem.view_handle.Value as _, bytes.len());
            mem
        }
    }
}

pub struct OsIpcOneShotServer {
    receiver: OsIpcReceiver,
    pending_connect: Option<AliasedCell<Box<Overlapped>>>,
    connected: bool,
}

impl Drop for OsIpcOneShotServer {
    fn drop(&mut self) {
        self.cancel_pending_connect();
    }
}

impl OsIpcOneShotServer {
    fn release_pending_connect(&mut self) {
        if let Some(pending) = self.pending_connect.take() {
            let _ = unsafe { pending.into_inner() };
        }
    }

    /// Cancel any in-flight `ConnectNamedPipe` while the receiver handle is
    /// still valid, and release the `OVERLAPPED` only after the kernel no
    /// longer references it.
    fn cancel_pending_connect(&mut self) {
        let Some(pending) = self.pending_connect.take() else {
            return;
        };
        let mut released = false;
        let handle = self.receiver.reader.borrow().handle.as_raw();
        if handle != INVALID_HANDLE_VALUE && unsafe { cancel_overlapped_io(handle, &pending) } {
            released = true;
        }
        if released {
            let _ = unsafe { pending.into_inner() };
        } else {
            // The kernel may still write into the OVERLAPPED storage.
            mem::forget(pending);
        }
    }

    pub fn new() -> Result<(OsIpcOneShotServer, String), WinError> {
        let pipe_id = make_pipe_id();
        let pipe_name = make_pipe_name(&pipe_id);
        let receiver = OsIpcReceiver::new_named(&pipe_name)?;
        Ok((
            OsIpcOneShotServer {
                receiver,
                pending_connect: None,
                connected: false,
            },
            pipe_id.to_string(),
        ))
    }

    pub fn accept(mut self) -> Result<(OsIpcReceiver, IpcMessage), WinIpcError> {
        // Cancel any pending timed connect before moving the handle out of
        // `self.receiver`, so the OVERLAPPED is not freed while still in use.
        self.cancel_pending_connect();
        let connected = self.connected;
        let receiver = self.receiver.consume();
        if !connected {
            receiver.accept()?;
        }
        let ipc_message = receiver.recv()?;
        Ok((receiver, ipc_message))
    }

    pub fn accept_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(OsIpcReceiver, IpcMessage)>, WinIpcError> {
        if !self.receiver.reader.borrow().handle.is_valid() {
            return Err(WinIpcError::ChannelClosed);
        }
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return Ok(None);
        };
        if !self.connected {
            if self.pending_connect.is_none() {
                unsafe {
                    let handle = self.receiver.reader.borrow().handle.as_raw();
                    let mut pending = AliasedCell::new(Box::new(create_overlapped()?));
                    let result = ConnectNamedPipe(handle, Some(&mut ***pending.alias_mut()));
                    if result.is_ok() {
                        let _ = pending.into_inner();
                        self.connected = true;
                    } else {
                        let error = GetLastError();
                        match error {
                            ERROR_PIPE_CONNECTED | ERROR_NO_DATA => {
                                let _ = pending.into_inner();
                                self.connected = true;
                            },
                            ERROR_IO_PENDING => {
                                self.pending_connect = Some(pending);
                            },
                            _ => {
                                let _ = pending.into_inner();
                                return Err(
                                    WinError::new(error.to_hresult(), "ConnectNamedPipe").into()
                                );
                            },
                        }
                    }
                }
            }
            if !self.connected {
                let now = Instant::now();
                if now >= deadline {
                    return Ok(None);
                }
                let timeout_ms = deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, MAX_TIMEOUT_MS as u128) as u32;
                let mut bytes: u32 = 0;
                let result = unsafe {
                    let handle = self.receiver.reader.borrow().handle.as_raw();
                    let pending = self.pending_connect.as_ref().expect("pending connect");
                    GetOverlappedResultEx(
                        handle,
                        &***pending.alias(),
                        &mut bytes,
                        timeout_ms,
                        false,
                    )
                };
                if result.is_err() {
                    let error = unsafe { GetLastError() };
                    if error == ERROR_IO_INCOMPLETE || error.0 == WAIT_TIMEOUT.0 {
                        return Ok(None);
                    }
                    if error == ERROR_PIPE_CONNECTED || error == ERROR_NO_DATA {
                        self.connected = true;
                        self.release_pending_connect();
                    } else {
                        self.release_pending_connect();
                        return Err(WinError::new(error.to_hresult(), "ConnectNamedPipe").into());
                    }
                } else {
                    self.connected = true;
                    self.release_pending_connect();
                }
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let remaining = deadline.saturating_duration_since(now);
        match self.receiver.try_recv_timeout(remaining) {
            Ok(ipc_message) => {
                let receiver = self.receiver.consume();
                Ok(Some((receiver, ipc_message)))
            },
            // Timeout: NoData before any bytes arrived, or an incomplete
            // big-data message that was already drained from the in-band
            // stream. Keep the one-shot server usable like Unix does.
            Err(WinIpcError::NoData) | Err(WinIpcError::PartialMessageTimeout) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

pub enum OsIpcChannel {
    Sender(OsIpcSender),
    Receiver(OsIpcReceiver),
}

#[derive(Debug)]
pub struct OsOpaqueIpcChannel {
    handle: WinHandle,
}

impl OsOpaqueIpcChannel {
    fn new(handle: WinHandle) -> OsOpaqueIpcChannel {
        OsOpaqueIpcChannel { handle }
    }

    pub fn to_receiver(&mut self) -> OsIpcReceiver {
        OsIpcReceiver::from_handle(self.handle.take())
    }

    pub fn to_sender(&mut self) -> OsIpcSender {
        OsIpcSender::from_handle(self.handle.take())
    }
}

#[derive(Debug, Error)]
pub enum WinIpcError {
    #[error("Windows Error {0}.")]
    WinError(#[from] WinError),
    #[error("Channel Closed.")]
    ChannelClosed,
    #[error("No Data.")]
    NoData,
    #[error("Big-data IPC message timed out after a partial read.")]
    PartialMessageTimeout,
}

impl WinIpcError {
    pub fn channel_is_closed(&self) -> bool {
        matches!(self, Self::ChannelClosed)
    }
}

impl From<WinIpcError> for crate::IpcError {
    fn from(error: WinIpcError) -> Self {
        match error {
            WinIpcError::ChannelClosed => crate::IpcError::Disconnected,
            e => crate::IpcError::Io(io::Error::from(e)),
        }
    }
}

impl From<WinIpcError> for crate::TryRecvError {
    fn from(error: WinIpcError) -> Self {
        match error {
            WinIpcError::ChannelClosed => {
                crate::TryRecvError::IpcError(crate::IpcError::Disconnected)
            },
            WinIpcError::NoData => crate::TryRecvError::Empty,
            e => crate::TryRecvError::IpcError(crate::IpcError::Io(io::Error::from(e))),
        }
    }
}

impl From<WinIpcError> for io::Error {
    fn from(error: WinIpcError) -> io::Error {
        match error {
            WinIpcError::ChannelClosed => {
                // This is the error code we originally got from the Windows API
                // to signal the "channel closed" (no sender) condition --
                // so hand it back to the Windows API to create an appropriate `Error` value.
                io::Error::from_raw_os_error(ERROR_BROKEN_PIPE.0 as i32)
            },
            WinIpcError::NoData => io::Error::new(
                io::ErrorKind::WouldBlock,
                "Win channel has no data available",
            ),
            WinIpcError::PartialMessageTimeout => io::Error::new(
                io::ErrorKind::TimedOut,
                "IPC message timed out after a partial read",
            ),
            WinIpcError::WinError(err) => {
                if is_timeout_win32_error(&err) {
                    io::Error::new(io::ErrorKind::TimedOut, err)
                } else if let Some(code) = win32_error_code(&err) {
                    // Normalize HRESULT_FROM_WIN32 back to the Win32 code so
                    // `ErrorKind` and `raw_os_error` match the Windows API
                    // failure instead of receiving a negative HRESULT.
                    io::Error::from_raw_os_error(code as i32)
                } else {
                    io::Error::new(io::ErrorKind::Other, err)
                }
            },
        }
    }
}
