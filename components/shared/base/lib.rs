/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![deny(unsafe_code)]

//! A crate to hold very common types in Servo.
//!
//! You should almost never need to add a data type to this crate. Instead look for
//! a more shared crate that has fewer dependents.

pub mod cross_process_instant;
pub mod generic_channel;
pub mod panic_hook;
#[macro_use]
pub mod id;
pub mod print_tree;
mod rope;
pub mod text;
pub mod threadboost;
pub mod threadpool;
mod unicode_block;

use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

use log::{trace, warn};
use malloc_size_of_derive::MallocSizeOf;
pub use rope::{Rope, RopeChars, RopeIndex, RopeMovement, RopeSlice};
use serde::{Deserialize, Serialize};
use webrender_api::Epoch as WebRenderEpoch;

pub struct ReadJSONFromFileError;

/// Decode at most `max_bytes`, including whitespace and any concurrent file growth.
pub fn read_bounded_json<T: for<'de> Deserialize<'de>>(
    file: File,
    max_bytes: u64,
) -> io::Result<T> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if metadata.len() > max_bytes {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut reader = BufReader::new(file.take(max_bytes.saturating_add(1)));
    let value = serde_json::from_reader(&mut reader)?;
    if reader.get_ref().limit() == 0 {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(value)
}

/// Decode bounded UTF-8 text from a regular file, including any concurrent file growth.
pub fn read_bounded_string(mut file: File, max_bytes: u64) -> io::Result<String> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if metadata.len() > max_bytes {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Open a path without following a symlink in the final component.
fn open_bounded_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

/// Read bounded UTF-8 text from `path` without following a symlink in the final component.
pub fn read_bounded_string_from_file(path: &Path, max_bytes: u64) -> io::Result<String> {
    read_bounded_string(open_bounded_file(path)?, max_bytes)
}

/// Resolve symlinked ancestor directories while leaving the final path component
/// untouched, so final-component symlink checks (such as `SQLITE_OPEN_NOFOLLOW`)
/// accept paths below directory aliases like macOS `/var`.
pub fn canonicalize_parent_join(path: &Path) -> io::Result<std::path::PathBuf> {
    let Some(parent) = path.parent() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let Some(name) = path.file_name() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    Ok(parent.canonicalize()?.join(name))
}

/// Read bounded JSON from `config_dir/filename` without following symlinks in the final component.
pub fn read_bounded_json_from_file<T>(
    config_dir: &Path,
    filename: &str,
    max_bytes: u64,
) -> io::Result<T>
where
    T: for<'de> Deserialize<'de>,
{
    read_bounded_json(open_bounded_file(&config_dir.join(filename))?, max_bytes)
}

pub fn read_json_from_file<T>(config_dir: &Path, filename: &str) -> Result<T, ReadJSONFromFileError>
where
    T: for<'de> Deserialize<'de>,
{
    let path = config_dir.join(filename);
    let display = path.display();

    let file = match File::open(&path) {
        Err(why) => {
            warn!("couldn't open {}: {}", display, why);
            return Err(ReadJSONFromFileError);
        },
        Ok(file) => file,
    };
    let buf_reader = BufReader::new(file);

    match serde_json::from_reader(buf_reader) {
        Ok(decoded_buffer) => Ok(decoded_buffer),
        Err(why) => {
            warn!("Could not deserialize file {}", why);
            Err(ReadJSONFromFileError)
        },
    }
}

pub fn write_json_to_file<T: Serialize>(data: &T, config_dir: &Path, filename: &str) {
    match try_write_json_to_file(data, config_dir, filename) {
        Ok(()) => trace!("Saved profile JSON file {filename}"),
        Err(error) => warn!(
            "Could not save profile JSON file {filename} ({:?})",
            error.kind()
        ),
    }
}

pub fn try_write_json_to_file<T: Serialize>(
    data: &T,
    directory: &Path,
    filename: &str,
) -> io::Result<()> {
    try_write_bounded_json_to_file(data, directory, filename, u64::MAX)
}

pub fn try_write_bounded_json_to_file<T: Serialize>(
    data: &T,
    directory: &Path,
    filename: &str,
    max_bytes: u64,
) -> io::Result<()> {
    let destination = directory.join(filename);
    let mut pending = tempfile::NamedTempFile::new_in(directory)?;
    {
        struct LimitedWriter<'a> {
            file: &'a mut File,
            remaining: u64,
        }
        impl Write for LimitedWriter<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if bytes.len() as u64 > self.remaining {
                    return Err(io::ErrorKind::FileTooLarge.into());
                }
                let count = self.file.write(bytes)?;
                self.remaining -= count as u64;
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.file.flush()
            }
        }
        let mut writer = BufWriter::new(LimitedWriter {
            file: pending.as_file_mut(),
            remaining: max_bytes,
        });
        serde_json::to_writer_pretty(&mut writer, data)?;
        writer.flush()?;
    }
    pending.as_file().sync_all()?;
    pending.persist(destination)?;
    #[cfg(unix)]
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[test]
fn bounded_profile_files_use_the_same_limit_for_read_and_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.json");
    try_write_bounded_json_to_file(&"ok", dir.path(), "test.json", 4).unwrap();
    assert!(try_write_bounded_json_to_file(&"large", dir.path(), "test.json", 4).is_err());
    assert_eq!(
        read_bounded_json::<String>(File::open(&path).unwrap(), 4).unwrap(),
        "ok"
    );
    assert!(read_bounded_json::<String>(File::open(path).unwrap(), 3).is_err());
    assert_eq!(
        read_bounded_json_from_file::<String>(dir.path(), "test.json", 4).unwrap(),
        "ok"
    );
    assert!(read_bounded_json_from_file::<String>(dir.path(), "test.json", 3).is_err());
}

