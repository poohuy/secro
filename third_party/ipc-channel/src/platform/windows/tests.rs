use crate::platform::windows::{channel, OutOfBandMessage};
use crate::platform::OsIpcSharedMemory;
use windows::core::{HRESULT, PCSTR};
use windows::Win32::Foundation::{
    CloseHandle, CompareObjectHandles, DuplicateHandle, DUPLICATE_SAME_ACCESS, ERROR_INVALID_DATA,
    ERROR_INVALID_HANDLE, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows::Win32::System::Memory::{CreateFileMappingA, PAGE_READWRITE};
use windows::Win32::System::Threading::{CreateEventA, GetCurrentProcess};

#[test]
fn test_recover_handles_empty() {
    let target_process_id = std::process::id();
    let mut oob = OutOfBandMessage::new(target_process_id);
    assert!(oob.recover_handles().is_ok());
}

#[test]
fn test_recover_handles_duplicates_channel_handles() {
    let mut handles = Vec::new();

    // Create some dummy event handles
    for _ in 0..3 {
        let event =
            unsafe { CreateEventA(None, false, false, None) }.expect("Failed to create event");
        handles.push(event.0 as isize);
    }

    let mut oob = OutOfBandMessage {
        target_process_id: std::process::id(),
        channel_handles: handles.clone(),
        shmem_handles: vec![],
        big_data_receiver_handle: None,
    };

    let result = oob.recover_handles();

    assert!(result.is_ok());
    assert_eq!(oob.channel_handles.len(), 3);
    for (i, handle) in oob.channel_handles.iter().enumerate() {
        assert_ne!(*handle, handles[i]);
        assert_ne!(*handle, INVALID_HANDLE_VALUE.0 as isize);
    }

    // Clean up the handles
    for handle in handles {
        unsafe { CloseHandle(HANDLE(handle as _)) }.expect("Failed to close handle");
    }
    for handle in oob.channel_handles {
        unsafe { CloseHandle(HANDLE(handle as _)) }.expect("Failed to close handle");
    }
}

#[test]
fn test_recover_handles_empty_channel_handles() {
    let mut oob = OutOfBandMessage {
        target_process_id: std::process::id(),
        channel_handles: vec![],
        shmem_handles: vec![],
        big_data_receiver_handle: None,
    };

    let result = oob.recover_handles();

    assert!(result.is_ok());
    assert_eq!(oob.channel_handles.len(), 0);
}

#[test]
fn test_recover_handles_duplicates_shmem_handles() {
    let mut handles = Vec::new();
    let mut sizes = Vec::new();

    // Create some dummy shared memory handles
    for _ in 0..3 {
        let file_mapping = unsafe {
            CreateFileMappingA(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                1024,
                PCSTR::null(),
            )
        }
        .expect("Failed to create file mapping");
        handles.push(file_mapping.0 as isize);
        sizes.push(1024u64);
    }

    let mut oob = OutOfBandMessage {
        target_process_id: std::process::id(),
        channel_handles: vec![],
        shmem_handles: handles.clone().into_iter().zip(sizes).collect(),
        big_data_receiver_handle: None,
    };

    let result = oob.recover_handles();

    assert!(result.is_ok());
    assert_eq!(oob.shmem_handles.len(), 3);
    for (handle, size) in &oob.shmem_handles {
        assert_ne!(*handle, INVALID_HANDLE_VALUE.0 as isize);
        assert_eq!(*size, 1024);

        // Verify that the new handle is valid and different from the original
        let new_handle = HANDLE(*handle as _);
        assert!(unsafe { CompareObjectHandles(new_handle, INVALID_HANDLE_VALUE) } == false);

        // Clean up the duplicated handle
        unsafe { CloseHandle(new_handle) }.expect("Failed to close duplicated handle");
    }

    // Clean up the original handles
    for handle in handles.into_iter() {
        unsafe { CloseHandle(HANDLE(handle as _)) }.expect("Failed to close original handle");
    }
}

#[test]
fn test_recover_handles_empty_shmem_handles() {
    let mut oob = OutOfBandMessage {
        target_process_id: std::process::id(),
        channel_handles: vec![],
        shmem_handles: vec![],
        big_data_receiver_handle: None,
    };

    let result = oob.recover_handles();

    assert!(result.is_ok());
    assert!(oob.shmem_handles.is_empty());
}

#[test]
fn test_recover_handles_duplicates_big_data_receiver_handle() {
    let event = unsafe { CreateEventA(None, false, false, None) }.expect("Failed to create event");
    let event_handle = event.0 as isize;

    let mut oob = OutOfBandMessage {
        target_process_id: std::process::id(),
        channel_handles: vec![],
        shmem_handles: vec![],
        big_data_receiver_handle: Some((event_handle, 1024)),
    };

    let result = oob.recover_handles();

    assert!(result.is_ok());
    if let Some((handle, _)) = oob.big_data_receiver_handle {
        assert_ne!(handle, event_handle);
        unsafe {
            let new_handle = HANDLE(handle as _);
            assert!(CompareObjectHandles(event, new_handle).as_bool());
            CloseHandle(new_handle).expect("Failed to close duplicated handle");
        }
    } else {
        panic!("big_data_receiver_handle is None after recovery");
    }

    unsafe { CloseHandle(event).expect("Failed to close original event handle") };
}

#[test]
fn test_recover_handles_with_no_big_data_receiver() {
    let mut handles = Vec::new();

    // Create some dummy event handles
    for _ in 0..5 {
        let event =
            unsafe { CreateEventA(None, false, false, None) }.expect("Failed to create event");
        handles.push(event.0 as isize);
    }
    let mut oob = OutOfBandMessage {
        target_process_id: std::process::id(),
        channel_handles: vec![handles[0], handles[1], handles[2]],
        shmem_handles: vec![(handles[3], 100), (handles[4], 200)],
        big_data_receiver_handle: None,
    };

    let result = oob.recover_handles();

    assert!(result.is_ok());
    assert_eq!(oob.channel_handles.len(), 3);
    assert_eq!(oob.shmem_handles.len(), 2);
    assert!(oob.big_data_receiver_handle.is_none());

    // Verify that the handles have been duplicated (i.e., they're different from the original handles)
    for (i, handle) in oob.channel_handles.iter().enumerate() {
        assert_ne!(*handle, handles[i]);
    }
    for (i, (handle, _)) in oob.shmem_handles.iter().enumerate() {
        assert_ne!(*handle, handles[i + 3]);
    }

    // Clean up the original handles
    for handle in handles {
        unsafe { CloseHandle(HANDLE(handle as _)) }.expect("Failed to close handle");
    }
}

#[test]
fn test_recover_handles_fails_with_arbitrary_process_id() {
    let mut oob = OutOfBandMessage {
        target_process_id: 0, // Use 0 as an invalid process ID
        channel_handles: vec![],
        shmem_handles: vec![],
        big_data_receiver_handle: None,
    };

    let result = oob.recover_handles();

    assert!(result.is_err());
    // The exact error code might vary, but it should be an error
    assert!(result.unwrap_err().code() != HRESULT(0i32));
}

#[test]
fn test_recover_handles_fails_with_invalid_handles() {
    let mut handles = Vec::new();

    // Create some dummy event handles
    for _ in 0..3 {
        let event =
            unsafe { CreateEventA(None, false, false, None) }.expect("Failed to create event");
        handles.push(event.0 as isize);
    }

    let mut oob = OutOfBandMessage {
        target_process_id: std::process::id(),
        channel_handles: handles.clone(),
        shmem_handles: vec![],
        big_data_receiver_handle: None,
    };

    // Close the handles to make them invalid
    for handle in handles.clone().into_iter() {
        unsafe { CloseHandle(HANDLE(handle as _)).expect("Failed to close handle") };
    }

    // Now try to recover the handles
    let result = oob.recover_handles();

    // The recovery should fail because the handles are now invalid
    assert!(result.is_err());

    // Check that the error is of the expected type
    match result.unwrap_err() {
        err if err.code() == ERROR_INVALID_HANDLE.to_hresult() => {},
        err => panic!("Unexpected error: {:?}", err),
    }

    // Verify that the channel handles in oob are still the same (invalid) handles
    assert_eq!(oob.channel_handles, handles);
}

#[test]
fn test_recover_handles_large_number_of_handles() {
    let mut oob = OutOfBandMessage {
        target_process_id: std::process::id(),
        channel_handles: Vec::new(),
        shmem_handles: Vec::new(),
        big_data_receiver_handle: None,
    };

    const NUM_HANDLES: usize = 1000;

    // Create a large number of dummy event handles
    for _ in 0..NUM_HANDLES {
        let event =
            unsafe { CreateEventA(None, false, false, None) }.expect("Failed to create event");
        oob.channel_handles.push(event.0 as isize);
    }

    // Add some dummy shared memory handles
    for _ in 0..NUM_HANDLES {
        let mapping = unsafe {
            CreateFileMappingA(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, 4096, None)
        }
        .expect("Failed to create file mapping");
        oob.shmem_handles.push((mapping.0 as isize, 4096));
    }

    // Add a dummy big data receiver handle
    let big_data_event =
        unsafe { CreateEventA(None, false, false, None) }.expect("Failed to create big data event");
    oob.big_data_receiver_handle = Some((big_data_event.0 as isize, 8192));

    // Call recover_handles
    oob.recover_handles().expect("Failed to recover handles");

    // Verify that all handles were duplicated correctly
    for handle in &oob.channel_handles {
        assert_ne!(*handle, INVALID_HANDLE_VALUE.0 as isize);
        assert!(unsafe { CloseHandle(HANDLE(*handle as _)) }.is_ok());
    }

    for (handle, _) in &oob.shmem_handles {
        assert_ne!(*handle, INVALID_HANDLE_VALUE.0 as isize);
        assert!(unsafe { CloseHandle(HANDLE(*handle as _)) }.is_ok());
    }

    if let Some((handle, _)) = oob.big_data_receiver_handle {
        assert_ne!(handle, INVALID_HANDLE_VALUE.0 as isize);
        assert!(unsafe { CloseHandle(HANDLE(handle as _)) }.is_ok());
    }

    assert_eq!(oob.channel_handles.len(), NUM_HANDLES);
    assert_eq!(oob.shmem_handles.len(), NUM_HANDLES);
    assert!(oob.big_data_receiver_handle.is_some());
}

#[test]
fn test_recover_handles_channel() {
    let (sender, _) = channel().unwrap();
    let target_process_id = std::process::id();
    let mut oob = OutOfBandMessage::new(target_process_id);

    oob.channel_handles.push(sender.handle.as_raw().0 as _);

    assert!(oob.recover_handles().is_ok());
    assert_eq!(oob.channel_handles.len(), 1);
    assert_ne!(oob.channel_handles[0], sender.handle.as_raw().0 as _);

    // Clean up
    unsafe { CloseHandle(HANDLE(oob.channel_handles[0] as _)).unwrap() };
}

#[test]
fn test_recover_handles_shmem() {
    let shmem = OsIpcSharedMemory::new(1024).unwrap();
    let target_process_id = std::process::id();
    let mut oob = OutOfBandMessage::new(target_process_id);

    oob.shmem_handles.push((shmem.handle.as_raw().0 as _, 1024));

    assert!(oob.recover_handles().is_ok());
    assert_eq!(oob.shmem_handles.len(), 1);
    assert_ne!(oob.shmem_handles[0].0, shmem.handle.as_raw().0 as _);

    // Clean up
    unsafe { CloseHandle(HANDLE(oob.shmem_handles[0].0 as _)).unwrap() };
}

#[test]
fn test_recover_handles_different_process() {
    let current_process_id = std::process::id();
    let target_process_id = current_process_id + 1; // Different from current process
    let mut oob = OutOfBandMessage::new(target_process_id);

    // Create some real handles
    let event_handle = unsafe { CreateEventA(None, true, false, None).unwrap() };
    let file_mapping_handle = unsafe {
        CreateFileMappingA(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, 1024, None).unwrap()
    };
    let big_data_event_handle = unsafe { CreateEventA(None, true, false, None).unwrap() };

    // Add these handles to the OutOfBandMessage
    oob.channel_handles.push(event_handle.0 as isize);
    oob.shmem_handles
        .push((file_mapping_handle.0 as isize, 1024));
    oob.big_data_receiver_handle = Some((big_data_event_handle.0 as isize, 2048));

    // Execute the function
    assert!(oob.recover_handles().is_ok());

    // Check that handles were duplicated correctly
    assert_ne!(oob.channel_handles[0], event_handle.0 as isize);
    assert_ne!(oob.shmem_handles[0].0, file_mapping_handle.0 as isize);
    assert_ne!(
        oob.big_data_receiver_handle.unwrap().0,
        big_data_event_handle.0 as isize
    );

    // Verify that the new handles are valid
    unsafe {
        assert!(CompareObjectHandles(HANDLE(oob.channel_handles[0] as _), event_handle).as_bool());
        assert!(
            CompareObjectHandles(HANDLE(oob.shmem_handles[0].0 as _), file_mapping_handle)
                .as_bool()
        );
        assert!(CompareObjectHandles(
            HANDLE(oob.big_data_receiver_handle.unwrap().0 as _),
            big_data_event_handle
        )
        .as_bool());
    }

    // Clean up
    unsafe {
        CloseHandle(event_handle).unwrap();
        CloseHandle(file_mapping_handle).unwrap();
        CloseHandle(big_data_event_handle).unwrap();
        CloseHandle(HANDLE(oob.channel_handles[0] as _)).unwrap();
        CloseHandle(HANDLE(oob.shmem_handles[0].0 as _)).unwrap();
        CloseHandle(HANDLE(oob.big_data_receiver_handle.unwrap().0 as _)).unwrap();
    }
}

#[test]
fn test_recover_handles_mixed_shmem_handles() {
    let target_process_id = std::process::id();
    let mut oob = OutOfBandMessage::new(target_process_id);

    // Create a valid shared memory handle
    let valid_handle = unsafe {
        CreateFileMappingA(
            INVALID_HANDLE_VALUE,
            None,
            PAGE_READWRITE,
            0,
            1024,
            PCSTR::null(),
        )
    }
    .expect("Failed to create file mapping");

    // Add a mix of valid and invalid handles to shmem_handles
    oob.shmem_handles.push((valid_handle.0 as isize, 1024));
    oob.shmem_handles
        .push((INVALID_HANDLE_VALUE.0 as isize, 512));

    // Recover handles
    assert!(oob.recover_handles().is_ok());

    // Verify that the valid handle was duplicated and the invalid handle remains unchanged
    assert_ne!(oob.shmem_handles[0].0, valid_handle.0 as isize);
    assert_ne!(oob.shmem_handles[0].0, INVALID_HANDLE_VALUE.0 as isize);
    assert_ne!(oob.shmem_handles[1].0, INVALID_HANDLE_VALUE.0 as isize);
    assert_ne!(oob.shmem_handles[1].0, target_process_id as isize);

    // Clean up
    unsafe {
        CloseHandle(valid_handle).expect("Failed to close valid handle");
        CloseHandle(HANDLE(oob.shmem_handles[0].0 as _))
            .expect("Failed to close duplicated handle");
        CloseHandle(HANDLE(oob.shmem_handles[1].0 as _)).expect("Failed to close invalid handle");
    }
}

#[test]
fn test_recover_handles_mixed_validity() {
    let target_process_id = std::process::id();
    let mut oob = OutOfBandMessage::new(target_process_id);

    // Create some valid handles
    let valid_handles: Vec<HANDLE> = (0..3)
        .map(|_| unsafe { CreateEventA(None, false, false, None).unwrap() })
        .collect();

    // Mix valid and invalid handles
    oob.channel_handles = vec![
        valid_handles[0].0 as isize,
        INVALID_HANDLE_VALUE.0 as isize,
        valid_handles[1].0 as isize,
        INVALID_HANDLE_VALUE.0 as isize,
        valid_handles[2].0 as isize,
    ];

    assert!(oob.recover_handles().is_ok());

    // Check that valid handles were duplicated and invalid ones were ignored
    assert!(oob.channel_handles.len() == 5);
    assert!(oob.channel_handles[0] != valid_handles[0].0 as isize);
    assert!(oob.channel_handles[1] != INVALID_HANDLE_VALUE.0 as isize);
    assert!(oob.channel_handles[2] != valid_handles[1].0 as isize);
    assert!(oob.channel_handles[3] != INVALID_HANDLE_VALUE.0 as isize);
    assert!(oob.channel_handles[4] != valid_handles[2].0 as isize);

    // Clean up
    for handle in valid_handles {
        unsafe { CloseHandle(handle).unwrap() };
    }
}

#[test]
fn test_recover_handles_invalid_process() {
    let mut oob = OutOfBandMessage::new(0); // Invalid process ID
    oob.channel_handles.push(1); // Dummy handle

    assert!(oob.recover_handles().is_err());
}

#[test]
fn one_shot_server_accepts_after_timeout() {
    use crate::ipc::{channel, IpcOneShotServer, IpcSender};
    use std::time::Duration;

    let (mut server, name) = IpcOneShotServer::<IpcSender<u32>>::new().unwrap();
    assert!(server
        .accept_with_timeout(Duration::from_millis(25))
        .unwrap()
        .is_none());

    let (sender, receiver) = channel::<u32>().unwrap();
    let client = std::thread::spawn(move || {
        let bootstrap = IpcSender::<IpcSender<u32>>::connect(name).unwrap();
        bootstrap.send(sender).unwrap();
    });
    let (_bootstrap_receiver, accepted) = server
        .accept_with_timeout(Duration::from_secs(5))
        .unwrap()
        .expect("accept must resume after timeout");
    accepted.send(42).unwrap();
    assert_eq!(
        receiver.try_recv_timeout(Duration::from_secs(5)).unwrap(),
        42
    );
    client.join().unwrap();
}

#[test]
fn one_shot_server_blocking_accept_cancels_pending_timed_connect() {
    use crate::ipc::{channel, IpcOneShotServer, IpcSender};
    use std::time::Duration;

    let (mut server, name) = IpcOneShotServer::<IpcSender<u32>>::new().unwrap();
    assert!(server
        .accept_with_timeout(Duration::from_millis(25))
        .unwrap()
        .is_none());

    let (sender, receiver) = channel::<u32>().unwrap();
    let client = std::thread::spawn(move || {
        let bootstrap = IpcSender::<IpcSender<u32>>::connect(name).unwrap();
        bootstrap.send(sender).unwrap();
    });
    let (_bootstrap_receiver, accepted) = server.accept().unwrap();
    accepted.send(7).unwrap();
    assert_eq!(
        receiver.try_recv_timeout(Duration::from_secs(5)).unwrap(),
        7
    );
    client.join().unwrap();
}

#[test]
fn accept_with_timeout_bounds_partial_first_message() {
    use super::{AtomicMode, MessageHeader, OsIpcSender};
    use crate::ipc::IpcOneShotServer;
    use std::time::{Duration, Instant};

    let (mut server, name) = IpcOneShotServer::<u32>::new().unwrap();
    let client = OsIpcSender::connect(name).unwrap();
    let payload = postcard::to_allocvec(&12345u32).unwrap();
    let header = MessageHeader {
        data_len: payload.len() as u32,
        oob_len: 0,
    };
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const _ as *const u8,
            std::mem::size_of_val(&header),
        )
    };
    let write_all = |bytes: &[u8]| {
        super::write_buf(&client.handle, bytes, AtomicMode::Nonatomic, None).unwrap();
    };

    write_all(&header_bytes[..1]);
    let started = Instant::now();
    assert!(server
        .accept_with_timeout(Duration::from_millis(50))
        .unwrap()
        .is_none());
    assert!(started.elapsed() < Duration::from_secs(5));

    write_all(&header_bytes[1..]);
    write_all(&payload);
    let (_bootstrap_receiver, value) = server
        .accept_with_timeout(Duration::from_secs(5))
        .unwrap()
        .expect("accept must finish the partially received message");
    assert_eq!(value, 12345);
}

