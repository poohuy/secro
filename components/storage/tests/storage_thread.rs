/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use profile::mem as profile_mem;
use servo_base::generic_channel::{self, GenericSend};
use storage::DataDirectory;
use storage_traits::StorageThreads;
use storage_traits::cache_storage::CacheStorageThreadMessage;
use storage_traits::client_storage::ClientStorageThreadMessage;
use storage_traits::indexeddb::IndexedDBCommand;
use storage_traits::webstorage_thread::WebStorageThreadMsg;

fn shutdown_storage_group(threads: &StorageThreads) {
    let (cache_sender, cache_receiver) = generic_channel::channel().unwrap();
    GenericSend::send(threads, CacheStorageThreadMessage::Exit(cache_sender))
        .expect("failed to send cache storage exit");
    cache_receiver
        .recv()
        .expect("failed to receive cache storage exit ack");

    let (idb_sender, idb_receiver) = generic_channel::channel().unwrap();
    GenericSend::send(threads, IndexedDBCommand::Exit(idb_sender))
        .expect("failed to send indexeddb exit");
    idb_receiver
        .recv()
        .expect("failed to receive indexeddb exit ack");

    let (web_storage_sender, web_storage_receiver) = generic_channel::channel().unwrap();
    GenericSend::send(threads, WebStorageThreadMsg::Exit(web_storage_sender))
        .expect("failed to send web storage exit");
    web_storage_receiver
        .recv()
        .expect("failed to receive web storage exit ack");
    let (client_sender, client_receiver) = generic_channel::channel().unwrap();
    GenericSend::send(threads, ClientStorageThreadMessage::Exit(client_sender))
        .expect("failed to send client storage exit");
    client_receiver
        .recv()
        .expect("failed to receive client storage exit ack");
}

#[test]
fn test_new_storage_threads_create_independent_groups() {
    let mem_profiler_chan = profile_mem::Profiler::create();
    let data_directory = DataDirectory::temporary_with_fallback(None);
    let (private_storage_threads, public_storage_threads) =
        storage::new_storage_threads(mem_profiler_chan, &data_directory, &data_directory);

    shutdown_storage_group(&private_storage_threads);
    shutdown_storage_group(&public_storage_threads);

    // Workaround for https://github.com/servo/servo/issues/32912
    #[cfg(windows)]
    std::thread::sleep(std::time::Duration::from_millis(1000));
}

#[test]
fn revoking_a_document_releases_its_open_database() {
    use std::sync::mpsc;
    use std::time::Duration;

    use profile_traits::generic_callback::GenericCallback;
    use servo_base::id::{PipelineNamespaceId, TEST_PIPELINE_ID};
    use storage_traits::indexeddb::{ConnectionMsg, IndexedDBThreadMsg, SyncOperation};
    use uuid::Uuid;

    let private_dir = DataDirectory::temporary_with_fallback(None);
    let public_dir = DataDirectory::temporary_with_fallback(None);
    let (private, public) =
        storage::new_storage_threads(profile_mem::Profiler::create(), &public_dir, &private_dir);
    let first = TEST_PIPELINE_ID;
    let mut second = first;
    second.namespace_id = PipelineNamespaceId(first.namespace_id.0 + 1);
    let origin = servo_url::ServoUrl::parse("https://storage.example/")
        .unwrap()
        .origin();
    let db_name = "lifecycle";
    let send = |owner, op| {
        public
            .send(IndexedDBCommand::Document(
                owner,
                IndexedDBThreadMsg::Sync(op).in_area(origin.clone().into()),
            ))
            .unwrap()
    };
    let open = |owner, version| {
        let (tx, rx) = mpsc::channel();
        let callback = GenericCallback::new(move |result| {
            let _ = tx.send(result.unwrap());
        })
        .unwrap();
        send(
            owner,
            SyncOperation::OpenDatabase(
                callback,
                origin.clone(),
                db_name.into(),
                Some(version),
                Uuid::new_v4(),
            ),
        );
        rx
    };
    let events = open(first, 1);
    let timeout = Duration::from_secs(5);
    let ConnectionMsg::Upgrade { transaction, .. } = events.recv_timeout(timeout).unwrap() else {
        panic!("Expected first upgrade");
    };
    send(
        first,
        SyncOperation::UpgradeTransactionFinished {
            origin: origin.clone(),
            db_name: db_name.into(),
            txn: transaction,
            committed: true,
        },
    );
    assert!(matches!(
        events.recv_timeout(timeout).unwrap(),
        ConnectionMsg::Connection { version: 1, .. }
    ));
    send(
        first,
        SyncOperation::TransactionFinished {
            origin: origin.clone(),
            db_name: db_name.into(),
            txn: transaction,
        },
    );
    let waiting = open(second, 2);
    assert!(matches!(
        events.recv_timeout(timeout).unwrap(),
        ConnectionMsg::VersionChange { .. }
    ));
    public.send(IndexedDBCommand::Revoke(first)).unwrap();
    let ConnectionMsg::Upgrade {
        transaction,
        old_version: 1,
        version: 2,
        ..
    } = waiting.recv_timeout(timeout).unwrap()
    else {
        panic!("New owner must be able to upgrade");
    };
    send(
        second,
        SyncOperation::UpgradeTransactionFinished {
            origin: origin.clone(),
            db_name: db_name.into(),
            txn: transaction,
            committed: true,
        },
    );
    assert!(matches!(
        waiting.recv_timeout(timeout).unwrap(),
        ConnectionMsg::Connection { version: 2, .. }
    ));
    public.send(IndexedDBCommand::Revoke(second)).unwrap();
    shutdown_storage_group(&private);
    shutdown_storage_group(&public);
}