#[cfg(unix)]
#[test]
fn bounded_profile_reads_do_not_follow_symlinks() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside.json");
    std::fs::write(&outside, br#""ok""#).unwrap();
    let link = dir.path().join("linked.json");
    symlink(&outside, &link).unwrap();
    let err = read_bounded_json_from_file::<String>(dir.path(), "linked.json", 16).unwrap_err();
    assert_ne!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.kind() == io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(libc::ELOOP));
}

#[test]
fn bounded_text_reads_reject_oversized_and_non_regular_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hosts");
    std::fs::write(&path, "127.0.0.1 example.test\n").unwrap();
    assert_eq!(
        read_bounded_string_from_file(&path, 64).unwrap(),
        "127.0.0.1 example.test\n"
    );
    assert!(read_bounded_string_from_file(&path, 8).is_err());
    assert!(read_bounded_string_from_file(dir.path(), 64).is_err());
    let large = dir.path().join("large");
    std::fs::write(&large, vec![b'#'; 65]).unwrap();
    assert!(read_bounded_string_from_file(&large, 64).is_err());
}

#[cfg(unix)]
#[test]
fn bounded_text_reads_do_not_follow_symlinks() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    std::fs::write(&outside, "127.0.0.1 example.test\n").unwrap();
    let link = dir.path().join("link");
    symlink(&outside, &link).unwrap();
    let error = read_bounded_string_from_file(&link, 64).unwrap_err();
    assert_ne!(error.kind(), io::ErrorKind::InvalidData);
    assert!(
        error.kind() == io::ErrorKind::PermissionDenied ||
            error.raw_os_error() == Some(libc::ELOOP)
    );
}

#[test]
fn failed_profile_json_write_keeps_the_last_complete_file() {
    struct Incomplete;
    impl Serialize for Incomplete {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::{Error, SerializeSeq};
            let mut seq = serializer.serialize_seq(None)?;
            seq.serialize_element("unfinished")?;
            Err(S::Error::custom("stop before the closing bracket"))
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state.json");
    write_json_to_file(&["old"], directory.path(), "state.json");
    let before = std::fs::read(&path).unwrap();
    assert!(try_write_json_to_file(&Incomplete, directory.path(), "state.json").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(directory.path().read_dir().unwrap().count(), 1);
    write_json_to_file(&["new"], directory.path(), "state.json");
    let restored: Vec<String> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(restored, ["new"]);
}

/// A struct for denoting the age of messages; prevents race conditions.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Deserialize,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    MallocSizeOf,
)]
pub struct Epoch(pub u32);

impl Epoch {
    pub fn next(&self) -> Self {
        Self(self.0 + 1)
    }
}

impl From<Epoch> for WebRenderEpoch {
    fn from(val: Epoch) -> Self {
        WebRenderEpoch(val.0)
    }
}

pub trait WebRenderEpochToU16 {
    fn as_u16(&self) -> u16;
}

impl WebRenderEpochToU16 for WebRenderEpoch {
    /// The value of this [`Epoch`] as a u16 value. Note that if this Epoch's
    /// value is more than u16::MAX, then the return value will be modulo
    /// u16::MAX.
    fn as_u16(&self) -> u16 {
        (self.0 % u16::MAX as u32) as u16
    }
}