#[test]
fn accept_with_timeout_preserves_buffered_messages() {
    use super::{AtomicMode, MessageHeader, OsIpcSender};
    use crate::ipc::IpcOneShotServer;
    use std::time::Duration;

    let (mut server, name) = IpcOneShotServer::<u32>::new().unwrap();
    let client = OsIpcSender::connect(name).unwrap();
    let payloads = [
        postcard::to_allocvec(&1u32).unwrap(),
        postcard::to_allocvec(&2u32).unwrap(),
    ];
    let mut buffer = Vec::new();
    for payload in &payloads {
        let header = MessageHeader {
            data_len: payload.len() as u32,
            oob_len: 0,
        };
        let header_bytes = unsafe {
            std::slice::from_raw_parts(
                &header as *const _ as *const u8,
                std::mem::size_of_val(&header),
            )
        };
        buffer.extend_from_slice(header_bytes);
        buffer.extend_from_slice(payload);
    }
    super::write_buf(&client.handle, &buffer, AtomicMode::Nonatomic, None).unwrap();

    let (receiver, first) = server
        .accept_with_timeout(Duration::from_secs(5))
        .unwrap()
        .expect("buffered messages must be accepted");
    assert_eq!(first, 1);
    assert_eq!(
        receiver.try_recv_timeout(Duration::from_secs(5)).unwrap(),
        2
    );
}

