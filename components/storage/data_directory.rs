/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::io;
use std::path::{Path, PathBuf};

use cap_std::fs::Dir;
use rusqlite::{Connection, OpenFlags};
use tempfile::TempDir;
use uuid::Uuid;

/// The directory where Servo should store data such as client storage,
/// web storage, caches, and cookies.
pub enum DataDirectory {
    /// A persistent directory.
    Persistent(PathBuf),
    /// A temporary directory only persisted during this execution.
    Temporary(TempDir),
    /// A private session with a lease that lets the next launch reclaim abandoned files.
    Private(PrivateSession),
}

impl DataDirectory {
    /// Return a [`DataDirectory`] that corresponds to a temporary directory. If the system
    /// temporary directory is unwritable, this writes to the given fallback location (typically the
    /// supplied cache directory).
    pub fn temporary_with_fallback(fallback: Option<&Path>) -> Self {
        if let Ok(temp_dir) = TempDir::new() {
            return Self::Temporary(temp_dir);
        };
        let Some(fallback) = fallback else {
            panic!("Cannot write temporary storage directory and no cache directory supplied");
        };

        let fallback = fallback.join("temporary");
        std::fs::create_dir_all(&fallback).expect("Could not write to cache directory");
        let Ok(temp_dir) = TempDir::new_in(&fallback) else {
            panic!("Could not write to cache directory.");
        };
        Self::Temporary(temp_dir)
    }

    /// Keep private storage in an owner-only namespace. A missing session lease never
    /// grants authority to delete an unrelated directory.
    ///
    /// Private IndexedDB/Service Worker/CacheStorage SQLite files live in this
    /// 0700-per-UID directory until the session is dropped. A clean shutdown
    /// removes it; after a crash the directory is swept at the next private
    /// session creation (including at engine startup). Embedders should keep
    /// the cache and system temporary directories private to the user and rely
    /// on OS disk encryption for at-rest protection.
    pub fn private_session(profile_cache: Option<&Path>) -> io::Result<Self> {
        Self::sweep_stale_private_sessions(profile_cache);
        let system = std::env::temp_dir();
        if let Some(cache) = profile_cache {
            match PrivateSession::create(cache) {
                Ok(session) => {
                    if cache != system {
                        PrivateSession::sweep_if_present(&system);
                    }
                    return Ok(Self::Private(session));
                },
                Err(error) => log::warn!("Private profile cache unavailable: {}", error.kind()),
            }
        }
        PrivateSession::create(&system).map(Self::Private)
    }

    /// Reclaim abandoned private-session directories from the profile cache and
    /// the system temporary directory without creating a new session. Live
    /// sessions are protected by their exclusive lease.
    pub fn sweep_stale_private_sessions(profile_cache: Option<&Path>) {
        let system = std::env::temp_dir();
        if let Some(cache) = profile_cache
            && cache != system
        {
            PrivateSession::sweep_if_present(cache);
        }
        PrivateSession::sweep_if_present(&system);
    }

    /// Create a [`DataDirectory`] from a [`PathBuf`].
    pub fn from_path(path: PathBuf) -> Self {
        std::fs::create_dir_all(&path).expect("Could not create storage directory");
        Self::Persistent(path)
    }

    /// Return a [`PathBuf`] to the root of this data directory.
    pub fn path(&self) -> PathBuf {
        match self {
            DataDirectory::Persistent(path) => path.clone(),
            DataDirectory::Temporary(temp_dir) => temp_dir.path().to_owned(),
            DataDirectory::Private(session) => session.root.join(session.id.to_string()),
        }
    }

    /// Return a [`PathBuf`] to a subdirectory of the root of this data directory.
    pub fn subdirectory(&self, name: &str) -> PathBuf {
        self.path().join(name)
    }
}

pub struct PrivateSession {
    root: PathBuf,
    dir: Dir,
    id: Uuid,
    lease: Option<Connection>,
}

impl PrivateSession {
    fn root(base: &Path, create: bool) -> io::Result<PathBuf> {
        let base = base.canonicalize()?;
        #[cfg(unix)]
        let name = format!("secro-private-v1-{}", nix::unistd::Uid::effective());
        #[cfg(not(unix))]
        let name = "secro-private-v1";
        let root = base.join(name);
        if create {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            if let Err(error) = builder.create(&root)
                && error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(error);
            }
        }
        let meta = root.symlink_metadata()?;
        if !meta.is_dir() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != nix::unistd::Uid::effective().as_raw() || meta.mode() & 0o077 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Ok(root)
    }

    fn lease_name(id: Uuid) -> String {
        format!(".{id}.lease")
    }

    fn lock(root: &Path, id: Uuid) -> rusqlite::Result<Connection> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let db = Connection::open_with_flags(root.join(Self::lease_name(id)), flags)?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        db.execute_batch("BEGIN EXCLUSIVE")?;
        Ok(db)
    }

    fn sweep_if_present(base: &Path) {
        if let Ok(root) = Self::root(base, false)
            && let Ok(dir) = Dir::open_ambient_dir(&root, cap_std::ambient_authority())
        {
            let _ = Self::sweep(&root, &dir);
        }
    }

    fn sweep(root: &Path, dir: &Dir) -> io::Result<()> {
        for entry in dir.entries()? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Ok(id) = Uuid::parse_str(name) else {
                continue;
            };
            if id.to_string() != name {
                continue;
            }
            // The lease is acquired before the data directory is made visible. Its
            // lifetime is independent of open databases and excludes concurrent cleanup.
            if let Ok(lease) = Self::lock(root, id) {
                let removed = dir.remove_dir_all(name);
                drop(lease);
                if removed.is_ok() {
                    let _ = dir.remove_file(Self::lease_name(id));
                }
            }
        }
        Ok(())
    }

    fn create(base: &Path) -> io::Result<Self> {
        let root = Self::root(base, true)?;
        let dir = Dir::open_ambient_dir(&root, cap_std::ambient_authority())?;
        Self::sweep(&root, &dir)?;
        let id = Uuid::new_v4();
        let name = Self::lease_name(id);
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        drop(dir.open_with(&name, &options)?);
        let lease = Self::lock(&root, id).map_err(io::Error::other);
        let lease = match lease {
            Ok(lease) => lease,
            Err(error) => {
                let _ = dir.remove_file(name);
                return Err(error);
            },
        };
        if let Err(error) = dir.create_dir(id.to_string()) {
            drop(lease);
            let _ = dir.remove_file(name);
            return Err(error);
        }
        Ok(Self {
            root,
            dir,
            id,
            lease: Some(lease),
        })
    }
}

