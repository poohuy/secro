/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;

use cap_std::fs::{Dir, Metadata};
use embedder_traits::resources::{Resource, read_bytes};
use headers::{ContentType, HeaderMapExt};
use jiff::ZonedDateTime;
use net_traits::request::Request;
use net_traits::response::{Response, ResponseBody};
use net_traits::{NetworkError, ResourceFetchTiming};
use servo_config::pref;
use servo_url::ServoUrl;
use url::Url;

use crate::fetch::methods::CancellationListener;

const PAGE_SIZE: usize = 128;

pub(crate) async fn fetch(
    request: &mut Request,
    url: ServoUrl,
    directory: Dir,
    show_parent: bool,
    cancellation: Arc<CancellationListener>,
) -> Response {
    if !pref!(network_local_directory_listing_enabled) {
        // If you want to be able to browse local directories, configure Servo prefs so that
        // "network.local_directory_listing.enabled" is set to true.
        return Response::network_error(NetworkError::LocalDirectoryError);
    }

    let listing_url = url.clone();
    let scan = cancellation.clone();
    let output = match tokio::task::spawn_blocking(move || {
        build_html_directory_listing(
            listing_url.as_url(),
            directory,
            show_parent,
            &scan,
            PAGE_SIZE,
        )
    })
    .await
    {
        _ if cancellation.cancelled() => {
            return Response::network_error(NetworkError::LoadCancelled);
        },
        Ok(Ok(output)) => output,
        _ => return Response::network_error(NetworkError::LocalDirectoryError),
    };

    let mut response = Response::new(url, ResourceFetchTiming::new(request.timing_type()));
    response.headers.typed_insert(ContentType::html());
    *response.body.lock() = ResponseBody::Done(output.into_bytes());

    response
}

