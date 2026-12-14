/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::future::{Future, ready};
use std::io::{BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use cap_std::fs::{Dir, OpenOptions};
use headers::{ContentLength, ContentRange, ContentType, HeaderMapExt};
use http::Method;
use net_traits::request::Request;
use net_traits::response::{Response, ResponseBody};
use net_traits::{NetworkError, ResourceFetchTiming};
use servo_url::ServoUrl;
use tokio::sync::mpsc::unbounded_channel;

use crate::fetch::methods::{DoneChannel, FetchContext};
use crate::filemanager_thread::FILE_CHUNK_SIZE;
use crate::local_directory_listing;
use crate::protocols::{
    ProtocolHandler, file_byte_range, partial_content, range_not_satisfiable_error,
};

/// The displayed file path identifies a name inside this already-open directory.
/// Relative links never cause the network process to reopen its root by name.
#[derive(Clone)]
pub(crate) struct FileScope {
    root: PathBuf,
    directory: Arc<Dir>,
}

impl FileScope {
    fn local_path(url: &ServoUrl) -> Option<PathBuf> {
        if url.scheme() != "file" || url.as_url().host().is_some() {
            return None;
        }
        let path = url.to_file_path().ok()?;
        #[cfg(windows)]
        if !matches!(path.components().next(), Some(std::path::Component::Prefix(prefix)) if matches!(prefix.kind(), std::path::Prefix::Disk(_)))
        {
            return None;
        }
        path.is_absolute().then_some(path)
    }

    pub(crate) fn selected(url: &ServoUrl) -> Option<Self> {
        let path = Self::local_path(url)?;
        // The selected root itself must not be a symlink.
        if std::fs::symlink_metadata(&path)
            .ok()?
            .file_type()
            .is_symlink()
        {
            return None;
        }
        let (root, directory) =
            if let Ok(dir) = Dir::open_ambient_dir(&path, cap_std::ambient_authority()) {
                (path, dir)
            } else {
                let parent = path.parent()?;
                (
                    parent.to_owned(),
                    Dir::open_ambient_dir(parent, cap_std::ambient_authority()).ok()?,
                )
            };
        Some(Self {
            root,
            directory: Arc::new(directory),
        })
    }

    pub(crate) fn relative_path(&self, url: &ServoUrl) -> Option<PathBuf> {
        let path = Self::local_path(url)?;
        let relative = path.strip_prefix(&self.root).ok()?;
        if !relative
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return None;
        }
        Some(
            if relative.as_os_str().is_empty() {
                Path::new(".")
            } else {
                relative
            }
            .to_owned(),
        )
    }
}

#[derive(Default)]
pub struct FileProtocolHander {}

