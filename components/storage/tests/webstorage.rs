/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use net_traits::pub_domains::Site;
use profile::mem as profile_mem;
use servo_base::generic_channel as base_channel;
use servo_base::generic_channel::GenericSend;
use servo_base::id::TEST_WEBVIEW_ID;
use servo_default_resources as _;
use servo_url::{ImmutableOrigin, ServoUrl};
use storage::DataDirectory;
use storage_traits::StorageThreads;
use storage_traits::webstorage_thread::{
    WebStorageArea, WebStorageOperation, WebStorageThreadMsg, WebStorageType,
};

pub(crate) struct WebStorageTest {
    data_directory: Option<DataDirectory>,
    private_data_directory: Option<DataDirectory>,
    threads: StorageThreads,
    private: bool,
    top_level_site: Option<Site>,
}

impl WebStorageTest {
    pub(crate) fn create_threads() -> (
        DataDirectory,
        DataDirectory,
        (StorageThreads, StorageThreads),
    ) {
        let mem_profiler_chan = profile_mem::Profiler::create();
        let data_directory = DataDirectory::temporary_with_fallback(None);
        let private_data_directory = DataDirectory::temporary_with_fallback(None);
        let threads = storage::new_storage_threads(
            mem_profiler_chan,
            &data_directory,
            &private_data_directory,
        );
        (data_directory, private_data_directory, threads)
    }

    pub(crate) fn new() -> Self {
        let (data_directory, private_data_directory, threads) = Self::create_threads();
        Self {
            data_directory: Some(data_directory),
            private_data_directory: Some(private_data_directory),
            threads: threads.1,
            private: false,
            top_level_site: None,
        }
    }

    fn new_private() -> Self {
        let (data_directory, private_data_directory, threads) = Self::create_threads();
        Self {
            data_directory: Some(data_directory),
            private_data_directory: Some(private_data_directory),
            threads: threads.0,
            private: true,
            top_level_site: None,
        }
    }

    pub(crate) fn restart(mut self) -> Self {
        self.shutdown();
        let data_directory = self.data_directory.take().unwrap();
        let private_data_directory = self.private_data_directory.take().unwrap();
        let mem_profiler_chan = profile_mem::Profiler::create();
        let threads = storage::new_storage_threads(
            mem_profiler_chan,
            &data_directory,
            &private_data_directory,
        );

        Self {
            data_directory: Some(data_directory),
            private_data_directory: Some(private_data_directory),
            threads: if self.private { threads.0 } else { threads.1 },
            private: self.private,
            top_level_site: self.top_level_site.clone(),
        }
    }

    pub(crate) fn threads(&self) -> StorageThreads {
        self.threads.clone()
    }

    fn access(
        &self,
        storage: WebStorageType,
        origin: &ImmutableOrigin,
        operation: WebStorageOperation,
    ) {
        let area = WebStorageArea {
            origin: origin.clone(),
            top_level_site: self.top_level_site.clone(),
        };
        self.threads
            .send(WebStorageThreadMsg::Access(
                storage,
                TEST_WEBVIEW_ID,
                area,
                operation,
            ))
            .unwrap();
    }

    pub(crate) fn length(&self, storage_type: WebStorageType, origin: &ImmutableOrigin) -> usize {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.access(storage_type, origin, WebStorageOperation::Length(sender));
        receiver.recv().unwrap()
    }

    pub(crate) fn key(
        &self,
        storage_type: WebStorageType,
        origin: &ImmutableOrigin,
        index: u32,
    ) -> Option<String> {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.access(
            storage_type,
            origin,
            WebStorageOperation::Key(sender, index),
        );
        receiver.recv().unwrap()
    }

    pub(crate) fn keys(
        &self,
        storage_type: WebStorageType,
        origin: &ImmutableOrigin,
    ) -> Vec<String> {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.access(storage_type, origin, WebStorageOperation::Keys(sender));
        receiver.recv().unwrap()
    }