/// Build the page by enumerating the same directory descriptor that passed authorization.
fn build_html_directory_listing(
    url: &Url,
    directory: Dir,
    show_parent: bool,
    cancellation: &CancellationListener,
    page_size: usize,
) -> std::io::Result<String> {
    if cancellation.cancelled() {
        return Err(std::io::ErrorKind::Interrupted.into());
    }
    let mut directory_url = url.clone();
    // Query and fragment identify the current view, not any filesystem entry.
    directory_url.set_query(None);
    directory_url.set_fragment(None);

    let mut parent_url_string = String::new();
    if show_parent {
        let mut parent_url = directory_url.clone();
        if let Ok(mut path_segments) = parent_url.path_segments_mut() {
            path_segments.pop_if_empty().pop().push("");
        }
        parent_url.as_str().clone_into(&mut parent_url_string);
    }

    let mut page_html = String::with_capacity(1024);
    page_html.push_str("<!DOCTYPE html>");
    page_html
        .push_str(str::from_utf8(read_bytes(Resource::DirectoryListingHTML).as_ref()).unwrap());

    page_html.push_str("<script>\n");
    write!(
        page_html,
        "setData({}, {}, [",
        script_string_literal(directory_url.as_str()),
        script_string_literal(&parent_url_string)
    )
    .unwrap();

    // Continuations only compare file names. Every file operation still uses
    // the authorized directory handle. Keep metadata work bounded per page.
    let cursor = url.query().filter(|q| q.len() <= 4096).and_then(|_| {
        let mut pairs = url.query_pairs();
        let (key, value) = pairs.next()?;
        if pairs.next().is_some() || value.is_empty() {
            return None;
        }
        match key.as_ref() {
            "after" => Some((false, value)),
            "before" => Some((true, value)),
            _ => None,
        }
    });
    let backwards = cursor.as_ref().is_some_and(|(before, _)| *before);
    let wanted_order = if backwards {
        std::cmp::Ordering::Less
    } else {
        std::cmp::Ordering::Greater
    };
    let mut names = BTreeSet::new();
    let mut more = false;
    for entry in directory.entries()? {
        if cancellation.cancelled() {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        let Ok(name) = entry?.file_name().into_string() else {
            continue;
        };
        if cursor
            .as_ref()
            .is_some_and(|(_, boundary)| name.as_str().cmp(boundary.as_ref()) != wanted_order)
        {
            continue;
        }
        names.insert(name);
        if names.len() > page_size {
            more = true;
            if backwards {
                names.pop_first();
            } else {
                names.pop_last();
            }
        }
    }
    let page_link = |show: bool, direction: &str, boundary: Option<&String>| {
        if !show {
            return None;
        }
        let value = boundary
            .map(String::as_str)
            .or_else(|| cursor.as_ref().map(|(_, v)| v.as_ref()))?;
        let mut link = directory_url.clone();
        link.query_pairs_mut().append_pair(direction, value);
        Some(link)
    };
    let (has_previous, has_next) = if backwards {
        (more, true)
    } else {
        (cursor.is_some(), more)
    };
    let previous = page_link(has_previous, "before", names.first());
    let next = page_link(has_next, "after", names.last());
    for name in names {
        if cancellation.cancelled() {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        let Ok(metadata) = directory.symlink_metadata(&name) else {
            continue;
        };
        write_directory_entry(name, metadata, &directory_url, &mut page_html);
    }

    write!(
        page_html,
        "], {}, {});",
        script_string_literal(previous.as_ref().map(Url::as_str).unwrap_or("")),
        script_string_literal(next.as_ref().map(Url::as_str).unwrap_or("")),
    )
    .unwrap();
    page_html.push_str("</script>\n");

    Ok(page_html)
}

fn write_directory_entry(name: String, metadata: Metadata, url: &Url, output: &mut String) {
    let mut file_url = url.clone();
    {
        let Ok(mut path_segments) = file_url.path_segments_mut() else {
            return;
        };
        path_segments.pop_if_empty().push(&name);
        if metadata.is_dir() {
            path_segments.push("");
        }
    }

    let class = if metadata.is_dir() {
        "directory"
    } else if metadata.is_symlink() {
        "symlink"
    } else {
        "file"
    };

    let file_url_string = script_string_literal(file_url.as_str());
    let file_size = metadata_to_file_size_string(&metadata);
    let last_modified = metadata
        .modified()
        .ok()
        .and_then(|mtime| ZonedDateTime::try_from(mtime.into_std()).ok())
        .map(|timestamp| timestamp.strftime("%F %r").to_string())
        .unwrap_or_default();

    let name = script_string_literal(&name);
    write!(
        output,
        "[{class:?}, {name}, {file_url_string}, {file_size:?}, {last_modified:?}],"
    )
    .unwrap();
}

/// Serialise `value` as a JavaScript string literal that is safe to embed in the
/// inline `<script>` element of the directory listing. `{:?}` produces a valid
/// literal but leaves any `<` (and therefore `</script>`) untouched, which lets a
/// crafted file name close the script element and inject markup into the page.
fn script_string_literal(value: &str) -> String {
    format!("{value:?}").replace('<', "\\u003C")
}

pub fn metadata_to_file_size_string(metadata: &Metadata) -> String {
    if !metadata.is_file() {
        return String::new();
    }

    let mut float_size = metadata.len() as f64;
    let mut prefix_power = 0;
    while float_size > 1000.0 && prefix_power < 3 {
        float_size /= 1000.0;
        prefix_power += 1;
    }

    let prefix = match prefix_power {
        0 => "B",
        1 => "KB",
        2 => "MB",
        _ => "GB",
    };

    format!("{:.2} {prefix}", float_size)
}

#[cfg(test)]
mod tests {
    use super::script_string_literal;

    #[test]
    fn pagination_uses_the_authorized_directory_and_bounds_each_page() {
        use super::*;

        let temp = tempfile::tempdir().unwrap();
        let directory = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        let long = "z".repeat(160);
        for name in ["aaa", "b #", "c", long.as_str()] {
            directory.create(name).unwrap();
        }
        let url = Url::from_directory_path(temp.path()).unwrap();
        let cancel = CancellationListener::default();
        let page = |url: &Url| {
            build_html_directory_listing(url, directory.try_clone().unwrap(), false, &cancel, 2)
        };
        let first = page(&url).unwrap();
        assert!(first.contains("[\"file\", \"aaa\"") && first.contains("[\"file\", \"b #\""));
        assert_eq!(first.matches("[\"file\",").count(), 2);
        let mut next = url.clone();
        next.query_pairs_mut().append_pair("after", "b #");
        assert!(first.contains(next.as_str()));
        let second = page(&next).unwrap();
        assert_eq!(second.matches("[\"file\",").count(), 2);
        assert!(second.contains(&long));
        let mut previous = url.clone();
        previous.query_pairs_mut().append_pair("before", "c");
        assert!(second.contains(previous.as_str()));
        assert!(page(&previous).unwrap().contains("[\"file\", \"aaa\""));
        cancel.cancel();
        assert_eq!(
            page(&url).unwrap_err().kind(),
            std::io::ErrorKind::Interrupted
        );
    }

    #[test]
    fn script_string_literal_neutralises_script_close() {
        let literal = script_string_literal("a</script><img src=x onerror=alert(1)>b");
        assert!(!literal.contains('<'));
        assert!(!literal.to_lowercase().contains("</script"));
    }

    #[test]
    fn script_string_literal_keeps_debug_escaping() {
        // Quotes and backslashes from the input stay escaped so the result is
        // still a valid JavaScript string literal.
        assert_eq!(script_string_literal("a\"b\\c"), r#""a\"b\\c""#);
        assert_eq!(script_string_literal("plain"), r#""plain""#);
    }
}