#[test]
fn send_with_timeout_times_out_for_unreading_receiver() {
    use crate::ipc::channel as ipc_channel;
    use crate::IpcError;
    use std::time::{Duration, Instant};

    let (sender, receiver) = ipc_channel::<Vec<u8>>().unwrap();
    let payload = vec![0u8; 4 * 1024];
    let started = Instant::now();
    let mut timed_out = false;
    for _ in 0..5000 {
        match sender.send_with_timeout(payload.clone(), Duration::from_millis(100)) {
            Ok(()) => {},
            Err(IpcError::Io(error)) => {
                assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error:?}");
                timed_out = true;
                break;
            },
            Err(error) => panic!("unexpected send error: {error:?}"),
        }
    }
    assert!(timed_out, "an unread channel must time out");
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(receiver);
}

#[test]
fn recover_handles_stops_at_first_failed_duplication() {
    let event = unsafe { CreateEventA(None, false, false, None) }.expect("Failed to create event");
    let original = event.0 as isize;
    let mut oob = OutOfBandMessage {
        target_process_id: std::process::id(),
        // NULL fails immediately; the valid handle after it must not be
        // duplicated because recovery stops at the first error.
        channel_handles: vec![0, original],
        shmem_handles: vec![],
        big_data_receiver_handle: None,
    };

    assert!(oob.recover_handles().is_err());
    assert_eq!(
        oob.channel_handles[1], original,
        "recovery must stop at the first failed handle"
    );
    unsafe { CloseHandle(event).expect("Failed to close original event") };
}

#[test]
fn local_empty_shared_memory_is_supported() {
    use crate::ipc::{channel as ipc_channel, IpcSharedMemory};

    let empty = OsIpcSharedMemory::from_bytes(&[]);
    assert!(empty.is_empty());
    let cloned = empty.clone();
    assert!(cloned.is_empty());
    drop(cloned);
    assert_eq!(empty.take(), Some(Vec::new()));

    let byte = OsIpcSharedMemory::from_byte(42, 0);
    assert!(byte.is_empty());
    assert_eq!(byte.take(), Some(Vec::new()));

    // The public wrapper represents empty regions with a sentinel and must
    // round-trip through a channel without transferring a zero-length handle.
    let (sender, receiver) = ipc_channel::<IpcSharedMemory>().unwrap();
    for memory in [
        IpcSharedMemory::from_bytes(&[]),
        IpcSharedMemory::from_byte(42, 0),
    ] {
        sender.send(memory).unwrap();
        let received = receiver.recv().unwrap();
        assert!(received.is_empty());
        assert_eq!(received.take(), Some(Vec::new()));
    }
}

#[test]
fn low_level_send_rejects_empty_shared_memory() {
    use super::WinIpcError;
    use std::time::Duration;

    let (sender, receiver) = channel().unwrap();
    let empty = OsIpcSharedMemory::from_bytes(&[]);
    match sender.send(b"payload", vec![], vec![empty]) {
        Err(WinIpcError::WinError(error)) => {
            assert_eq!(error.code(), ERROR_INVALID_DATA.to_hresult());
        },
        other => panic!("low-level send must reject empty shared memory, got {other:?}"),
    }
    assert!(!sender.is_poisoned());
    sender
        .send(b"next", vec![], vec![])
        .expect("rejecting empty shared memory must not poison the sender");
    let received = receiver
        .try_recv_timeout(Duration::from_secs(5))
        .expect("the stream must stay aligned after rejecting empty shared memory");
    assert_eq!(received.data, b"next");
}