    pub(crate) fn get_item(
        &self,
        storage_type: WebStorageType,
        origin: &ImmutableOrigin,
        key: &str,
    ) -> Option<String> {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.access(
            storage_type,
            origin,
            WebStorageOperation::GetItem(sender, key.into()),
        );
        receiver.recv().unwrap()
    }

    pub(crate) fn set_item(
        &self,
        storage_type: WebStorageType,
        origin: &ImmutableOrigin,
        key: &str,
        value: &str,
    ) -> Result<(bool, Option<String>), ()> {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.access(
            storage_type,
            origin,
            WebStorageOperation::SetItem(sender, key.into(), value.into()),
        );
        receiver.recv().unwrap()
    }

    pub(crate) fn remove_item(
        &self,
        storage_type: WebStorageType,
        origin: &ImmutableOrigin,
        key: &str,
    ) -> Option<String> {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.access(
            storage_type,
            origin,
            WebStorageOperation::RemoveItem(sender, key.into()),
        );
        receiver.recv().unwrap()
    }

    pub(crate) fn clear(&self, storage_type: WebStorageType, origin: &ImmutableOrigin) -> bool {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.access(storage_type, origin, WebStorageOperation::Clear(sender));
        receiver.recv().unwrap()
    }

    /// Gracefully shut down the webstorage thread to avoid dangling threads in tests.
    fn shutdown(&self) {
        let (sender, receiver) = base_channel::channel().unwrap();
        self.threads
            .send(WebStorageThreadMsg::Exit(sender))
            .expect("failed to send Exit");
        // Wait for acknowledgement so the thread terminates before the test ends.
        let _ = receiver.recv();
    }
}

impl Drop for WebStorageTest {
    fn drop(&mut self) {
        if self.data_directory.is_some() {
            self.shutdown();
        }
    }
}

#[test]
fn cleanup_survives_damaged_origin_metadata_in_a_reopened_profile() {
    let profile = WebStorageTest::new();
    let origin = ServoUrl::parse("https://shop.example").unwrap().origin();
    profile
        .set_item(WebStorageType::Local, &origin, "cart", "saved")
        .unwrap();
    let index = profile
        .data_directory
        .as_ref()
        .unwrap()
        .path()
        .join("localstorage.json");
    let raw = r#"{"origin_descriptors":{"invalid":{"name":"invalid"},"https://keep.example":{"name":"https://shop.example"},"https://shop.example":{"name":"https://shop.example"}}}"#;
    std::fs::write(&index, raw).unwrap();
    let profile = profile.restart();
    profile
        .threads()
        .clear_webstorage_for_sites(WebStorageType::Local, &["shop.example"])
        .unwrap();
    assert_eq!(
        profile.get_item(WebStorageType::Local, &origin, "cart"),
        None
    );
    // The unrelated and unassignable records remain available for recovery.
    let retained = std::fs::read_to_string(index).unwrap();
    assert!(retained.contains("invalid"));
    assert!(retained.contains("https://keep.example"));
}

#[test]
fn separate_public_profiles_keep_their_own_web_storage_across_restart_and_clear() {
    let first = WebStorageTest::new();
    let second = WebStorageTest::new();
    let origin = ServoUrl::parse("https://shop.example").unwrap().origin();
    for kind in [WebStorageType::Local, WebStorageType::Session] {
        first.set_item(kind, &origin, "cart", "first").unwrap();
        assert_eq!(second.get_item(kind, &origin, "cart"), None);
        second.set_item(kind, &origin, "cart", "second").unwrap();
        assert_eq!(
            first.get_item(kind, &origin, "cart").as_deref(),
            Some("first")
        );
        assert_eq!(
            second.get_item(kind, &origin, "cart").as_deref(),
            Some("second")
        );
    }
    let first = first.restart();
    let second = second.restart();
    for profile in [&first, &second] {
        assert_eq!(
            profile.get_item(WebStorageType::Session, &origin, "cart"),
            None
        );
    }
    assert_eq!(
        first
            .get_item(WebStorageType::Local, &origin, "cart")
            .as_deref(),
        Some("first")
    );
    assert!(first.clear(WebStorageType::Local, &origin));
    assert_eq!(
        second
            .get_item(WebStorageType::Local, &origin, "cart")
            .as_deref(),
        Some("second")
    );
}