impl ProtocolHandler for FileProtocolHander {
    fn load<'a>(
        &'a self,
        request: &'a mut Request,
        done_chan: &mut DoneChannel,
        context: &FetchContext,
    ) -> Pin<Box<dyn Future<Output = Response> + Send + 'a>> {
        let url = request.current_url();

        if request.method != Method::GET {
            return Box::pin(ready(Response::network_error(NetworkError::InvalidMethod)));
        }
        let scope = context
            .preloaded_resources
            .lock()
            .unwrap()
            .file_scope(request);
        let response = if let Some((scope, path)) =
            scope.and_then(|scope| scope.relative_path(&url).map(|path| (scope, path)))
        {
            if let Ok(directory) = scope.directory.open_dir(&path) {
                if request.require_network_client ||
                    request.mode != net_traits::request::RequestMode::Navigate
                {
                    return Box::pin(ready(Response::network_error(
                        NetworkError::LocalDirectoryError,
                    )));
                }
                let show_parent = path != Path::new(".");
                let cancellation = context.cancellation_listener.clone();
                return Box::pin(async move {
                    local_directory_listing::fetch(
                        request,
                        url,
                        directory,
                        show_parent,
                        cancellation,
                    )
                    .await
                });
            }

            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use cap_std::fs::OpenOptionsExt;
                // Refuse a symlink in the final component even if its target would
                // otherwise be reachable through the directory capability.
                options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
            }
            if let Ok(file) = scope.directory.open_with(&path, &options) {
                let file = file.into_std();
                // Get range bounds (if any) and try to seek to the requested offset.
                // If seeking fails, bail out with a NetworkError.
                let Ok(metadata) = file.metadata() else {
                    return Box::pin(ready(Response::network_error(NetworkError::InvalidMethod)));
                };
                if !metadata.is_file() {
                    return Box::pin(ready(Response::network_error(
                        NetworkError::ResourceLoadError("Expected a regular file".into()),
                    )));
                }
                let size = metadata.len();
                let mut response =
                    Response::new(url, ResourceFetchTiming::new(request.timing_type()));
                let range_header = request.headers.get(http::header::RANGE);
                let Some(range) = file_byte_range(range_header, size) else {
                    range_not_satisfiable_error(&mut response, size);
                    return Box::pin(ready(response));
                };
                let mut reader = BufReader::with_capacity(FILE_CHUNK_SIZE, file);
                if reader.seek(SeekFrom::Start(range.start)).is_err() {
                    return Box::pin(ready(Response::network_error(NetworkError::InvalidMethod)));
                }
                let len = range.end - range.start;
                response.headers.typed_insert(ContentLength(len));
                if range_header.is_some() {
                    response.range_requested = true;
                    partial_content(&mut response);
                    if let Ok(content_range) = ContentRange::bytes(range, size) {
                        response.headers.typed_insert(content_range);
                    }
                }
                response.headers.typed_insert(ContentType::from(
                    mime_guess::from_path(&path).first_or_octet_stream(),
                ));
                let (mut done_sender, done_receiver) = unbounded_channel();
                *done_chan = Some((done_sender.clone(), done_receiver));

                *response.body.lock() = ResponseBody::Receiving(vec![]);

                context.filemanager.fetch_file_bytes(
                    &mut done_sender,
                    reader,
                    response.body.clone(),
                    context.cancellation_listener.clone(),
                    Some(len),
                );

                response
            } else {
                Response::network_error(NetworkError::ResourceLoadError(
                    "Opening file failed".into(),
                ))
            }
        } else {
            Response::network_error(NetworkError::LocalDirectoryError)
        };

        Box::pin(ready(response))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_links_stay_in_the_selected_directory() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("selected");
        std::fs::create_dir(&dir).unwrap();
        let page = dir.join("index.html");
        std::fs::write(&page, b"page").unwrap();
        std::fs::write(dir.join("asset"), b"inside").unwrap();
        let sibling = temp.path().join("sibling");
        std::fs::write(&sibling, b"outside").unwrap();
        let page = ServoUrl::from_file_path(page).unwrap();
        let scope = FileScope::selected(&page).unwrap();
        let asset = scope.relative_path(&page.join("asset").unwrap()).unwrap();
        assert_eq!(scope.directory.read(&asset).unwrap(), b"inside");
        assert!(
            scope
                .relative_path(&ServoUrl::from_file_path(sibling).unwrap())
                .is_none()
        );
        assert!(
            FileScope::local_path(&ServoUrl::parse("file://server/share/private").unwrap())
                .is_none()
        );

        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            std::os::unix::fs::symlink("../sibling", dir.join("linked")).unwrap();
            assert!(scope.directory.read("linked").is_err());
            let outside = temp.path().join("outside-secret");
            std::fs::write(&outside, b"outside").unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("absolute-linked")).unwrap();
            let mut options = OpenOptions::new();
            options.read(true);
            options.custom_flags(libc::O_NOFOLLOW);
            assert!(
                scope
                    .directory
                    .open_with("absolute-linked", &options)
                    .is_err()
            );
            let link_url = ServoUrl::from_file_path(dir.join("absolute-linked")).unwrap();
            assert!(FileScope::selected(&link_url).is_none());
            std::fs::rename(&dir, temp.path().join("moved")).unwrap();
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("asset"), b"replacement").unwrap();
            assert_eq!(scope.directory.read(&asset).unwrap(), b"inside");
        }
    }
}
