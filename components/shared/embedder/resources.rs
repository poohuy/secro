/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::path::PathBuf;
use std::sync::LazyLock;

use bytes::Bytes;
#[doc(hidden)]
pub use inventory as _inventory;
use malloc_size_of::MallocSizeOf;
use serde::{Deserialize, Serialize};

/// Fill a text placeholder in an internal HTML error page after substituting trusted fields.
pub fn render_error_text(template: &str, placeholder: &str, message: &str) -> String {
    let mut escaped = String::with_capacity(message.len());
    for ch in message.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    template.replace(placeholder, &escaped)
}

#[test]
fn error_page_displays_diagnostic_as_text() {
    assert_eq!(
        render_error_text(
            "<p>${reason}</p>",
            "${reason}",
            r#"<tag> & "' ${secret} Sample 🧪"#
        ),
        "<p>&lt;tag&gt; &amp; &quot;&#39; ${secret} Sample 🧪</p>",
    );
}

/// A static reference to a ResourceReader
///
/// If you need to initialize the resource reader at runtime, use interior mutability.
///
/// # Examples
///
/// ```standalone_crate
/// use embedder_traits::resources::{Resource, ResourceBytes, ResourceReaderMethods};
/// use std::{path::PathBuf, sync::OnceLock};
///
/// struct Reader(OnceLock<PathBuf>);
/// static READER: Reader = Reader(OnceLock::new());
/// embedder_traits::submit_resource_reader!(&READER);
///
/// impl ResourceReaderMethods for Reader {
///     fn read(&self, resource: Resource) -> ResourceBytes {
///         let path = self.0.get().expect("initialize resources first").join(resource.filename());
///         ResourceBytes::from_vec(std::fs::read(path).expect("packaged resource"))
///     }
///     fn sandbox_access_files(&self) -> Vec<PathBuf> { Vec::new() }
///     fn sandbox_access_files_dirs(&self) -> Vec<PathBuf> {
///         self.0.get().iter().map(|dir| (*dir).clone()).collect()
///     }
/// }
/// READER.0.set(PathBuf::from("resources")).unwrap();
/// assert_eq!(READER.sandbox_access_files_dirs(), [PathBuf::from("resources")]);
/// ```
pub type ResourceReader = &'static (dyn ResourceReaderMethods + Sync + Send);

/// Register the [`ResourceReader`] implementation.
///
/// This should be added at most once in the whole project.
/// In particular this means you should make sure to disable the (default)
/// `baked-in-resources` feature of servo if you want to override the default reader.
///
/// # Examples
///
/// Put `submit_resource_reader` invocations **outside** any function body:
/// ```standalone_crate
/// # use embedder_traits::resources::{Resource, ResourceBytes, ResourceReaderMethods};
/// # use std::path::PathBuf;
/// # struct Reader;
/// # impl ResourceReaderMethods for Reader {
/// #     fn read(&self, _: Resource) -> ResourceBytes { ResourceBytes::from_static(b"example") }
/// #     fn sandbox_access_files(&self) -> Vec<PathBuf> { Vec::new() }
/// #     fn sandbox_access_files_dirs(&self) -> Vec<PathBuf> { Vec::new() }
/// # }
/// embedder_traits::submit_resource_reader!(&Reader);
/// # fn main() {
/// # assert_eq!(embedder_traits::resources::read_bytes(Resource::DomainList).into_vec(), b"example");
/// # }
/// ```
#[macro_export]
macro_rules! submit_resource_reader {
    ($resource_reader:expr) => {
        $crate::resources::_inventory::submit! {
            $resource_reader as $crate::resources::ResourceReader
        }
    };
}

// The embedder may register a resource reader via `submit_resource_reader!()`
// Note: A weak symbol would perhaps be preferable, but that isn't available in stable rust yet.
inventory::collect!(ResourceReader);

static RESOURCE_READER: LazyLock<ResourceReader> = {
    LazyLock::new(|| {
        let mut resource_reader_iterator = inventory::iter::<ResourceReader>.into_iter();
        let Some(resource_reader) = resource_reader_iterator.next() else {
            panic!("No resource reader registered");
        };
        if resource_reader_iterator.next().is_some() {
            log::error!(
                "Multiple resource readers registered. Taking the first implementation \
                (random, non deterministic order). This is a bug! Check usages of \
                `submit_resource_reader!()`. Perhaps you meant to disable the default resource reader \
                (selected by depending on the `servo-default-resources` crate) ?"
            );
        }
        *resource_reader
    })
};

pub fn read_bytes(res: Resource) -> ResourceBytes {
    RESOURCE_READER.read(res)
}

/// Consider using [`read_bytes`] with `str::from_utf8` if you can use a `&str`.
pub fn read_string(res: Resource) -> String {
    String::from_utf8(read_bytes(res).into_vec()).unwrap()
}

pub fn sandbox_access_files() -> Vec<PathBuf> {
    RESOURCE_READER.sandbox_access_files()
}

pub fn sandbox_access_files_dirs() -> Vec<PathBuf> {
    RESOURCE_READER.sandbox_access_files_dirs()
}