#[test]
fn set_and_get_item() {
    let test = WebStorageTest::new();
    let url = ServoUrl::parse("https://example.com").unwrap();

    // Set a value.
    let result = test.set_item(WebStorageType::Local, &url.origin(), "foo", "bar");
    assert_eq!(result, Ok((true, None)));

    // Retrieve the value.
    let result = test.get_item(WebStorageType::Local, &url.origin(), "foo");
    assert_eq!(result, Some("bar".into()));
}

#[test]
fn set_and_get_item_in_private() {
    let test = WebStorageTest::new_private();
    let url = ServoUrl::parse("https://example.com").unwrap();

    // Set a value.
    let result = test.set_item(WebStorageType::Local, &url.origin(), "foo", "bar");
    assert_eq!(result, Ok((true, None)));

    // Retrieve the value.
    let result = test.get_item(WebStorageType::Local, &url.origin(), "foo");
    assert_eq!(result, Some("bar".into()));
}

#[test]
fn length_key_and_keys() {
    let test = WebStorageTest::new();
    let url = ServoUrl::parse("https://example.com").unwrap();

    // Insert two items.
    for (k, v) in [("foo", "v1"), ("bar", "v2")] {
        let _ = test.set_item(WebStorageType::Local, &url.origin(), k, v);
    }

    // Verify length.
    let result = test.length(WebStorageType::Local, &url.origin());
    assert_eq!(result, 2);

    // Verify key(0) returns one of the inserted keys.
    let result = test.key(WebStorageType::Local, &url.origin(), 0);
    let key0 = result.unwrap();
    assert!(key0 == "foo" || key0 == "bar");

    // Verify keys vector contains both keys.
    let result = test.keys(WebStorageType::Local, &url.origin());
    assert_eq!(result.len(), 2);
    assert!(result.contains(&"foo".to_string()));
    assert!(result.contains(&"bar".to_string()));
}

#[test]
fn remove_item_and_clear() {
    let test = WebStorageTest::new();
    let url = ServoUrl::parse("https://example.com").unwrap();

    // Insert items.
    for (k, v) in [("foo", "v1"), ("bar", "v2")] {
        let _ = test.set_item(WebStorageType::Local, &url.origin(), k, v);
    }

    // Remove one item and verify old value is returned.
    let result = test.remove_item(WebStorageType::Local, &url.origin(), "foo");
    assert_eq!(result, Some("v1".into()));

    // Removing again should return None.
    let result = test.remove_item(WebStorageType::Local, &url.origin(), "foo");
    assert_eq!(result, None);

    // Clear storage and verify it reported change.
    let result = test.clear(WebStorageType::Local, &url.origin());
    assert!(result);

    // Length should now be zero.
    let result = test.length(WebStorageType::Local, &url.origin());
    assert_eq!(result, 0);
}

fn test_origin_descriptors(
    test: WebStorageTest,
    storage_type: WebStorageType,
    survives_restart: bool,
) {
    let threads = test.threads();
    let url = ServoUrl::parse("https://example.com").unwrap();

    // Set a value.
    let _ = test.set_item(storage_type, &url.origin(), "foo", "bar");

    // Verify descriptors.
    let descriptors = threads.webstorage_origins(storage_type);
    assert_eq!(descriptors.len(), 1);
    assert_eq!(descriptors[0].name, "https://example.com");

    // Restart storage threads.
    let test = test.restart();
    let threads = test.threads();

    // There should still be descriptors.
    let descriptors = threads.webstorage_origins(storage_type);
    if survives_restart {
        assert_eq!(descriptors.len(), 1);
        assert_eq!(descriptors[0].name, "https://example.com");
    } else {
        assert!(descriptors.is_empty());
    }
}

