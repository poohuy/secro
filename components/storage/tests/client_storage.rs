/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use rusqlite::Connection;
use servo_base::generic_channel;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::{
    BrowsingContextId, PIPELINE_NAMESPACE, PipelineNamespace, PipelineNamespaceId, WebViewId,
};
use servo_url::ServoUrl;
use storage::{ClientStorageThreadFactory, DataDirectory};
use storage_traits::client_storage::{
    ClientStorageThreadHandle, ClientStorageThreadMessage, StorageIdentifier, StorageProxyMap,
    StorageType,
};

fn install_test_namespace() {
    if PIPELINE_NAMESPACE.get().is_none() {
        PipelineNamespace::install(PipelineNamespaceId(1));
    }
}

fn open_registry(storage_directory: &DataDirectory) -> Connection {
    Connection::open(
        storage_directory
            .subdirectory("client-storage-v1")
            .join("reg.sqlite"),
    )
    .expect("Registry database should exist")
}

fn obtain_bottle_map(
    handle: &ClientStorageThreadHandle,
    storage_type: StorageType,
    webview: Option<WebViewId>,
    storage_identifier: StorageIdentifier,
    origin: servo_url::ImmutableOrigin,
) -> StorageProxyMap {
    handle
        .obtain_a_storage_bottle_map(storage_type, webview, storage_identifier, origin)
        .recv()
        .unwrap()
        .unwrap()
}

#[test]
fn test_exit() {
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);

    let (sender, receiver) = generic_channel::channel().unwrap();
    handle
        .send(ClientStorageThreadMessage::Exit(sender))
        .unwrap();
    receiver.recv().unwrap();

    // Workaround for https://github.com/servo/servo/issues/32912
    #[cfg(windows)]
    std::thread::sleep(std::time::Duration::from_millis(1000));
}

#[test]
fn test_workflow() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);

    let url = ServoUrl::parse("https://example.com").unwrap();

    // Obtain a first storage proxy map.
    let storage_proxy_map = handle
        .obtain_a_storage_bottle_map(
            StorageType::Local,
            Some(WebViewId::new(servo_base::id::TEST_PAINTER_ID)),
            StorageIdentifier::IndexedDB,
            url.origin(),
        )
        .recv()
        .unwrap()
        .unwrap();

    // Create a db.
    let receiver = handle.create_database(storage_proxy_map.bottle_id, "test1".to_string());
    let (path, created) = receiver.recv().unwrap().expect("Path should be created");
    assert!(created);

    assert!(std::fs::read_dir(path.clone()).is_ok());

    // Create another db with the same name.
    let receiver = handle.create_database(storage_proxy_map.bottle_id, "test1".to_string());
    let (path, created) = receiver.recv().unwrap().expect("Path should be created");
    assert!(!created);

    // Create another db with a different same.
    let receiver = handle.create_database(storage_proxy_map.bottle_id, "test2".to_string());
    let (yet_another_path, created) = receiver.recv().unwrap().expect("Path should be created");
    assert_ne!(path, yet_another_path);
    assert!(created);

    // Delete the dbs.
    let receiver = handle.delete_database(storage_proxy_map.bottle_id, "test1".to_string());
    receiver.recv().unwrap().expect("Db should be deleted");
    let receiver = handle.delete_database(storage_proxy_map.bottle_id, "test2".to_string());
    receiver.recv().unwrap().expect("Db should be deleted");

    assert!(std::fs::read_dir(path).is_err());

    // Get another proxy map fro the same parameters.
    let second_proxy_map = handle
        .obtain_a_storage_bottle_map(
            StorageType::Local,
            Some(WebViewId::new(servo_base::id::TEST_PAINTER_ID)),
            StorageIdentifier::IndexedDB,
            url.origin(),
        )
        .recv()
        .unwrap()
        .unwrap();

    // Bottle id should be the same, because the manager returned the existing id.
    assert_eq!(second_proxy_map.bottle_id, storage_proxy_map.bottle_id);

    // Workaround for https://github.com/servo/servo/issues/32912
    #[cfg(windows)]
    std::thread::sleep(std::time::Duration::from_millis(1000));
}