impl Drop for PrivateSession {
    fn drop(&mut self) {
        let removed = self.dir.remove_dir_all(self.id.to_string());
        drop(self.lease.take());
        if removed.is_ok() {
            let _ = self.dir.remove_file(Self::lease_name(self.id));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::*;

    const CRASH_ROOT: &str = "SECRO_TEST_PRIVATE_PROFILE_CRASH";

    #[test]
    fn session_subprocess() {
        let Some(base) = std::env::var_os(CRASH_ROOT).map(PathBuf::from) else {
            return;
        };
        let session = PrivateSession::create(&base).unwrap();
        let data = session.root.join(session.id.to_string());
        let db = Connection::open(data.join("profile.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE sample(v TEXT); INSERT INTO sample VALUES ('private-sample');",
        )
        .unwrap();
        std::fs::write(base.join("ready"), session.id.to_string()).unwrap();
        std::thread::sleep(Duration::from_secs(30));
    }

    #[test]
    fn next_session_reclaims_crashed_data_and_preserves_live_and_unrelated_files() {
        let base = tempfile::tempdir().unwrap();
        let live = PrivateSession::create(base.path()).unwrap();
        let live_data = live.root.join(live.id.to_string()).join("live");
        std::fs::write(&live_data, b"live").unwrap();
        let unrelated = live.root.join(Uuid::new_v4().to_string());
        std::fs::create_dir(&unrelated).unwrap();
        std::fs::write(unrelated.join("keep"), b"other").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "data_directory::tests::session_subprocess"])
            .env(CRASH_ROOT, base.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let ready = base.path().join("ready");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready.exists() && Instant::now() < deadline && child.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let id = std::fs::read_to_string(ready);
        child.kill().ok();
        child.wait().unwrap();
        let id = Uuid::parse_str(&id.unwrap()).unwrap();
        let abandoned = live.root.join(id.to_string());
        assert!(abandoned.join("profile.sqlite").is_file());
        let new = PrivateSession::create(base.path()).unwrap();
        assert!(!abandoned.exists());
        assert!(!live.root.join(PrivateSession::lease_name(id)).exists());
        assert_eq!(std::fs::read(unrelated.join("keep")).unwrap(), b"other");
        assert_eq!(std::fs::read(&live_data).unwrap(), b"live");
        let normal = new.root.join(new.id.to_string());
        drop(new);
        assert!(!normal.exists());
        drop(live);
        assert!(!live_data.exists());
    }

    #[test]
    fn sweep_stale_private_sessions_reclaims_crashed_without_creating_session() {
        let base = tempfile::tempdir().unwrap();
        let live = PrivateSession::create(base.path()).unwrap();
        let live_data = live.root.join(live.id.to_string()).join("live");
        std::fs::write(&live_data, b"live").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "data_directory::tests::session_subprocess"])
            .env(CRASH_ROOT, base.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let ready = base.path().join("ready");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready.exists() && Instant::now() < deadline && child.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let id = std::fs::read_to_string(ready).unwrap();
        child.kill().ok();
        child.wait().unwrap();
        let id = Uuid::parse_str(&id).unwrap();
        let abandoned = live.root.join(id.to_string());
        assert!(abandoned.join("profile.sqlite").is_file());
        DataDirectory::sweep_stale_private_sessions(Some(base.path()));
        assert!(!abandoned.exists());
        assert!(!live.root.join(PrivateSession::lease_name(id)).exists());
        assert!(live_data.exists());
        assert_eq!(std::fs::read(&live_data).unwrap(), b"live");
        // Sweeping must not create a new private session or lease.
        let remaining = std::fs::read_dir(&live.root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(remaining.iter().any(|name| name == &live.id.to_string()));
        assert!(
            remaining
                .iter()
                .any(|name| name == &PrivateSession::lease_name(live.id))
        );
        assert!(!remaining.iter().any(|name| name == &id.to_string()));
        assert!(
            !remaining
                .iter()
                .any(|name| name == &PrivateSession::lease_name(id))
        );
        drop(live);
        assert!(!live_data.exists());
    }
}