#[test]
fn origin_descriptors_session() {
    let test = WebStorageTest::new();
    test_origin_descriptors(
        test,
        WebStorageType::Session,
        /* survives_restart */ false,
    );
}

#[test]
fn origin_descriptors_local() {
    let test = WebStorageTest::new();
    test_origin_descriptors(
        test,
        WebStorageType::Local,
        /* survives_restart */ true,
    );
}

fn test_clear_data_for_sites(test: WebStorageTest, storage_type: WebStorageType) {
    let threads = test.threads();
    let url = ServoUrl::parse("https://example.com").unwrap();

    // Set a value.
    let _ = test.set_item(storage_type, &url.origin(), "foo", "bar");

    // Verify length.
    let result = test.length(storage_type, &url.origin());
    assert_eq!(result, 1);

    // Verify descriptors.
    let descriptors = threads.webstorage_origins(storage_type);
    assert_eq!(descriptors.len(), 1);

    // Clear site.
    threads
        .clear_webstorage_for_sites(storage_type, &["example.com"])
        .unwrap();

    // Length should now be zero.
    let result = test.length(storage_type, &url.origin());
    assert_eq!(result, 0);

    // There should now be no descriptors.
    let descriptors = threads.webstorage_origins(storage_type);
    assert!(descriptors.is_empty());

    // Restart storage threads.
    let test = test.restart();
    let threads = test.threads();

    // Length should still be zero.
    let result = test.length(storage_type, &url.origin());
    assert_eq!(result, 0);

    // There should still be no descriptors.
    let descriptors = threads.webstorage_origins(storage_type);
    assert!(descriptors.is_empty());

    // Set a different value.
    let _ = test.set_item(storage_type, &url.origin(), "foo2", "bar2");

    // Verify the original value doesn't exist.
    let result = test.get_item(storage_type, &url.origin(), "foo");
    assert_eq!(result, None);
}

#[test]
fn clear_data_for_sites_session() {
    let test = WebStorageTest::new();
    test_clear_data_for_sites(test, WebStorageType::Session);
}

#[test]
fn clear_data_for_sites_local() {
    let test = WebStorageTest::new();
    test_clear_data_for_sites(test, WebStorageType::Local);
}

#[test]
fn clear_data_for_sites_local_private() {
    let test = WebStorageTest::new_private();
    test_clear_data_for_sites(test, WebStorageType::Local);
}

#[test]
fn no_storage_type_conflict() {
    // Ensures that editing session storage does not affect local storage and vice versa.
    let mut test = WebStorageTest::new();
    let url = ServoUrl::parse("https://example.com").unwrap();
    test.set_item(WebStorageType::Local, &url.origin(), "key", "local_value")
        .unwrap();
    // Set session storage item.
    test.set_item(
        WebStorageType::Session,
        &url.origin(),
        "key",
        "session_value",
    )
    .unwrap();
    // Shutdown threads to ensure data is cleared from session storage and local storage is loaded from disk
    test = test.restart();
    let result = test.get_item(WebStorageType::Local, &url.origin(), "key");
    assert_eq!(result, Some("local_value".into()));
    // Get session storage item.
    let result = test.get_item(WebStorageType::Session, &url.origin(), "key");
    assert_eq!(result, None);
}