#[test]
fn test_repeated_local_obtain_reuses_same_logical_rows() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);

    let origin = ServoUrl::parse("https://example.com").unwrap().origin();
    let webview = Some(WebViewId::new(servo_base::id::TEST_PAINTER_ID));

    let first = obtain_bottle_map(
        &handle,
        StorageType::Local,
        webview,
        StorageIdentifier::IndexedDB,
        origin.clone(),
    );
    let second = obtain_bottle_map(
        &handle,
        StorageType::Local,
        webview,
        StorageIdentifier::IndexedDB,
        origin.clone(),
    );

    assert_eq!(first.bottle_id, second.bottle_id);

    let registry = open_registry(&storage_directory);
    let local_shed_count: i64 = registry
        .query_row(
            "SELECT COUNT(*) FROM sheds WHERE storage_type = 'local' AND browsing_context IS NULL;",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let shelf_count: i64 = registry
        .query_row(
            "SELECT COUNT(*) FROM shelves WHERE origin = ?1;",
            [origin.ascii_serialization().into_owned()],
            |row| row.get(0),
        )
        .unwrap();
    let bucket_count: i64 = registry
        .query_row("SELECT COUNT(*) FROM buckets;", [], |row| row.get(0))
        .unwrap();
    let bottle_count: i64 = registry
        .query_row("SELECT COUNT(*) FROM bottles;", [], |row| row.get(0))
        .unwrap();

    assert_eq!(local_shed_count, 1);
    assert_eq!(shelf_count, 1);
    assert_eq!(bucket_count, 1);
    assert_eq!(bottle_count, 4);
}

#[test]
fn test_repeated_session_obtain_reuses_same_logical_rows() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);

    let origin = ServoUrl::parse("https://example.com").unwrap().origin();
    let view = WebViewId::new(servo_base::id::TEST_PAINTER_ID);
    let browsing_context = BrowsingContextId::from(view).to_string();
    let webview = Some(view);

    let first = obtain_bottle_map(
        &handle,
        StorageType::Session,
        webview,
        StorageIdentifier::SessionStorage,
        origin.clone(),
    );
    let second = obtain_bottle_map(
        &handle,
        StorageType::Session,
        webview,
        StorageIdentifier::SessionStorage,
        origin.clone(),
    );

    assert_eq!(first.bottle_id, second.bottle_id);

    let registry = open_registry(&storage_directory);
    let session_shed_count: i64 = registry
        .query_row(
            "SELECT COUNT(*) FROM sheds WHERE storage_type = 'session' AND browsing_context = ?1;",
            [browsing_context],
            |row| row.get(0),
        )
        .unwrap();
    let shelf_count: i64 = registry
        .query_row(
            "SELECT COUNT(*) FROM shelves WHERE origin = ?1;",
            [origin.ascii_serialization().into_owned()],
            |row| row.get(0),
        )
        .unwrap();
    let bucket_count: i64 = registry
        .query_row("SELECT COUNT(*) FROM buckets;", [], |row| row.get(0))
        .unwrap();
    let bottle_count: i64 = registry
        .query_row("SELECT COUNT(*) FROM bottles;", [], |row| row.get(0))
        .unwrap();

    assert_eq!(session_shed_count, 1);
    assert_eq!(shelf_count, 1);
    assert_eq!(bucket_count, 1);
    assert_eq!(bottle_count, 1);
}

#[test]
fn test_local_persistence_and_estimate() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);

    let origin = ServoUrl::parse("https://example.com").unwrap().origin();
    let webview = WebViewId::new(servo_base::id::TEST_PAINTER_ID);
    let storage_proxy_map = obtain_bottle_map(
        &handle,
        StorageType::Local,
        Some(webview),
        StorageIdentifier::IndexedDB,
        origin.clone(),
    );

    let (cb, rx) = GenericCallback::new_blocking().unwrap();
    handle.persisted(origin.clone().into(), cb).unwrap();
    assert!(!rx.recv().unwrap().unwrap());

    let (cb, rx) = GenericCallback::new_blocking().unwrap();
    handle.persist(origin.clone().into(), false, cb).unwrap();
    assert!(!rx.recv().unwrap().unwrap());

    let (cb, rx) = GenericCallback::new_blocking().unwrap();
    handle.persisted(origin.clone().into(), cb).unwrap();
    assert!(!rx.recv().unwrap().unwrap());

    let (cb, rx) = GenericCallback::new_blocking().unwrap();
    handle.persist(origin.clone().into(), true, cb).unwrap();
    assert!(rx.recv().unwrap().unwrap());

    let (cb, rx) = GenericCallback::new_blocking().unwrap();
    handle.persisted(origin.clone().into(), cb).unwrap();
    assert!(rx.recv().unwrap().unwrap());

    let (path, _created) = handle
        .create_database(storage_proxy_map.bottle_id, "estimate".to_string())
        .recv()
        .unwrap()
        .unwrap();
    let payload = vec![0x5a; 8192];
    std::fs::write(path.join("payload.bin"), &payload).unwrap();

    let (cb, rx) = GenericCallback::new_blocking().unwrap();
    handle.estimate(origin.into(), cb).unwrap();
    let (usage, quota) = rx.recv().unwrap().unwrap();
    assert!(usage >= payload.len() as u64);
    assert!(quota > usage);
}