pub enum Resource {
    /// A list of GATT services that are blocked from being used by web bluetooth.
    /// The format of the file is a list of UUIDs, one per line, with an optional second word to specify the
    /// type of blocklist.
    /// It can be empty but then all GATT services will be allowed.
    BluetoothBlocklist,
    /// A list of domain names that are considered public suffixes, typically obtained from <https://publicsuffix.org/list/>.
    /// The Public Suffix List is a cross-vendor initiative to provide an accurate list of domain name suffixes
    /// that are under the control of a registry. This is used to prevent cookies from being set for top-level
    /// domains that are not controlled by the same entity as the website.
    /// It can be empty but all domain names will be considered not public suffixes.
    DomainList,
    /// A preloaded list of HTTP Strict Transport Security. It can be an empty list and
    /// `HstsList::default()` will be called.
    HstsPreloadList,
    /// A HTML page to display when `net_traits::NetworkError::SslValidation` network error is
    /// reported.
    /// The page contains placeholder `${reason}` for the error code and `${bytes}` for the certificate bytes,
    /// and can include a disabled button with id `allow` for native approval.
    /// It can be empty but then nothing will be displayed when a certificate error occurs.
    BadCertHTML,
    /// A HTML page to display when any network error occurs that is not related to SSL validation.
    /// The message can contain a placeholder `${reason}` for the error code.
    /// It can be empty but then nothing will be displayed when an internal error occurs.
    NetErrorHTML,
    /// A placeholder image to display if we couldn't get the requested image.
    ///
    /// ## Panic
    ///
    /// If the resource is not provided, servo will fallback to a baked in default (See resources/rippy.png).
    /// However, if the image is provided but invalid, Servo will crash.
    BrokenImageIcon,
    /// A placeholder HTML page to display when the code responsible for rendering a page panics and the original
    /// page can no longer be displayed.
    /// The message can contain a placeholder `${details}` for the error details.
    /// It can be empty but then nothing will be displayed when a crash occurs.
    CrashHTML,
    /// A HTML page to display when a directory listing is requested.
    /// The page contains a js function `setData` that will then be used to build the list of directory.
    /// It can be empty but then nothing will be displayed when a directory listing is requested.
    DirectoryListingHTML,
    /// A HTML page that is used for the about:memory url.
    AboutMemoryHTML,
    /// RPC script for the Debugger API on behalf of devtools.
    DebuggerJS,
    /// A HTML page to display a pretty printed view of a json document.
    JsonViewerHTML,
}

impl Resource {
    pub fn filename(&self) -> &'static str {
        match self {
            Resource::BluetoothBlocklist => "gatt_blocklist.txt",
            Resource::DomainList => "public_domains.txt",
            Resource::HstsPreloadList => "hsts_preload.fstmap",
            Resource::BadCertHTML => "badcert.html",
            Resource::NetErrorHTML => "neterror.html",
            Resource::BrokenImageIcon => "rippy.png",
            Resource::CrashHTML => "crash.html",
            Resource::DirectoryListingHTML => "directory-listing.html",
            Resource::AboutMemoryHTML => "about-memory.html",
            Resource::DebuggerJS => "debugger.js",
            Resource::JsonViewerHTML => "json-viewer.html",
        }
    }
}

/// Struct for efficiently referencing bytes from [`ResourceReaderMethods`].
/// Can be treated as `&[u8]`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ResourceBytes {
    bytes: Bytes,
}

impl AsRef<[u8]> for ResourceBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl MallocSizeOf for ResourceBytes {
    fn size_of(&self, ops: &mut malloc_size_of::MallocSizeOfOps) -> usize {
        self.bytes.size_of(ops)
    }
}

impl ResourceBytes {
    /// Construct from static. Does not allocate.
    pub fn from_static(bytes: &'static [u8]) -> Self {
        ResourceBytes {
            bytes: Bytes::from_static(bytes),
        }
    }

    /// Construct from vec. Takes the allocation
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        ResourceBytes {
            bytes: bytes.into(),
        }
    }

    /// Construct from owner. Useful for mmap'ed files or similar. Takes the owner.
    pub fn from_owner<T: AsRef<[u8]> + Send + Sync + 'static>(owner: T) -> Self {
        ResourceBytes {
            bytes: Bytes::from_owner(owner),
        }
    }

    /// Returns the constructed bytes. This might involve a copy
    pub fn into_vec(self) -> Vec<u8> {
        self.bytes.into()
    }
}

pub trait ResourceReaderMethods {
    /// Read a named [`Resource`].
    ///
    /// The implementation must be functional in all Servo processes.
    fn read(&self, res: Resource) -> ResourceBytes;
    /// Files that should remain accessible after sandboxing the content process.
    ///
    /// If the resources are shipped as files, then the files should be listed here,
    /// or the parent directory in [sandbox_access_files_dirs].
    fn sandbox_access_files(&self) -> Vec<PathBuf>;
    /// Directories that should remain accessible after sandboxing the content process.
    ///
    /// If resources are shipped as files, then the directory containing them be listed
    /// here to ensure the content process can access the files.
    fn sandbox_access_files_dirs(&self) -> Vec<PathBuf>;
}