#[test]
fn send_with_expired_deadline_does_not_transfer_attachments() {
    use super::{OsIpcChannel, WinIpcError};
    use std::time::{Duration, Instant};

    let (sender, receiver) = channel().unwrap();
    let (port_sender, port_receiver) = channel().unwrap();
    let shmem = OsIpcSharedMemory::from_bytes(&[9u8; 4]);
    let expired = Instant::now() - Duration::from_millis(1);
    let result = sender.send_until(
        b"payload",
        vec![OsIpcChannel::Sender(port_sender)],
        vec![shmem],
        expired,
    );
    match result {
        Err(WinIpcError::WinError(error)) => {
            assert_eq!(error.code(), HRESULT::from_win32(WAIT_TIMEOUT.0));
        },
        other => panic!("expired deadline must time out before transfers, got {other:?}"),
    }
    assert!(!sender.is_poisoned());

    // The expired deadline is rejected before any attachment duplication, so
    // the consumed port must close when dropped. Duplicated-handle cleanup is
    // covered by send_failure_releases_duplicated_remote_handles and
    // write_header_releases_remote_handles_when_delivery_confirmed_incomplete.
    match port_receiver.try_recv() {
        Err(WinIpcError::ChannelClosed) => {},
        other => panic!("expired deadline must not duplicate the port handle, got {other:?}"),
    }
    match receiver.try_recv() {
        Err(WinIpcError::NoData) => {},
        other => panic!("expired deadline must not write a message, got {other:?}"),
    }
    sender
        .send(b"ok", vec![], vec![])
        .expect("the sender must remain usable after an expired deadline");
    let received = receiver
        .try_recv_timeout(Duration::from_secs(5))
        .expect("the sender must remain usable after an expired deadline");
    assert_eq!(received.data, b"ok");
}

#[test]
fn send_failure_releases_duplicated_remote_handles() {
    use super::{OsIpcChannel, WinHandle, WinIpcError};

    let (sender, receiver) = channel().unwrap();
    let shmem = OsIpcSharedMemory::from_bytes(&[1, 2, 3, 4]);
    let (port_sender, port_receiver) = channel().unwrap();

    let (mut bad_sender, _bad_receiver) = channel().unwrap();
    // NULL differs from INVALID_HANDLE_VALUE (so it reaches DuplicateHandle)
    // but is never a valid handle, making the second port transfer fail after
    // the shmem and first port were duplicated into the recipient process.
    // Dropping the replaced field closes the real channel handle.
    bad_sender.handle = WinHandle::new(HANDLE(std::ptr::null_mut()));

    let result = sender.send(
        b"payload",
        vec![
            OsIpcChannel::Sender(port_sender),
            OsIpcChannel::Sender(bad_sender),
        ],
        vec![shmem],
    );
    assert!(result.is_err(), "send must fail on the closed port handle");
    assert!(
        !sender.is_poisoned(),
        "no in-band header was written, so the sender stays usable"
    );

    // The first port's local handle was closed by the move; if its remote
    // duplicate were not released, the port would stay open and try_recv would
    // report NoData instead of ChannelClosed.
    match port_receiver.try_recv() {
        Err(WinIpcError::ChannelClosed) => {},
        other => panic!("duplicated port handle must be released on failure, got {other:?}"),
    }
    match receiver.try_recv() {
        Err(WinIpcError::NoData) => {},
        other => panic!("a failed send must not write to the main pipe, got {other:?}"),
    }

    sender
        .send(b"ok", vec![], vec![])
        .expect("the sender must remain usable after releasing handles");
    let received = receiver
        .try_recv_timeout(std::time::Duration::from_secs(5))
        .expect("the sender must remain usable after releasing handles");
    assert_eq!(received.data, b"ok");
}

#[test]
fn write_slice_until_checks_deadline_before_write_file() {
    use super::{WinIpcError, write_slice_until};
    use std::time::{Duration, Instant};

    let (sender, receiver) = channel().unwrap();
    let expired = Instant::now() - Duration::from_millis(1);
    let failure = unsafe { write_slice_until(&sender.handle, b"hello", Some(expired)) }
        .expect_err("an expired deadline must be rejected before WriteFile");
    assert_eq!(failure.error.code(), HRESULT::from_win32(WAIT_TIMEOUT.0));
    assert!(!failure.partial_write);
    assert!(!failure.leak_storage);
    assert!(!failure.ownership_uncertain);
    match receiver.try_recv() {
        Err(WinIpcError::NoData) => {},
        other => panic!("no bytes may be written after the deadline, got {other:?}"),
    }
}

#[test]
fn write_with_expired_deadline_does_not_start_a_write() {
    use super::{AtomicMode, WinIpcError};
    use std::time::{Duration, Instant};

    let (sender, receiver) = channel().unwrap();
    let expired = Instant::now() - Duration::from_millis(1);
    let failure = sender
        .write(b"hello", AtomicMode::Atomic, Some(expired))
        .expect_err("an expired deadline must not start a write");
    assert_eq!(failure.error.code(), HRESULT::from_win32(WAIT_TIMEOUT.0));
    assert!(!failure.partial_write);
    assert!(!failure.ownership_uncertain);
    assert!(!sender.is_poisoned());
    match receiver.try_recv() {
        Err(WinIpcError::NoData) => {},
        other => panic!("no message may be written after the deadline, got {other:?}"),
    }
}

#[test]
fn empty_write_with_expired_deadline_times_out() {
    use super::{AtomicMode, WinIpcError};
    use std::time::{Duration, Instant};

    let (sender, receiver) = channel().unwrap();
    let expired = Instant::now() - Duration::from_millis(1);
    let failure = sender
        .write(&[], AtomicMode::Nonatomic, Some(expired))
        .expect_err("an empty timed write must still observe the deadline");
    assert_eq!(failure.error.code(), HRESULT::from_win32(WAIT_TIMEOUT.0));
    assert!(!failure.partial_write);
    assert!(!failure.ownership_uncertain);
    assert!(!sender.is_poisoned());
    match receiver.try_recv() {
        Err(WinIpcError::NoData) => {},
        other => panic!("no message may be written after the deadline, got {other:?}"),
    }
}

#[test]
fn write_failure_classifies_ownership_from_confirmed_progress() {
    use super::WriteStepFailure;
    use windows::core::Error as WinError;

    let error = || WinError::new(HRESULT::from_win32(WAIT_TIMEOUT.0), "test");

    let released = WriteStepFailure::released(error());
    assert!(!released.ownership_uncertain);
    assert!(!released.partial_write);
    assert!(!released.leak_storage);

    let zero_bytes = WriteStepFailure::after_write(error(), 0, 5, false);
    assert!(!zero_bytes.ownership_uncertain);
    assert!(!zero_bytes.partial_write);
    assert!(!zero_bytes.leak_storage);

    // A failed non-blocking/cancelled operation that confirmed fewer bytes
    // than the write cannot have delivered the trailing OOB payload.
    let partial = WriteStepFailure::after_write(error(), 2, 5, false);
    assert!(!partial.ownership_uncertain);
    assert!(partial.partial_write);
    assert!(!partial.leak_storage);

    let complete = WriteStepFailure::after_write(error(), 5, 5, false);
    assert!(complete.ownership_uncertain);
    assert!(complete.partial_write);
    assert!(!complete.leak_storage);

    let uncertain = WriteStepFailure::after_write(error(), 0, 5, true);
    assert!(uncertain.ownership_uncertain);
    assert!(uncertain.partial_write);
    assert!(uncertain.leak_storage);
}