#[test]
fn restored_index_lists_only_entries_that_site_cleanup_can_resolve() {
    let profile = WebStorageTest::new();
    let index = profile
        .data_directory
        .as_ref()
        .unwrap()
        .path()
        .join("localstorage.json");
    std::fs::write(
        index,
        r#"{
        "origin_descriptors": {
            "https://valid.test:8443": {"name":"https://valid.test:8443"},
            "https://old.test": {"name":"https://unrelated.test"},
            "https://path.test/page": {"name":"https://path.test/page"}
        },
        "partitions": [
            ["https://owner.test", "https://embedded.test"],
            ["https://sub.invalid.test", "https://orphan.test"],
            ["https://unused.test", "null"]
        ]
    }"#,
    )
    .unwrap();
    let profile = profile.restart();
    let local = WebStorageType::Local;
    let mut names: Vec<_> = profile
        .threads
        .webstorage_origins(local)
        .into_iter()
        .map(|d| d.name)
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "https://embedded.test",
            "https://owner.test",
            "https://valid.test:8443"
        ]
    );
    profile
        .threads
        .clear_webstorage_for_sites(local, &["valid.test", "owner.test"])
        .unwrap();
    assert!(profile.threads.webstorage_origins(local).is_empty());
}

#[test]
fn legacy_local_storage_and_embedded_areas_survive_restart_and_site_cleanup() {
    let local = WebStorageType::Local;
    let widget = ServoUrl::parse("https://widget.example.com")
        .unwrap()
        .origin();
    let unrelated = ServoUrl::parse("https://unrelated.test").unwrap().origin();
    let shop = |url| Some(Site::from_origin(&ServoUrl::parse(url).unwrap().origin()));
    let first = shop("https://shop.example.org");
    let second = shop("https://shop.example.net");
    let profile = WebStorageTest::new();
    let path = profile.data_directory.as_ref().unwrap().path();
    // Generated by Servo before partitioning, from just the serialized widget origin.
    let old = path.join("webstorage/0a1c87e9-b061-5046-8c70-7380661006e7");
    std::fs::create_dir_all(&old).unwrap();
    let db = rusqlite::Connection::open(old.join("webstorage.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE data (id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT, value TEXT);
                      INSERT INTO data(key, value) VALUES ('preference', 'direct');",
    )
    .unwrap();
    drop(db);
    std::fs::write(path.join("localstorage.json"),
        r#"{"origin_descriptors":{"https://widget.example.com":{"name":"https://widget.example.com"}}}"#).unwrap();
    let mut profile = profile.restart();
    assert_eq!(
        profile.get_item(local, &widget, "preference").as_deref(),
        Some("direct")
    );
    profile.set_item(local, &unrelated, "keep", "yes").unwrap();
    for (site, value) in [(&first, "one"), (&second, "two")] {
        profile.top_level_site = site.clone();
        assert!(profile.get_item(local, &widget, "preference").is_none());
        assert_eq!(profile.length(local, &widget), 0);
        assert!(profile.keys(local, &widget).is_empty());
        assert!(!profile.clear(local, &widget));
        assert!(profile.remove_item(local, &widget, "preference").is_none());
        profile
            .set_item(local, &widget, "preference", value)
            .unwrap();
    }
    let mut profile = profile.restart();
    profile.top_level_site = shop("https://cdn.example.org:8443");
    assert_eq!(
        profile.key(local, &widget, 0).as_deref(),
        Some("preference")
    );
    assert_eq!(
        profile.get_item(local, &widget, "preference").as_deref(),
        Some("one")
    );
    let sites = profile.threads.webstorage_origins(local);
    for name in [
        "https://example.org",
        "https://example.net",
        "https://widget.example.com",
    ] {
        assert!(sites.iter().any(|d| d.name == name));
    }
    profile
        .threads
        .clear_webstorage_for_sites(local, &["example.org"])
        .unwrap();
    assert!(profile.get_item(local, &widget, "preference").is_none());
    let mut profile = profile.restart();
    profile.top_level_site = second.clone();
    assert_eq!(
        profile.get_item(local, &widget, "preference").as_deref(),
        Some("two")
    );
    profile.top_level_site = None;
    assert_eq!(
        profile.get_item(local, &widget, "preference").as_deref(),
        Some("direct")
    );
    profile
        .threads
        .clear_webstorage_for_sites(local, &["example.com"])
        .unwrap();
    let mut profile = profile.restart();
    for top in [first, second, None] {
        profile.top_level_site = top;
        assert_eq!(profile.length(local, &widget), 0);
    }
    assert_eq!(
        profile.get_item(local, &unrelated, "keep").as_deref(),
        Some("yes")
    );
    assert_eq!(profile.threads.webstorage_origins(local).len(), 1);
}

#[test]
fn opaque_top_level_areas_are_independent_and_only_live_in_memory() {
    let local = WebStorageType::Local;
    let mut profile = WebStorageTest::new();
    let widget = ServoUrl::parse("https://widget.example.com")
        .unwrap()
        .origin();
    let first = Site::Opaque(ImmutableOrigin::new_opaque());
    profile.top_level_site = Some(first.clone());
    profile.set_item(local, &widget, "key", "one").unwrap();
    profile.top_level_site = Some(Site::Opaque(ImmutableOrigin::new_opaque()));
    assert!(profile.get_item(local, &widget, "key").is_none());
    profile.top_level_site = Some(first);
    assert_eq!(
        profile.get_item(local, &widget, "key").as_deref(),
        Some("one")
    );
    let root = profile.data_directory.as_ref().unwrap().path();
    assert!(!root.join("webstorage").exists());
    assert!(!root.join("localstorage.json").exists());
    let profile = profile.restart();
    assert!(profile.get_item(local, &widget, "key").is_none());
}

#[test]
fn unreadable_index_fails_listing_and_clear_and_can_be_repaired_live() {
    let profile = WebStorageTest::new();
    let origin = ServoUrl::parse("https://shop.example").unwrap().origin();
    let local = WebStorageType::Local;
    profile.set_item(local, &origin, "cart", "saved").unwrap();
    let path = profile
        .data_directory
        .as_ref()
        .unwrap()
        .path()
        .join("localstorage.json");
    let original = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"incomplete").unwrap();
    let profile = profile.restart();
    assert!(matches!(
        profile.threads.try_webstorage_origins(local),
        Err(net_traits::SiteDataError::Storage)
    ));
    assert_eq!(
        profile
            .threads
            .clear_webstorage_for_sites(local, &["shop.example"]),
        Err(net_traits::SiteDataError::Storage)
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"incomplete");
    std::fs::write(path, original).unwrap();
    assert_eq!(
        profile.threads.try_webstorage_origins(local).unwrap().len(),
        1
    );
    assert_eq!(
        profile.get_item(local, &origin, "cart").as_deref(),
        Some("saved")
    );
}

#[test]
fn index_failure_cannot_create_an_unlisted_partition_and_the_next_write_can_retry() {
    let local = WebStorageType::Local;
    let mut profile = WebStorageTest::new();
    let origin = ServoUrl::parse("https://widget.example.com")
        .unwrap()
        .origin();
    profile.top_level_site = Some(Site::from_origin(
        &ServoUrl::parse("https://shop.test").unwrap().origin(),
    ));
    let root = profile.data_directory.as_ref().unwrap().path();
    let index = root.join("localstorage.json");
    std::fs::create_dir(&index).unwrap();
    assert!(profile.set_item(local, &origin, "key", "failed").is_err());
    assert!(profile.threads.webstorage_origins(local).is_empty());
    assert!(!root.join("webstorage").exists());
    std::fs::remove_dir(index).unwrap();
    profile.set_item(local, &origin, "key", "retry").unwrap();
    let profile = profile.restart();
    assert_eq!(
        profile.get_item(local, &origin, "key").as_deref(),
        Some("retry")
    );
}

#[test]
fn failed_sqlite_updates_do_not_change_the_live_or_reopened_storage_area() {
    let local = WebStorageType::Local;
    let profile = WebStorageTest::new();
    let origin = ServoUrl::parse("https://widget.example.com")
        .unwrap()
        .origin();
    profile.set_item(local, &origin, "key", "old").unwrap();
    let path = profile
        .data_directory
        .as_ref()
        .unwrap()
        .path()
        .join("webstorage/0a1c87e9-b061-5046-8c70-7380661006e7/webstorage.sqlite");
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch("CREATE TRIGGER stop_update BEFORE UPDATE ON data BEGIN SELECT RAISE(ABORT, 'fixture'); END;
                      CREATE TRIGGER stop_delete BEFORE DELETE ON data BEGIN SELECT RAISE(ABORT, 'fixture'); END;").unwrap();
    drop(db);
    assert!(profile.set_item(local, &origin, "key", "new").is_err());
    assert!(profile.remove_item(local, &origin, "key").is_none());
    assert!(!profile.clear(local, &origin));
    assert_eq!(
        profile.get_item(local, &origin, "key").as_deref(),
        Some("old")
    );
    assert_eq!(
        profile.restart().get_item(local, &origin, "key").as_deref(),
        Some("old")
    );
}

#[test]
fn session_clone_copies_an_independent_snapshot_and_client_disconnects_are_harmless() {
    use servo_base::id::{BrowsingContextId, Index, PipelineNamespaceId, WebViewId};
    let profile = WebStorageTest::new();
    let dest = WebViewId::mock_for_testing(BrowsingContextId {
        namespace_id: PipelineNamespaceId(42),
        index: Index::new(6).unwrap(),
    });
    let origin = ServoUrl::parse("https://example.test").unwrap().origin();
    profile
        .set_item(WebStorageType::Session, &origin, "key", "original")
        .unwrap();
    profile
        .threads
        .send(WebStorageThreadMsg::Clone {
            src: TEST_WEBVIEW_ID,
            dest,
        })
        .unwrap();
    profile
        .set_item(WebStorageType::Session, &origin, "key", "changed")
        .unwrap();
    let (sender, receiver) = base_channel::channel().unwrap();
    drop(receiver);
    profile.access(
        WebStorageType::Local,
        &origin,
        WebStorageOperation::Length(sender),
    );
    let (sender, receiver) = base_channel::channel().unwrap();
    profile
        .threads
        .send(WebStorageThreadMsg::Access(
            WebStorageType::Session,
            dest,
            origin.into(),
            WebStorageOperation::GetItem(sender, "key".into()),
        ))
        .unwrap();
    assert_eq!(receiver.recv().unwrap().as_deref(), Some("original"));
}

#[test]
fn embedded_storage_quota_is_per_area_and_private_areas_do_not_survive_restart() {
    let local = WebStorageType::Local;
    let mut profile = WebStorageTest::new_private();
    let origin = ServoUrl::parse("https://widget.test").unwrap().origin();
    profile.top_level_site = Some(Site::from_origin(
        &ServoUrl::parse("https://shop.test").unwrap().origin(),
    ));
    let limit = 5 * 1024 * 1024;
    let large = "x".repeat(limit);
    assert!(profile.set_item(local, &origin, "k", &large).is_err());
    assert!(profile.threads.webstorage_origins(local).is_empty());
    profile.set_item(local, &origin, "k", &large[1..]).unwrap();
    assert!(profile.set_item(local, &origin, "second", "v").is_err());
    assert_eq!(profile.length(local, &origin), 1);
    profile.top_level_site = Some(Site::from_origin(
        &ServoUrl::parse("https://elsewhere.test").unwrap().origin(),
    ));
    profile.set_item(local, &origin, "second", "v").unwrap();
    assert_eq!(profile.get_item(local, &origin, "k"), None);
    let profile = profile.restart();
    assert_eq!(profile.length(local, &origin), 0);
}