#[test]
fn test_storage_manager_operations_fail_for_opaque_origins() {
    install_test_namespace();
    let storage_directory = DataDirectory::temporary_with_fallback(None);
    let handle: ClientStorageThreadHandle = ClientStorageThreadFactory::new(&storage_directory);

    let origin = ServoUrl::parse("data:text/plain,hello").unwrap().origin();

    let (cb, rx) = GenericCallback::new_blocking().unwrap();
    handle.persisted(origin.clone().into(), cb).unwrap();
    assert!(rx.recv().unwrap().is_err());

    let (cb, rx) = GenericCallback::new_blocking().unwrap();
    handle.persist(origin.clone().into(), true, cb).unwrap();
    assert!(rx.recv().unwrap().is_err());

    let (cb, rx) = GenericCallback::new_blocking().unwrap();
    handle.estimate(origin.into(), cb).unwrap();
    assert!(rx.recv().unwrap().is_err());
}

#[test]
fn copied_registry_opens_databases_only_in_selected_profile() {
    use std::fs;

    use vedro::{RegistryEngine, Shed, SqliteEngine};

    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let original = root.join("original");
    let copied = root.join("copy");
    fs::create_dir(&original).unwrap();
    fs::create_dir(&copied).unwrap();
    let mut registry = SqliteEngine::new(original.clone()).unwrap();
    let bottle = registry
        .obtain_a_storage_bottle_map(
            Shed::Local,
            StorageIdentifier::IndexedDB,
            "https://example.test",
        )
        .unwrap();
    let (original_db, _) = registry.create_database(bottle, "notes".into()).unwrap();
    drop(registry);
    let registry_path = original.join("reg.sqlite");
    let old = Connection::open(&registry_path).unwrap();
    old.execute(
        "UPDATE directories SET path = ?1",
        [original_db.to_str().unwrap()],
    )
    .unwrap();
    old.pragma_update(None, "user_version", 0).unwrap();
    drop(old);
    fs::copy(registry_path, copied.join("reg.sqlite")).unwrap();
    let copied_db = copied.join(original_db.strip_prefix(&original).unwrap());
    fs::create_dir_all(&copied_db).unwrap();
    fs::write(original_db.join("original-only"), b"ordinary profile").unwrap();

    for old_root_exists in [true, false] {
        if !old_root_exists {
            fs::rename(&original, root.join("moved-original")).unwrap();
        }
        let mut registry = SqliteEngine::new(copied.clone()).unwrap();
        assert_eq!(
            registry.databases(bottle).unwrap(),
            [("notes".into(), copied_db.clone())]
        );
        assert_eq!(
            registry.create_database(bottle, "notes".into()).unwrap(),
            (copied_db.clone(), false)
        );
        assert_eq!(registry.estimate("https://example.test").unwrap().0, 0);
        let db = Connection::open(copied.join("reg.sqlite")).unwrap();
        let stored: String = db
            .query_row("SELECT path FROM directories", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stored, copied_db.file_name().unwrap().to_str().unwrap());
    }
    #[cfg(unix)]
    {
        let other = root.join("untouched");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("keep"), b"untouched").unwrap();
        fs::remove_dir(&copied_db).unwrap();
        std::os::unix::fs::symlink(&other, &copied_db).unwrap();
        let mut registry = SqliteEngine::new(copied.clone()).unwrap();
        assert!(registry.databases(bottle).is_err());
        assert!(registry.create_database(bottle, "notes".into()).is_err());
        assert!(registry.estimate("https://example.test").is_err());
        let _ = registry.delete_database(bottle, "notes".into());
        assert_eq!(fs::read(other.join("keep")).unwrap(), b"untouched");
    }
}