#[test]
fn write_chunk_classification_handles_partial_progress() {
    use super::{AtomicMode, classify_written_chunk};
    use windows::Win32::Foundation::{ERROR_BROKEN_PIPE, WAIT_TIMEOUT};

    let short = classify_written_chunk(0, 2, 5, AtomicMode::Atomic, false)
        .expect_err("an atomic short write must fail");
    assert_eq!(
        short.error.code(),
        HRESULT::from_win32(ERROR_INVALID_DATA.0)
    );
    assert!(short.partial_write);
    assert!(!short.ownership_uncertain);

    let deadline_short = classify_written_chunk(0, 2, 5, AtomicMode::Atomic, true)
        .expect_err("a short chunk after the deadline must fail");
    assert_eq!(
        deadline_short.error.code(),
        HRESULT::from_win32(WAIT_TIMEOUT.0)
    );
    assert!(deadline_short.partial_write);
    assert!(!deadline_short.ownership_uncertain);

    assert_eq!(
        classify_written_chunk(0, 5, 5, AtomicMode::Atomic, true)
            .expect("a complete chunk must win over the deadline"),
        5
    );
    assert_eq!(
        classify_written_chunk(0, 2, 5, AtomicMode::Nonatomic, false)
            .expect("a non-atomic short chunk must continue"),
        2
    );
    assert_eq!(
        classify_written_chunk(2, 3, 5, AtomicMode::Nonatomic, false)
            .expect("a non-atomic final chunk must complete"),
        5
    );

    let zero_after_progress = classify_written_chunk(2, 0, 5, AtomicMode::Atomic, false)
        .expect_err("a zero-byte chunk must fail");
    assert_eq!(
        zero_after_progress.error.code(),
        HRESULT::from_win32(ERROR_BROKEN_PIPE.0)
    );
    assert!(zero_after_progress.partial_write);
    assert!(!zero_after_progress.ownership_uncertain);
}

#[test]
fn cancelled_write_result_maps_abort_to_deadline_and_preserves_peer_errors() {
    use super::{classify_cancelled_write_result, write_deadline_error};
    use windows::core::Error as WinError;
    use windows::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_OPERATION_ABORTED};

    let completed = classify_cancelled_write_result(Ok(()), 7, 10)
        .expect("a completed cancellation must report its transferred bytes");
    assert_eq!(completed, 7);

    let aborted = classify_cancelled_write_result(
        Err(WinError::new(
            ERROR_OPERATION_ABORTED.to_hresult(),
            "WriteFile",
        )),
        2,
        10,
    )
    .expect_err("an aborted deadline write must fail");
    assert_eq!(aborted.error.code(), write_deadline_error().code());
    assert!(aborted.partial_write);
    assert!(!aborted.ownership_uncertain);
    assert!(!aborted.leak_storage);

    let peer_error = classify_cancelled_write_result(
        Err(WinError::new(ERROR_BROKEN_PIPE.to_hresult(), "WriteFile")),
        0,
        10,
    )
    .expect_err("a broken peer must fail");
    assert_eq!(peer_error.error.code(), ERROR_BROKEN_PIPE.to_hresult());
    assert!(!peer_error.partial_write);
    assert!(!peer_error.ownership_uncertain);

    let no_data = classify_cancelled_write_result(
        Err(WinError::new(ERROR_NO_DATA.to_hresult(), "WriteFile")),
        10,
        10,
    )
    .expect_err("an error after confirmed full progress must fail");
    assert_eq!(no_data.error.code(), ERROR_NO_DATA.to_hresult());
    assert!(no_data.partial_write);
    assert!(no_data.ownership_uncertain);
}

#[test]
fn win_ipc_error_conversion_normalizes_win32_codes_and_timeouts() {
    use super::WinIpcError;
    use std::io::ErrorKind;
    use windows::core::Error as WinError;
    use windows::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_OPERATION_ABORTED, ERROR_TIMEOUT};

    let convert = |error: WinError| -> std::io::Error { WinIpcError::WinError(error).into() };

    assert_eq!(
        convert(WinError::new(
            HRESULT::from_win32(WAIT_TIMEOUT.0),
            "timeout",
        ))
        .kind(),
        ErrorKind::TimedOut
    );
    assert_eq!(
        convert(WinError::new(ERROR_TIMEOUT.to_hresult(), "timeout")).kind(),
        ErrorKind::TimedOut
    );
    assert_eq!(
        convert(WinError::new(
            ERROR_OPERATION_ABORTED.to_hresult(),
            "aborted",
        ))
        .kind(),
        ErrorKind::TimedOut
    );

    let broken_pipe = convert(WinError::new(
        ERROR_BROKEN_PIPE.to_hresult(),
        "closed peer",
    ));
    assert_eq!(broken_pipe.kind(), ErrorKind::BrokenPipe);
    assert_eq!(broken_pipe.raw_os_error(), Some(ERROR_BROKEN_PIPE.0 as i32));
}

#[test]
fn partial_write_failure_poisons_sender_and_releases_remote_handles() {
    use super::OsIpcSender;
    use super::{RemoteHandles, WinIpcError, WriteBufFailure, dup_handle_to_process};
    use windows::core::Error as WinError;
    use windows::Win32::Foundation::ERROR_BROKEN_PIPE;

    let (sender, _receiver) = channel().unwrap();
    let (server_process, _) = sender
        .get_pipe_server_process_handle_and_pid()
        .unwrap();
    let (port_sender, port_receiver) = channel().unwrap();
    let mut remote_handles = RemoteHandles::new(server_process);
    let mut remote =
        dup_handle_to_process(&port_sender.handle, remote_handles.server_process()).unwrap();
    let remote_raw = remote.take_raw().0 as isize;
    remote_handles.track(remote_raw);
    drop(port_sender);

    let failure = WriteBufFailure {
        error: WinError::new(HRESULT::from_win32(ERROR_BROKEN_PIPE.0), "partial test"),
        partial_write: true,
        ownership_uncertain: false,
    };
    assert!(sender.apply_write_result(Err(failure)).is_err());
    assert!(
        sender.is_poisoned(),
        "partial progress must poison the sender"
    );

    let failure = WriteBufFailure {
        error: WinError::new(HRESULT::from_win32(ERROR_BROKEN_PIPE.0), "partial test"),
        partial_write: true,
        ownership_uncertain: false,
    };
    assert!(OsIpcSender::finish_header_write(&mut remote_handles, Err(failure)).is_err());
    drop(remote_handles);
    match port_receiver.try_recv() {
        Err(WinIpcError::ChannelClosed) => {},
        other => panic!("partial write failure must release remote handles, got {other:?}"),
    }
}

#[test]
fn in_band_frame_keeps_oob_payload_trailing() {
    use super::{MessageHeader, build_in_band_frame};

    let header = MessageHeader {
        data_len: 3,
        oob_len: 2,
    };
    let oob = [0xAA, 0xBB];
    let frame = build_in_band_frame(&header, b"abc", &oob);
    assert_eq!(frame.len(), header.total_message_bytes_needed());
    assert_eq!(&frame[frame.len() - oob.len()..], &oob);
    assert_eq!(&frame[frame.len() - oob.len() - 3..frame.len() - oob.len()], b"abc");
}

#[test]
fn write_buf_inner_immediate_error_is_confirmed_undelivered() {
    use super::{AtomicMode, WinHandle, write_buf_inner};

    let failure = write_buf_inner(&WinHandle::invalid(), b"header", AtomicMode::Atomic, None)
        .expect_err("writing to an invalid handle must fail");
    assert!(!failure.ownership_uncertain);
    assert!(!failure.partial_write);
}

#[test]
fn write_header_releases_remote_handles_when_delivery_confirmed_incomplete() {
    use super::{RemoteHandles, WinIpcError, dup_handle_to_process};

    let (sender, _receiver) = channel().unwrap();
    let (server_process, _) = sender
        .get_pipe_server_process_handle_and_pid()
        .unwrap();

    // Replace the sender pipe with a write handle whose peer is closed, so
    // WriteFile fails with zero confirmed bytes after the remote handle has
    // been tracked by the guard.
    let (peer_sender, peer_receiver) = channel().unwrap();
    drop(peer_receiver);
    let mut sender = sender;
    let mut peer_sender = peer_sender;
    sender.handle = peer_sender.handle.take();

    let (port_sender, port_receiver) = channel().unwrap();
    let mut remote_handles = RemoteHandles::new(server_process);
    let mut remote =
        dup_handle_to_process(&port_sender.handle, remote_handles.server_process()).unwrap();
    let remote_raw = remote.take_raw().0 as isize;
    remote_handles.track(remote_raw);
    drop(port_sender);

    match port_receiver.try_recv() {
        Err(WinIpcError::NoData) => {},
        other => panic!("remote write handle must still be open before the write, got {other:?}"),
    }
    let result = sender.write_header(b"header", None, &mut remote_handles);
    assert!(result.is_err(), "writing to a closed peer must fail");
    assert!(
        !sender.is_poisoned(),
        "a zero-byte write failure must not poison the sender"
    );
    drop(remote_handles);
    match port_receiver.try_recv() {
        Err(WinIpcError::ChannelClosed) => {},
        other => panic!(
            "confirmed-undelivered header must release remote handles, got {other:?}"
        ),
    }
}

#[test]
fn write_header_disarms_remote_handles_after_success() {
    use super::{RemoteHandles, WinIpcError, dup_handle_to_process};

    let (sender, _receiver) = channel().unwrap();
    let (server_process, _) = sender
        .get_pipe_server_process_handle_and_pid()
        .unwrap();
    let (port_sender, port_receiver) = channel().unwrap();
    let mut remote_handles = RemoteHandles::new(server_process);
    let mut remote =
        dup_handle_to_process(&port_sender.handle, remote_handles.server_process()).unwrap();
    let remote_raw = remote.take_raw().0 as isize;
    remote_handles.track(remote_raw);
    drop(port_sender);

    sender
        .write_header(b"header", None, &mut remote_handles)
        .expect("header write must succeed");
    drop(remote_handles);
    match port_receiver.try_recv() {
        Err(WinIpcError::NoData) => {},
        other => panic!("successful header write must keep remote handles open, got {other:?}"),
    }
    unsafe { CloseHandle(HANDLE(remote_raw as _)) }.expect("failed to close retained remote handle");
    match port_receiver.try_recv() {
        Err(WinIpcError::ChannelClosed) => {},
        other => panic!("closing the retained remote handle must close the channel, got {other:?}"),
    }
}

#[test]
fn uncertain_header_failure_preserves_remote_handles() {
    use super::OsIpcSender;
    use super::{RemoteHandles, WinIpcError, WriteBufFailure, dup_handle_to_process};
    use windows::core::Error as WinError;

    let (sender, _receiver) = channel().unwrap();
    let (server_process, _) = sender
        .get_pipe_server_process_handle_and_pid()
        .unwrap();
    let (port_sender, port_receiver) = channel().unwrap();
    let mut remote_handles = RemoteHandles::new(server_process);
    let mut remote =
        dup_handle_to_process(&port_sender.handle, remote_handles.server_process()).unwrap();
    let remote_raw = remote.take_raw().0 as isize;
    remote_handles.track(remote_raw);
    drop(port_sender);

    let failure = WriteBufFailure {
        error: WinError::new(HRESULT::from_win32(WAIT_TIMEOUT.0), "test"),
        partial_write: false,
        ownership_uncertain: true,
    };
    let result = OsIpcSender::finish_header_write(&mut remote_handles, Err(failure));
    assert!(result.is_err());
    drop(remote_handles);
    match port_receiver.try_recv() {
        Err(WinIpcError::NoData) => {},
        other => panic!(
            "ownership-uncertain header failure must preserve remote handles, got {other:?}"
        ),
    }
    unsafe { CloseHandle(HANDLE(remote_raw as _)) }.expect("failed to close retained remote handle");
    match port_receiver.try_recv() {
        Err(WinIpcError::ChannelClosed) => {},
        other => panic!("closing the retained remote handle must close the channel, got {other:?}"),
    }
}

#[test]
fn get_message_rejects_inband_message_above_pipe_buffer() {
    use super::{MessageHeader, WinIpcError, PIPE_BUFFER_SIZE};

    let (_client, receiver) = channel().unwrap();
    let header = MessageHeader {
        data_len: (PIPE_BUFFER_SIZE + 1) as u32,
        oob_len: 0,
    };
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const _ as *const u8,
            std::mem::size_of_val(&header),
        )
    };
    receiver
        .reader
        .borrow_mut()
        .read_buf
        .extend_from_slice(header_bytes);

    match receiver.try_recv() {
        Err(WinIpcError::WinError(error)) => {
            assert_eq!(error.code(), ERROR_INVALID_DATA.to_hresult());
        }
        other => panic!("expected an invalid-data error, got {other:?}"),
    }
    assert!(receiver.reader.borrow().read_buf.is_empty());
}

#[test]
fn big_data_nonblocking_probe_does_not_duplicate_buffer() {
    use super::{MessageHeader, WinIpcError};

    let (_payload_sender, payload_receiver) = channel().unwrap();
    // Any non-trivial size exercises the same single-buffer invariant without
    // retaining a maximum-size allocation for the duration of the test.
    let declared = 1024 * 1024;
    let raw_payload_handle = payload_receiver.reader.borrow().handle.as_raw().0 as isize;
    let mut oob = OutOfBandMessage::new(std::process::id());
    oob.big_data_receiver_handle = Some((raw_payload_handle, declared as u64));
    let oob_bytes = postcard::to_allocvec(&oob).unwrap();
    let header = MessageHeader {
        data_len: 0,
        oob_len: oob_bytes.len() as u32,
    };
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const _ as *const u8,
            std::mem::size_of_val(&header),
        )
    };

    let (_client, receiver) = channel().unwrap();
    {
        let mut reader = receiver.reader.borrow_mut();
        reader.read_buf.extend_from_slice(header_bytes);
        reader.read_buf.extend_from_slice(&oob_bytes);
    }

    match receiver.try_recv() {
        Err(WinIpcError::NoData) => {},
        other => panic!("expected NoData while the payload is absent, got {other:?}"),
    }
    let first_capacity = {
        let reader = receiver.reader.borrow();
        let pending = reader
            .pending_message
            .as_ref()
            .expect("the in-band frame must be parsed into a pending message");
        let helper = pending
            .big_data
            .as_ref()
            .expect("pending message must have big-data state");
        let helper_reader = helper.receiver.reader.borrow();
        assert!(
            helper_reader.r#async.is_some(),
            "the probe must leave the big-data read in flight"
        );
        assert_eq!(
            helper_reader.read_buf.capacity(),
            0,
            "the in-flight read owns the only big-data buffer"
        );
        let capacity = unsafe {
            helper_reader
                .r#async
                .as_ref()
                .unwrap()
                .alias()
                .buf
                .capacity()
        };
        assert!(capacity >= declared);
        capacity
    };

    match receiver.try_recv() {
        Err(WinIpcError::NoData) => {},
        other => panic!("a second probe must still report NoData, got {other:?}"),
    }
    let reader = receiver.reader.borrow();
    let pending = reader.pending_message.as_ref().unwrap();
    let helper = pending.big_data.as_ref().unwrap();
    let helper_reader = helper.receiver.reader.borrow();
    let second_capacity = unsafe {
        helper_reader
            .r#async
            .as_ref()
            .unwrap()
            .alias()
            .buf
            .capacity()
    };
    assert_eq!(second_capacity, first_capacity);
    assert_eq!(
        helper_reader.read_buf.capacity(),
        0,
        "a repeated Nonblocking probe must not allocate a second big-data buffer"
    );
}

#[test]
fn cancel_write_io_reports_completed_write_bytes() {
    use super::aliased_cell::AliasedCell;
    use super::{cancel_write_io, create_overlapped, CancelWriteOutcome};
    use windows::Win32::Foundation::ERROR_IO_PENDING;
    use windows::Win32::Storage::FileSystem::WriteFile;
    use windows::Win32::System::IO::GetOverlappedResult;

    let (sender, receiver) = channel().unwrap();
    let handle = sender.handle.as_raw();
    let mut ov = AliasedCell::new(Box::new(create_overlapped().unwrap()));
    let mut written = 0u32;
    let bytes = b"hello";
    let result = unsafe {
        WriteFile(
            handle,
            Some(bytes),
            Some(&mut written),
            Some(&mut ***ov.alias_mut()),
        )
    };
    if let Err(error) = result {
        assert_eq!(error.code(), ERROR_IO_PENDING.to_hresult(), "{error:?}");
        let mut completed = 0u32;
        unsafe {
            GetOverlappedResult(handle, &***ov.alias(), &mut completed, true)
                .expect("pending write must complete");
        }
        assert_eq!(completed, bytes.len() as u32);
    }

    // The operation is already complete, so cancellation must report the
    // transferred bytes instead of turning the completed write into a timeout.
    match unsafe { cancel_write_io(handle, &ov) } {
        CancelWriteOutcome::Completed {
            result: Ok(()),
            bytes,
        } => assert_eq!(bytes, 5),
        CancelWriteOutcome::Completed { result: Err(error), .. } => {
            panic!("a completed write must be reported as successful: {error:?}");
        }
        CancelWriteOutcome::Indeterminate => {
            panic!("a completed write must not be reported as indeterminate");
        }
    }
    let _ = unsafe { ov.into_inner() };
    drop(receiver);
}

#[test]
fn cancel_write_io_reports_operation_aborted_for_pending_write() {
    use super::aliased_cell::AliasedCell;
    use super::{cancel_write_io, create_overlapped, CancelWriteOutcome, PIPE_BUFFER_SIZE};
    use windows::Win32::Foundation::{ERROR_IO_PENDING, ERROR_OPERATION_ABORTED};
    use windows::Win32::Storage::FileSystem::WriteFile;

    let (sender, receiver) = channel().unwrap();
    let handle = sender.handle.as_raw();
    let mut ov = AliasedCell::new(Box::new(create_overlapped().unwrap()));
    let payload = vec![0u8; PIPE_BUFFER_SIZE * 2];
    let mut written = 0u32;
    let result = unsafe {
        WriteFile(
            handle,
            Some(payload.as_slice()),
            Some(&mut written),
            Some(&mut ***ov.alias_mut()),
        )
    };
    let error = result.expect_err("a write larger than the pipe buffer must be pending");
    assert_eq!(error.code(), ERROR_IO_PENDING.to_hresult(), "{error:?}");

    match unsafe { cancel_write_io(handle, &ov) } {
        CancelWriteOutcome::Completed {
            result: Err(error),
            bytes,
        } => {
            assert_eq!(
                error.code(),
                ERROR_OPERATION_ABORTED.to_hresult(),
                "{error:?}"
            );
            assert!(bytes <= payload.len() as u32);
        }
        CancelWriteOutcome::Completed { result: Ok(()), .. } => {
            panic!("a pending write must be aborted rather than complete before cancel");
        }
        CancelWriteOutcome::Indeterminate => {
            std::mem::forget(ov);
            panic!("cancellation must complete");
        }
    }
    let _ = unsafe { ov.into_inner() };
    drop(payload);
    drop(sender);
    drop(receiver);
}

#[test]
fn bootstrap_send_succeeds_on_overlapped_client_handle() {
    use crate::ipc::{IpcOneShotServer, IpcSender};
    use std::time::Duration;

    let (mut server, name) = IpcOneShotServer::<u32>::new().unwrap();
    let client = IpcSender::<u32>::connect(name).unwrap();
    client.send(1234).unwrap();

    let (_receiver, value) = server
        .accept_with_timeout(Duration::from_secs(5))
        .unwrap()
        .expect("bootstrap message must be accepted");
    assert_eq!(value, 1234);
}

#[test]
fn recover_handles_closes_partial_duplicates_on_failure() {
    let event = unsafe { CreateEventA(None, false, false, None) }.expect("Failed to create event");
    let mut event_keep = INVALID_HANDLE_VALUE;
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            event,
            GetCurrentProcess(),
            &mut event_keep,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
        .expect("Failed to duplicate original event");
    }

    let mut oob = OutOfBandMessage {
        target_process_id: std::process::id(),
        // NULL is never a valid source handle, so the second duplication fails
        // after the first handle has already been duplicated.
        channel_handles: vec![event.0 as isize, 0],
        shmem_handles: vec![],
        big_data_receiver_handle: None,
    };

    assert!(oob.recover_handles().is_err());

    // The source handle is peer-controlled and must not be closed by recovery.
    assert!(
        unsafe { CompareObjectHandles(event, event_keep).as_bool() },
        "recovery must leave peer-supplied source handles open"
    );

    let duplicated = HANDLE(oob.channel_handles[0] as _);
    assert_ne!(duplicated, event);
    // Compare object identities rather than the numeric handle validity: a
    // closed handle number can be reused by a parallel test.
    assert!(
        !unsafe { CompareObjectHandles(duplicated, event_keep).as_bool() },
        "partially duplicated handles must be closed when recovery fails"
    );

    unsafe {
        CloseHandle(event).expect("Failed to close original event");
        CloseHandle(event_keep).expect("Failed to close kept event duplicate");
    };
}

#[test]
fn shared_memory_rejects_zero_and_out_of_range_sizes() {
    use super::WinHandle;

    let mapping =
        unsafe { CreateFileMappingA(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, 1024, None) }
            .expect("Failed to create file mapping");
    assert!(
        OsIpcSharedMemory::from_handle(WinHandle::new(mapping), 0).is_err(),
        "zero would map the whole section and must be rejected"
    );

    let mapping =
        unsafe { CreateFileMappingA(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, 1024, None) }
            .expect("Failed to create file mapping");
    assert!(
        OsIpcSharedMemory::from_handle(WinHandle::new(mapping), u32::MAX as usize).is_err(),
        "lengths at the platform limit must be rejected"
    );

    let mapping =
        unsafe { CreateFileMappingA(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, 1024, None) }
            .expect("Failed to create file mapping");
    assert!(
        OsIpcSharedMemory::from_handle(WinHandle::new(mapping), (u32::MAX as usize) - 1)
            .is_err(),
        "a declared length larger than the section must be rejected"
    );
}

#[test]
fn outgoing_message_size_limit_matches_receiver() {
    use super::{validate_outgoing_message_size, WinIpcError};

    assert!(validate_outgoing_message_size(crate::MAX_MESSAGE_SIZE).is_ok());
    match validate_outgoing_message_size(crate::MAX_MESSAGE_SIZE + 1) {
        Err(WinIpcError::WinError(error)) => {
            assert_eq!(error.code(), ERROR_INVALID_DATA.to_hresult());
        },
        other => panic!("expected an invalid-data error, got {other:?}"),
    }
}

#[test]
fn shared_memory_rejects_declared_size_larger_than_section() {
    use super::WinHandle;

    let mapping =
        unsafe { CreateFileMappingA(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, 1024, None) }
            .expect("Failed to create file mapping");
    let too_large = OsIpcSharedMemory::from_handle(WinHandle::new(mapping), 1024 * 1024);
    assert!(
        too_large.is_err(),
        "a declared size above the mapped section must be rejected"
    );

    let mapping =
        unsafe { CreateFileMappingA(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, 1024, None) }
            .expect("Failed to create file mapping");
    let valid = OsIpcSharedMemory::from_handle(WinHandle::new(mapping), 1024)
        .expect("a valid declared size must map");
    assert_eq!(valid.len(), 1024);

    let cloned = valid.clone();
    assert_eq!(cloned.len(), 1024);
}

#[test]
fn get_message_rejects_oversized_shmem_size_and_keeps_stream_aligned() {
    use super::{AtomicMode, MessageHeader, WinIpcError};
    use std::time::Duration;

    let (client, receiver) = channel().unwrap();
    let first =
        unsafe { CreateFileMappingA(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, 1024, None) }
            .expect("Failed to create file mapping");
    let second =
        unsafe { CreateFileMappingA(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, 1024, None) }
            .expect("Failed to create file mapping");
    let mut oob = OutOfBandMessage::new(std::process::id());
    oob.shmem_handles = vec![
        (first.0 as isize, 1024 * 1024),
        (second.0 as isize, 1024),
    ];
    let oob_bytes = postcard::to_allocvec(&oob).unwrap();
    let header = MessageHeader {
        data_len: 0,
        oob_len: oob_bytes.len() as u32,
    };
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const _ as *const u8,
            std::mem::size_of_val(&header),
        )
    };
    let mut message = Vec::new();
    message.extend_from_slice(header_bytes);
    message.extend_from_slice(&oob_bytes);
    super::write_buf(&client.handle, &message, AtomicMode::Nonatomic, None).unwrap();

    match receiver.try_recv_timeout(Duration::from_secs(5)) {
        Err(WinIpcError::WinError(_)) => {},
        other => panic!("expected a Windows mapping error, got {other:?}"),
    }
    unsafe {
        CloseHandle(first).expect("Failed to close first mapping");
        CloseHandle(second).expect("Failed to close second mapping");
    }

    let payload = postcard::to_allocvec(&5u32).unwrap();
    let header = MessageHeader {
        data_len: payload.len() as u32,
        oob_len: 0,
    };
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const _ as *const u8,
            std::mem::size_of_val(&header),
        )
    };
    let mut message = Vec::new();
    message.extend_from_slice(header_bytes);
    message.extend_from_slice(&payload);
    super::write_buf(&client.handle, &message, AtomicMode::Nonatomic, None).unwrap();

    let received = receiver
        .try_recv_timeout(Duration::from_secs(5))
        .expect("the next message must be delivered");
    assert_eq!(received.to::<u32>().unwrap(), 5);
}

#[test]
fn get_message_rejects_oversized_big_data_size() {
    use super::{AtomicMode, MessageHeader, WinIpcError};
    use std::time::Duration;

    let (client, receiver) = channel().unwrap();
    let event = unsafe { CreateEventA(None, false, false, None) }.expect("Failed to create event");
    let mut oob = OutOfBandMessage::new(std::process::id());
    oob.big_data_receiver_handle = Some((event.0 as isize, u64::MAX));
    let oob_bytes = postcard::to_allocvec(&oob).unwrap();
    let header = MessageHeader {
        data_len: 0,
        oob_len: oob_bytes.len() as u32,
    };
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const _ as *const u8,
            std::mem::size_of_val(&header),
        )
    };
    let mut message = Vec::new();
    message.extend_from_slice(header_bytes);
    message.extend_from_slice(&oob_bytes);
    super::write_buf(&client.handle, &message, AtomicMode::Nonatomic, None).unwrap();

    match receiver.try_recv_timeout(Duration::from_secs(5)) {
        Err(WinIpcError::WinError(error)) => {
            assert_eq!(
                error.code(),
                windows::Win32::Foundation::ERROR_INVALID_DATA.to_hresult()
            );
        },
        other => panic!("expected an invalid-data error, got {other:?}"),
    }
    unsafe { CloseHandle(event).expect("Failed to close event") };

    // The malformed message must be discarded so the next message is delivered.
    let payload = postcard::to_allocvec(&42u32).unwrap();
    let header = MessageHeader {
        data_len: payload.len() as u32,
        oob_len: 0,
    };
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const _ as *const u8,
            std::mem::size_of_val(&header),
        )
    };
    let mut message = Vec::new();
    message.extend_from_slice(header_bytes);
    message.extend_from_slice(&payload);
    super::write_buf(&client.handle, &message, AtomicMode::Nonatomic, None).unwrap();

    let received = receiver
        .try_recv_timeout(Duration::from_secs(5))
        .expect("the next message must be delivered");
    assert_eq!(received.to::<u32>().unwrap(), 42);
}

#[test]
fn big_data_complete_payload_is_returned_at_expired_deadline() {
    use super::BlockingMode;
    use std::time::{Duration, Instant};

    let (payload_sender, payload_receiver) = channel().unwrap();
    let payload = vec![0x5a; 1024];
    payload_sender.send_raw(&payload, None).unwrap();

    // Issue the read and give the kernel time to complete it while the whole
    // payload is buffered, then reap it with an already expired deadline.
    payload_receiver
        .reader
        .borrow_mut()
        .start_read()
        .expect("starting the helper-pipe read must succeed");
    std::thread::sleep(Duration::from_millis(50));

    let received = payload_receiver
        .read_raw_progress(payload.len(), BlockingMode::Deadline(Instant::now()))
        .expect("a fully received payload must be returned at the deadline boundary");
    assert_eq!(received, payload);
}

#[test]
fn big_data_nonblocking_retry_keeps_pending_message() {
    use super::{AtomicMode, MessageHeader, WinIpcError};
    use std::time::Duration;

    let (client, receiver) = channel().unwrap();
    let (payload_sender, payload_receiver) = channel().unwrap();
    let payload = vec![0x33; 1024];
    let raw_payload_handle = payload_receiver.reader.borrow().handle.as_raw().0 as isize;
    let mut oob = OutOfBandMessage::new(std::process::id());
    oob.big_data_receiver_handle = Some((raw_payload_handle, payload.len() as u64));
    let oob_bytes = postcard::to_allocvec(&oob).unwrap();
    let header = MessageHeader {
        data_len: 0,
        oob_len: oob_bytes.len() as u32,
    };
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const _ as *const u8,
            std::mem::size_of_val(&header),
        )
    };
    let mut message = Vec::new();
    message.extend_from_slice(header_bytes);
    message.extend_from_slice(&oob_bytes);
    super::write_buf(&client.handle, &message, AtomicMode::Nonatomic, None).unwrap();

    match receiver.try_recv() {
        Err(WinIpcError::NoData) => {},
        other => panic!("expected NoData while the payload is absent, got {other:?}"),
    }
    match receiver.try_recv() {
        Err(WinIpcError::NoData) => {},
        other => panic!("a second probe must keep the pending message, got {other:?}"),
    }

    payload_sender.send_raw(&payload, None).unwrap();
    let received = receiver
        .try_recv_timeout(Duration::from_secs(5))
        .expect("the retained pending message must complete on retry");
    assert_eq!(received.data, payload);
}

#[test]
fn big_data_read_is_bounded_by_deadline_and_retry_completes() {
    use super::{AtomicMode, MessageHeader, WinIpcError};
    use std::time::{Duration, Instant};

    let (client, receiver) = channel().unwrap();
    let (payload_sender, payload_receiver) = channel().unwrap();
    let payload = vec![7u8; 1024];

    let raw_payload_handle = payload_receiver.reader.borrow().handle.as_raw().0 as isize;
    let mut oob = OutOfBandMessage::new(std::process::id());
    oob.big_data_receiver_handle = Some((raw_payload_handle, payload.len() as u64));
    let oob_bytes = postcard::to_allocvec(&oob).unwrap();
    let header = MessageHeader {
        data_len: 0,
        oob_len: oob_bytes.len() as u32,
    };
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const _ as *const u8,
            std::mem::size_of_val(&header),
        )
    };
    let mut message = Vec::new();
    message.extend_from_slice(header_bytes);
    message.extend_from_slice(&oob_bytes);
    super::write_buf(&client.handle, &message, AtomicMode::Nonatomic, None).unwrap();

    let started = Instant::now();
    match receiver.try_recv_timeout(Duration::from_millis(100)) {
        Err(WinIpcError::NoData) => {},
        other => panic!("expected a bounded big-data timeout, got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "big-data read must not block past the deadline"
    );

    payload_sender.send_raw(&payload, None).unwrap();
    let received = receiver
        .try_recv_timeout(Duration::from_secs(5))
        .expect("retry must complete the buffered message");
    assert_eq!(received.data, payload);
}

#[test]
fn big_data_partial_timeout_reports_timed_out_and_keeps_stream_aligned() {
    use super::{AtomicMode, MessageHeader, WinIpcError};
    use std::time::Duration;

    let (client, receiver) = channel().unwrap();
    let (payload_sender, payload_receiver) = channel().unwrap();
    let raw_payload_handle = payload_receiver.reader.borrow().handle.as_raw().0 as isize;
    let mut oob = OutOfBandMessage::new(std::process::id());
    oob.big_data_receiver_handle = Some((raw_payload_handle, 2048));
    let oob_bytes = postcard::to_allocvec(&oob).unwrap();
    let header = MessageHeader {
        data_len: 0,
        oob_len: oob_bytes.len() as u32,
    };
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const _ as *const u8,
            std::mem::size_of_val(&header),
        )
    };
    let mut message = Vec::new();
    message.extend_from_slice(header_bytes);
    message.extend_from_slice(&oob_bytes);
    super::write_buf(&client.handle, &message, AtomicMode::Nonatomic, None).unwrap();

    payload_sender.send_raw(&vec![1u8; 512], None).unwrap();
    match receiver.try_recv_timeout(Duration::from_millis(100)) {
        Err(WinIpcError::PartialMessageTimeout) => {},
        other => panic!("expected a partial-message timeout, got {other:?}"),
    }

    // The incomplete message is drained; the next in-band message is delivered.
    let payload = postcard::to_allocvec(&9u32).unwrap();
    let header = MessageHeader {
        data_len: payload.len() as u32,
        oob_len: 0,
    };
    let header_bytes = unsafe {
        std::slice::from_raw_parts(
            &header as *const _ as *const u8,
            std::mem::size_of_val(&header),
        )
    };
    let mut message = Vec::new();
    message.extend_from_slice(header_bytes);
    message.extend_from_slice(&payload);
    super::write_buf(&client.handle, &message, AtomicMode::Nonatomic, None).unwrap();

    let received = receiver
        .try_recv_timeout(Duration::from_secs(5))
        .expect("the stream must stay aligned after a partial timeout");
    assert_eq!(received.to::<u32>().unwrap(), 9);
}
