/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! C-facing data types and conversion helpers shared by the delegate and
//! manager bindings.

use std::ffi::{CString, c_char, c_int};

use servo_api::profile_traits::mem::MemoryReportResult;
use servo_api::{
    AllowOrDenyRequest, AuthenticationRequest, BluetoothDeviceSelectionRequest, ConsoleLogLevel,
    ContextMenuAction, CreateNewWebViewRequest, Cursor, EmbedderControl, EmbedderControlId,
    FilterPattern, InputMethodType, InterceptedWebResourceLoad, MediaSessionActionType,
    MediaSessionEvent, MediaSessionPlaybackState, NamedCursor, NavigationRequest,
    PermissionFeature, PermissionRequest, SelectElementOptionOrOptgroup, WebResourceLoad,
    WebResourceResponse, accesskit,
};

/// Replaces interior NUL bytes with spaces so strings remain representable as
/// NUL-terminated C strings without silently truncating at the first NUL.
fn normalize_nul_bytes(value: &str) -> Vec<u8> {
    value
        .bytes()
        .map(|byte| if byte == 0 { b' ' } else { byte })
        .collect()
}

/// Converts a Rust string into a NUL-terminated C string, replacing interior
/// NUL bytes with spaces so the result is always usable at the FFI boundary.
pub(crate) fn to_cstring(value: &str) -> CString {
    CString::new(normalize_nul_bytes(value)).unwrap_or_default()
}

/// Converts arbitrary bytes into a NUL-terminated C string, replacing interior
/// NUL bytes with spaces. Used for HTTP header values, which are byte strings
/// and may contain non-UTF-8 obs-text octets (`0x80..=0xFF`).
pub(crate) fn to_cstring_bytes(value: &[u8]) -> CString {
    let normalized: Vec<u8> = value
        .iter()
        .map(|&byte| if byte == 0 { b' ' } else { byte })
        .collect();
    CString::new(normalized).unwrap_or_default()
}

/// Allocates a NUL-terminated copy of `value` with the system allocator, so
/// C callers can release it with [`crate::servo_string_free`] or `free()`.
/// Interior NUL bytes are normalized to spaces, matching [`to_cstring`].
pub(crate) fn create_c_string(value: &str) -> *mut c_char {
    let normalized = normalize_nul_bytes(value);
    let Some(size) = normalized.len().checked_add(1) else {
        return std::ptr::null_mut();
    };
    // SAFETY: `malloc` is safe to call and returns null on failure.
    let buffer = unsafe { libc::malloc(size) as *mut u8 };
    if buffer.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: `buffer` has room for `normalized.len()` bytes plus the
    // terminator.
    unsafe {
        std::ptr::copy_nonoverlapping(normalized.as_ptr(), buffer, normalized.len());
        buffer.add(normalized.len()).write(0);
    }
    buffer.cast()
}

pub(crate) fn create_c_string_opt(value: Option<&str>) -> *mut c_char {
    value.map_or(std::ptr::null_mut(), create_c_string)
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoPermissionFeature {
    Unknown = -1,
    LocalNetwork = 0,
    Geolocation = 1,
    Notifications = 2,
    Push = 3,
    Midi = 4,
    Camera = 5,
    Microphone = 6,
    CameraAndMicrophone = 7,
    Speaker = 8,
    DeviceInfo = 9,
    BackgroundSync = 10,
    Bluetooth = 11,
    PersistentStorage = 12,
    ScreenWakeLock = 13,
    Gamepad = 14,
    ClipboardRead = 15,
    ClipboardWrite = 16,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoWakeLockType {
    Screen = 0,
}

pub(crate) fn feature_to_c(
    feature: PermissionFeature,
) -> (ServoPermissionFeature, Option<ServoWakeLockType>) {
    match feature {
        PermissionFeature::LocalNetwork => (ServoPermissionFeature::LocalNetwork, None),
        PermissionFeature::Geolocation => (ServoPermissionFeature::Geolocation, None),
        PermissionFeature::Notifications => (ServoPermissionFeature::Notifications, None),
        PermissionFeature::Push => (ServoPermissionFeature::Push, None),
        PermissionFeature::Midi => (ServoPermissionFeature::Midi, None),
        PermissionFeature::Camera => (ServoPermissionFeature::Camera, None),
        PermissionFeature::Microphone => (ServoPermissionFeature::Microphone, None),
        PermissionFeature::CameraAndMicrophone => {
            (ServoPermissionFeature::CameraAndMicrophone, None)
        },
        PermissionFeature::Speaker => (ServoPermissionFeature::Speaker, None),
        PermissionFeature::DeviceInfo => (ServoPermissionFeature::DeviceInfo, None),
        PermissionFeature::BackgroundSync => (ServoPermissionFeature::BackgroundSync, None),
        PermissionFeature::Bluetooth => (ServoPermissionFeature::Bluetooth, None),
        PermissionFeature::PersistentStorage => (ServoPermissionFeature::PersistentStorage, None),
        PermissionFeature::ScreenWakeLock(_) => (
            ServoPermissionFeature::ScreenWakeLock,
            Some(ServoWakeLockType::Screen),
        ),
        PermissionFeature::Gamepad => (ServoPermissionFeature::Gamepad, None),
        PermissionFeature::ClipboardRead => (ServoPermissionFeature::ClipboardRead, None),
        PermissionFeature::ClipboardWrite => (ServoPermissionFeature::ClipboardWrite, None),
    }
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoPixelFormat {
    Unknown = -1,
    K8 = 0,
    KA8 = 1,
    RGB8 = 2,
    RGBA8 = 3,
    BGRA8 = 4,
}

pub(crate) fn pixel_format_to_c(format: servo_api::PixelFormat) -> ServoPixelFormat {
    match format {
        servo_api::PixelFormat::K8 => ServoPixelFormat::K8,
        servo_api::PixelFormat::KA8 => ServoPixelFormat::KA8,
        servo_api::PixelFormat::RGB8 => ServoPixelFormat::RGB8,
        servo_api::PixelFormat::RGBA8 => ServoPixelFormat::RGBA8,
        servo_api::PixelFormat::BGRA8 => ServoPixelFormat::BGRA8,
    }
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoCursorKind {
    Named = 0,
    Image = 1,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoNamedCursor {
    None = 0,
    Default = 1,
    Pointer = 2,
    ContextMenu = 3,
    Help = 4,
    Progress = 5,
    Wait = 6,
    Cell = 7,
    Crosshair = 8,
    Text = 9,
    VerticalText = 10,
    Alias = 11,
    Copy = 12,
    Move = 13,
    NoDrop = 14,
    NotAllowed = 15,
    Grab = 16,
    Grabbing = 17,
    EResize = 18,
    NResize = 19,
    NeResize = 20,
    NwResize = 21,
    SResize = 22,
    SeResize = 23,
    SwResize = 24,
    WResize = 25,
    EwResize = 26,
    NsResize = 27,
    NeswResize = 28,
    NwseResize = 29,
    ColResize = 30,
    RowResize = 31,
    AllScroll = 32,
    ZoomIn = 33,
    ZoomOut = 34,
}

pub(crate) fn named_cursor_to_c(cursor: NamedCursor) -> ServoNamedCursor {
    match cursor {
        NamedCursor::None => ServoNamedCursor::None,
        NamedCursor::Default => ServoNamedCursor::Default,
        NamedCursor::Pointer => ServoNamedCursor::Pointer,
        NamedCursor::ContextMenu => ServoNamedCursor::ContextMenu,
        NamedCursor::Help => ServoNamedCursor::Help,
        NamedCursor::Progress => ServoNamedCursor::Progress,
        NamedCursor::Wait => ServoNamedCursor::Wait,
        NamedCursor::Cell => ServoNamedCursor::Cell,
        NamedCursor::Crosshair => ServoNamedCursor::Crosshair,
        NamedCursor::Text => ServoNamedCursor::Text,
        NamedCursor::VerticalText => ServoNamedCursor::VerticalText,
        NamedCursor::Alias => ServoNamedCursor::Alias,
        NamedCursor::Copy => ServoNamedCursor::Copy,
        NamedCursor::Move => ServoNamedCursor::Move,
        NamedCursor::NoDrop => ServoNamedCursor::NoDrop,
        NamedCursor::NotAllowed => ServoNamedCursor::NotAllowed,
        NamedCursor::Grab => ServoNamedCursor::Grab,
        NamedCursor::Grabbing => ServoNamedCursor::Grabbing,
        NamedCursor::EResize => ServoNamedCursor::EResize,
        NamedCursor::NResize => ServoNamedCursor::NResize,
        NamedCursor::NeResize => ServoNamedCursor::NeResize,
        NamedCursor::NwResize => ServoNamedCursor::NwResize,
        NamedCursor::SResize => ServoNamedCursor::SResize,
        NamedCursor::SeResize => ServoNamedCursor::SeResize,
        NamedCursor::SwResize => ServoNamedCursor::SwResize,
        NamedCursor::WResize => ServoNamedCursor::WResize,
        NamedCursor::EwResize => ServoNamedCursor::EwResize,
        NamedCursor::NsResize => ServoNamedCursor::NsResize,
        NamedCursor::NeswResize => ServoNamedCursor::NeswResize,
        NamedCursor::NwseResize => ServoNamedCursor::NwseResize,
        NamedCursor::ColResize => ServoNamedCursor::ColResize,
        NamedCursor::RowResize => ServoNamedCursor::RowResize,
        NamedCursor::AllScroll => ServoNamedCursor::AllScroll,
        NamedCursor::ZoomIn => ServoNamedCursor::ZoomIn,
        NamedCursor::ZoomOut => ServoNamedCursor::ZoomOut,
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ServoCursor {
    pub kind: ServoCursorKind,
    pub named: ServoNamedCursor,
    pub has_image: bool,
    pub image_width: u32,
    pub image_height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
}

pub(crate) fn cursor_to_c(cursor: Cursor) -> ServoCursor {
    match cursor {
        Cursor::Named(named) => ServoCursor {
            kind: ServoCursorKind::Named,
            named: named_cursor_to_c(named),
            has_image: false,
            image_width: 0,
            image_height: 0,
            hotspot_x: 0,
            hotspot_y: 0,
        },
        Cursor::Image(image) => {
            let metadata = image.metadata();
            ServoCursor {
                kind: ServoCursorKind::Image,
                named: ServoNamedCursor::Default,
                has_image: true,
                image_width: image.image().width,
                image_height: image.image().height,
                hotspot_x: metadata.hotspot.0,
                hotspot_y: metadata.hotspot.1,
            }
        },
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ServoRgbColor {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ServoDeviceIntRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ServoScreenGeometry {
    pub has_value: bool,
    pub width: i32,
    pub height: i32,
    pub available_width: i32,
    pub available_height: i32,
    pub window_x: i32,
    pub window_y: i32,
    pub window_width: i32,
    pub window_height: i32,
}

impl ServoScreenGeometry {
    pub(crate) const fn none() -> Self {
        Self {
            has_value: false,
            width: 0,
            height: 0,
            available_width: 0,
            available_height: 0,
            window_x: 0,
            window_y: 0,
            window_width: 0,
            window_height: 0,
        }
    }
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoMediaSessionEventKind {
    SetMetadata = 0,
    PlaybackStateChange = 1,
    SetPositionState = 2,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoMediaSessionPlaybackState {
    None = 1,
    Playing = 2,
    Paused = 3,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ServoMediaSessionEvent {
    pub kind: ServoMediaSessionEventKind,
    pub title: *const c_char,
    pub artist: *const c_char,
    pub album: *const c_char,
    pub playback_state: ServoMediaSessionPlaybackState,
    pub duration: f64,
    pub playback_rate: f64,
    pub position: f64,
}

pub(crate) struct MediaSessionEventC {
    pub event: ServoMediaSessionEvent,
    _strings: Vec<CString>,
}

pub(crate) fn media_session_event_to_c(event: &MediaSessionEvent) -> MediaSessionEventC {
    let mut strings = Vec::new();
    let mut result = ServoMediaSessionEvent {
        kind: ServoMediaSessionEventKind::SetMetadata,
        title: std::ptr::null(),
        artist: std::ptr::null(),
        album: std::ptr::null(),
        playback_state: ServoMediaSessionPlaybackState::None,
        duration: 0.0,
        playback_rate: 0.0,
        position: 0.0,
    };
    match event {
        MediaSessionEvent::SetMetadata(metadata) => {
            result.kind = ServoMediaSessionEventKind::SetMetadata;
            strings.push(to_cstring(&metadata.title));
            strings.push(to_cstring(&metadata.artist));
            strings.push(to_cstring(&metadata.album));
            result.title = strings[0].as_ptr();
            result.artist = strings[1].as_ptr();
            result.album = strings[2].as_ptr();
        },
        MediaSessionEvent::PlaybackStateChange(state) => {
            result.kind = ServoMediaSessionEventKind::PlaybackStateChange;
            result.playback_state = match state {
                MediaSessionPlaybackState::None_ => ServoMediaSessionPlaybackState::None,
                MediaSessionPlaybackState::Playing => ServoMediaSessionPlaybackState::Playing,
                MediaSessionPlaybackState::Paused => ServoMediaSessionPlaybackState::Paused,
            };
        },
        MediaSessionEvent::SetPositionState(state) => {
            result.kind = ServoMediaSessionEventKind::SetPositionState;
            result.duration = state.duration;
            result.playback_rate = state.playback_rate;
            result.position = state.position;
        },
    }
    MediaSessionEventC {
        event: result,
        _strings: strings,
    }
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoConsoleLogLevel {
    Log = 0,
    Debug = 1,
    Info = 2,
    Warn = 3,
    Error = 4,
    Trace = 5,
    Dir = 6,
    Table = 7,
}

pub(crate) fn console_log_level_to_c(level: ConsoleLogLevel) -> ServoConsoleLogLevel {
    match level {
        ConsoleLogLevel::Log => ServoConsoleLogLevel::Log,
        ConsoleLogLevel::Debug => ServoConsoleLogLevel::Debug,
        ConsoleLogLevel::Info => ServoConsoleLogLevel::Info,
        ConsoleLogLevel::Warn => ServoConsoleLogLevel::Warn,
        ConsoleLogLevel::Error => ServoConsoleLogLevel::Error,
        ConsoleLogLevel::Trace => ServoConsoleLogLevel::Trace,
        ConsoleLogLevel::Dir => ServoConsoleLogLevel::Dir,
        ConsoleLogLevel::Table => ServoConsoleLogLevel::Table,
    }
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoContextMenuAction {
    GoBack = 0,
    GoForward = 1,
    Reload = 2,
    CopyLink = 3,
    OpenLinkInNewWebView = 4,
    CopyImageLink = 5,
    OpenImageInNewView = 6,
    Cut = 7,
    Copy = 8,
    Paste = 9,
    SelectAll = 10,
}

pub(crate) fn context_menu_action_to_c(action: ContextMenuAction) -> ServoContextMenuAction {
    match action {
        ContextMenuAction::GoBack => ServoContextMenuAction::GoBack,
        ContextMenuAction::GoForward => ServoContextMenuAction::GoForward,
        ContextMenuAction::Reload => ServoContextMenuAction::Reload,
        ContextMenuAction::CopyLink => ServoContextMenuAction::CopyLink,
        ContextMenuAction::OpenLinkInNewWebView => ServoContextMenuAction::OpenLinkInNewWebView,
        ContextMenuAction::CopyImageLink => ServoContextMenuAction::CopyImageLink,
        ContextMenuAction::OpenImageInNewView => ServoContextMenuAction::OpenImageInNewView,
        ContextMenuAction::Cut => ServoContextMenuAction::Cut,
        ContextMenuAction::Copy => ServoContextMenuAction::Copy,
        ContextMenuAction::Paste => ServoContextMenuAction::Paste,
        ContextMenuAction::SelectAll => ServoContextMenuAction::SelectAll,
    }
}

pub(crate) fn context_menu_action_from_c(action: c_int) -> Option<ContextMenuAction> {
    Some(match action {
        action if action == ServoContextMenuAction::GoBack as c_int => ContextMenuAction::GoBack,
        action if action == ServoContextMenuAction::GoForward as c_int => {
            ContextMenuAction::GoForward
        },
        action if action == ServoContextMenuAction::Reload as c_int => ContextMenuAction::Reload,
        action if action == ServoContextMenuAction::CopyLink as c_int => {
            ContextMenuAction::CopyLink
        },
        action if action == ServoContextMenuAction::OpenLinkInNewWebView as c_int => {
            ContextMenuAction::OpenLinkInNewWebView
        },
        action if action == ServoContextMenuAction::CopyImageLink as c_int => {
            ContextMenuAction::CopyImageLink
        },
        action if action == ServoContextMenuAction::OpenImageInNewView as c_int => {
            ContextMenuAction::OpenImageInNewView
        },
        action if action == ServoContextMenuAction::Cut as c_int => ContextMenuAction::Cut,
        action if action == ServoContextMenuAction::Copy as c_int => ContextMenuAction::Copy,
        action if action == ServoContextMenuAction::Paste as c_int => ContextMenuAction::Paste,
        action if action == ServoContextMenuAction::SelectAll as c_int => {
            ContextMenuAction::SelectAll
        },
        _ => return None,
    })
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoInputMethodType {
    Color = 0,
    Date = 1,
    DatetimeLocal = 2,
    Email = 3,
    Month = 4,
    Number = 5,
    Password = 6,
    Search = 7,
    Tel = 8,
    Text = 9,
    Time = 10,
    Url = 11,
    Week = 12,
}

pub(crate) fn input_method_type_to_c(input_type: InputMethodType) -> ServoInputMethodType {
    match input_type {
        InputMethodType::Color => ServoInputMethodType::Color,
        InputMethodType::Date => ServoInputMethodType::Date,
        InputMethodType::DatetimeLocal => ServoInputMethodType::DatetimeLocal,
        InputMethodType::Email => ServoInputMethodType::Email,
        InputMethodType::Month => ServoInputMethodType::Month,
        InputMethodType::Number => ServoInputMethodType::Number,
        InputMethodType::Password => ServoInputMethodType::Password,
        InputMethodType::Search => ServoInputMethodType::Search,
        InputMethodType::Tel => ServoInputMethodType::Tel,
        InputMethodType::Text => ServoInputMethodType::Text,
        InputMethodType::Time => ServoInputMethodType::Time,
        InputMethodType::Url => ServoInputMethodType::Url,
        InputMethodType::Week => ServoInputMethodType::Week,
    }
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoEmbedderControlKind {
    Unknown = -1,
    SelectElement = 0,
    ColorPicker = 1,
    FilePicker = 2,
    InputMethod = 3,
    SimpleDialog = 4,
    ContextMenu = 5,
    Tooltip = 6,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoSimpleDialogKind {
    Alert = 0,
    Confirm = 1,
    Prompt = 2,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub enum ServoMediaSessionAction {
    Play = 0,
    Pause = 1,
    SeekBackward = 2,
    SeekForward = 3,
    PreviousTrack = 4,
    NextTrack = 5,
    SkipAd = 6,
    Stop = 7,
    SeekTo = 8,
}

pub(crate) fn media_session_action_from_c(action: c_int) -> Option<MediaSessionActionType> {
    Some(match action {
        action if action == ServoMediaSessionAction::Play as c_int => MediaSessionActionType::Play,
        action if action == ServoMediaSessionAction::Pause as c_int => {
            MediaSessionActionType::Pause
        },
        action if action == ServoMediaSessionAction::SeekBackward as c_int => {
            MediaSessionActionType::SeekBackward
        },
        action if action == ServoMediaSessionAction::SeekForward as c_int => {
            MediaSessionActionType::SeekForward
        },
        action if action == ServoMediaSessionAction::PreviousTrack as c_int => {
            MediaSessionActionType::PreviousTrack
        },
        action if action == ServoMediaSessionAction::NextTrack as c_int => {
            MediaSessionActionType::NextTrack
        },
        action if action == ServoMediaSessionAction::SkipAd as c_int => {
            MediaSessionActionType::SkipAd
        },
        action if action == ServoMediaSessionAction::Stop as c_int => MediaSessionActionType::Stop,
        action if action == ServoMediaSessionAction::SeekTo as c_int => {
            MediaSessionActionType::SeekTo
        },
        _ => return None,
    })
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub enum ServoTheme {
    Light = 0,
    Dark = 1,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub enum ServoScrollKind {
    Delta = 0,
    Start = 1,
    End = 2,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoStorageProfile {
    Public = 0,
    Private = 1,
    Both = 2,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub enum ServoAccessibilityAction {
    Click = 0,
    Focus = 1,
    Blur = 2,
    Collapse = 3,
    Expand = 4,
    HideTooltip = 5,
    ShowTooltip = 6,
    ScrollDown = 7,
    ScrollLeft = 8,
    ScrollRight = 9,
    ScrollUp = 10,
    ScrollIntoView = 11,
    ShowContextMenu = 12,
    SetValue = 13,
    ReplaceSelectedText = 14,
    Increment = 15,
    Decrement = 16,
}

pub(crate) fn accessibility_action_from_c(action: c_int) -> Option<accesskit::Action> {
    Some(match action {
        action if action == ServoAccessibilityAction::Click as c_int => accesskit::Action::Click,
        action if action == ServoAccessibilityAction::Focus as c_int => accesskit::Action::Focus,
        action if action == ServoAccessibilityAction::Blur as c_int => accesskit::Action::Blur,
        action if action == ServoAccessibilityAction::Collapse as c_int => {
            accesskit::Action::Collapse
        },
        action if action == ServoAccessibilityAction::Expand as c_int => accesskit::Action::Expand,
        action if action == ServoAccessibilityAction::HideTooltip as c_int => {
            accesskit::Action::HideTooltip
        },
        action if action == ServoAccessibilityAction::ShowTooltip as c_int => {
            accesskit::Action::ShowTooltip
        },
        action if action == ServoAccessibilityAction::ScrollDown as c_int => {
            accesskit::Action::ScrollDown
        },
        action if action == ServoAccessibilityAction::ScrollLeft as c_int => {
            accesskit::Action::ScrollLeft
        },
        action if action == ServoAccessibilityAction::ScrollRight as c_int => {
            accesskit::Action::ScrollRight
        },
        action if action == ServoAccessibilityAction::ScrollUp as c_int => {
            accesskit::Action::ScrollUp
        },
        action if action == ServoAccessibilityAction::ScrollIntoView as c_int => {
            accesskit::Action::ScrollIntoView
        },
        action if action == ServoAccessibilityAction::ShowContextMenu as c_int => {
            accesskit::Action::ShowContextMenu
        },
        action if action == ServoAccessibilityAction::SetValue as c_int => {
            accesskit::Action::SetValue
        },
        action if action == ServoAccessibilityAction::ReplaceSelectedText as c_int => {
            accesskit::Action::ReplaceSelectedText
        },
        action if action == ServoAccessibilityAction::Increment as c_int => {
            accesskit::Action::Increment
        },
        action if action == ServoAccessibilityAction::Decrement as c_int => {
            accesskit::Action::Decrement
        },
        _ => return None,
    })
}

// Opaque request handles handed to embedder callbacks. The embedder must
// consume each non-null handle exactly once by calling one of its response
// functions or its `*_free` function.

// cbindgen:opaque
pub struct ServoNavigationRequest {
    pub(crate) inner: Option<NavigationRequest>,
    pub(crate) url: CString,
}

// cbindgen:opaque
pub struct ServoAllowOrDenyRequest {
    pub(crate) inner: Option<AllowOrDenyRequest>,
}

// cbindgen:opaque
pub struct ServoPermissionRequest {
    pub(crate) inner: Option<PermissionRequest>,
    pub(crate) feature: ServoPermissionFeature,
    pub(crate) wake_lock_type: Option<ServoWakeLockType>,
    pub(crate) origin: Option<CString>,
    pub(crate) local_network_message: Option<CString>,
}

// cbindgen:opaque
pub struct ServoAuthenticationRequest {
    pub(crate) inner: Option<AuthenticationRequest>,
    pub(crate) url: CString,
    pub(crate) for_proxy: bool,
}

// cbindgen:opaque
pub struct ServoCreateNewWebViewRequest {
    pub(crate) inner: Option<CreateNewWebViewRequest>,
}

// cbindgen:opaque
pub struct ServoBluetoothDeviceSelectionRequest {
    pub(crate) inner: Option<BluetoothDeviceSelectionRequest>,
    pub(crate) devices: Vec<(CString, CString)>,
}

// cbindgen:opaque
pub struct ServoEmbedderControl {
    pub(crate) inner: Option<EmbedderControl>,
}

// cbindgen:opaque
pub struct ServoWebResourceLoad {
    pub(crate) inner: Option<WebResourceLoad>,
    pub(crate) url: CString,
    pub(crate) method: CString,
    pub(crate) destination: CString,
    pub(crate) referrer: Option<CString>,
    pub(crate) headers: Vec<(CString, CString)>,
    pub(crate) is_for_main_frame: bool,
    pub(crate) is_redirect: bool,
}

// cbindgen:opaque
pub struct ServoWebResourceResponse {
    pub(crate) inner: Option<WebResourceResponse>,
}

// cbindgen:opaque
pub struct ServoInterceptedWebResourceLoad {
    pub(crate) inner: Option<InterceptedWebResourceLoad>,
    pub(crate) sent_bytes: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ServoProtocolHandlerRegistration {
    pub scheme: *const c_char,
    pub url: *const c_char,
    pub is_register: bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ServoNotificationAction {
    pub name: *const c_char,
    pub title: *const c_char,
    pub icon_url: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ServoNotification {
    pub title: *const c_char,
    pub body: *const c_char,
    pub tag: *const c_char,
    pub language: *const c_char,
    pub require_interaction: bool,
    pub has_silent: bool,
    pub silent: bool,
    pub icon_url: *const c_char,
    pub badge_url: *const c_char,
    pub image_url: *const c_char,
    pub actions: *const ServoNotificationAction,
    pub action_count: usize,
}

pub(crate) struct NotificationC {
    pub notification: ServoNotification,
    // Keeps the strings and action array alive for the duration of a callback.
    _strings: Vec<CString>,
    _actions: Vec<ServoNotificationAction>,
}

pub(crate) fn notification_to_c(notification: &servo_api::Notification) -> NotificationC {
    let mut strings = Vec::new();
    let mut push = |value: &str| -> *const c_char {
        strings.push(to_cstring(value));
        strings
            .last()
            .map_or(std::ptr::null(), |string| string.as_ptr())
    };
    let title = push(&notification.title);
    let body = push(&notification.body);
    let tag = push(&notification.tag);
    let language = push(&notification.language);
    let icon_url = notification
        .icon_url
        .as_ref()
        .map_or(std::ptr::null(), |url| push(url.as_str()));
    let badge_url = notification
        .badge_url
        .as_ref()
        .map_or(std::ptr::null(), |url| push(url.as_str()));
    let image_url = notification
        .image_url
        .as_ref()
        .map_or(std::ptr::null(), |url| push(url.as_str()));

    let mut actions = Vec::new();
    for action in &notification.actions {
        let name = push(&action.name);
        let title = push(&action.title);
        let icon_url = action
            .icon_url
            .as_ref()
            .map_or(std::ptr::null(), |url| push(url.as_str()));
        actions.push(ServoNotificationAction {
            name,
            title,
            icon_url,
        });
    }
    let action_count = actions.len();
    let actions_ptr = if actions.is_empty() {
        std::ptr::null()
    } else {
        actions.as_ptr()
    };

    NotificationC {
        notification: ServoNotification {
            title,
            body,
            tag,
            language,
            require_interaction: notification.require_interaction,
            has_silent: notification.silent.is_some(),
            silent: notification.silent.unwrap_or(false),
            icon_url,
            badge_url,
            image_url,
            actions: actions_ptr,
            action_count,
        },
        _strings: strings,
        _actions: actions,
    }
}

pub(crate) struct AccessibilityNodeSnapshot {
    pub id: u64,
    pub role: CString,
    pub label: Option<CString>,
    pub bounds: Option<(f64, f64, f64, f64)>,
    pub is_hidden: bool,
}

// cbindgen:opaque
pub struct ServoAccessibilityTreeUpdate {
    pub(crate) tree_id: CString,
    pub(crate) root: Option<u64>,
    pub(crate) focus: u64,
    pub(crate) nodes: Vec<AccessibilityNodeSnapshot>,
}

pub(crate) fn accessibility_tree_update_to_c(
    update: &accesskit::TreeUpdate,
) -> ServoAccessibilityTreeUpdate {
    let nodes = update
        .nodes
        .iter()
        .map(|(id, node)| AccessibilityNodeSnapshot {
            id: id.0,
            role: to_cstring(&format!("{:?}", node.role())),
            label: node.label().map(to_cstring),
            bounds: node
                .bounds()
                .map(|rect| (rect.x0, rect.y0, rect.x1, rect.y1)),
            is_hidden: node.is_hidden(),
        })
        .collect();
    ServoAccessibilityTreeUpdate {
        tree_id: to_cstring(&update.tree_id.0.to_string()),
        root: update.tree.as_ref().map(|tree| tree.root.0),
        focus: update.focus.0,
        nodes,
    }
}

// cbindgen:opaque
pub struct ServoMemoryReportResult {
    pub(crate) inner: MemoryReportResult,
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoMemoryReportKind {
    ExplicitJemallocHeapSize = 0,
    ExplicitSystemHeapSize = 1,
    ExplicitNonHeapSize = 2,
    ExplicitUnknownLocationSize = 3,
    NonExplicitSize = 4,
}

pub(crate) fn memory_report_kind_to_c(
    kind: &servo_api::profile_traits::mem::ReportKind,
) -> ServoMemoryReportKind {
    use servo_api::profile_traits::mem::ReportKind;
    match kind {
        ReportKind::ExplicitJemallocHeapSize => ServoMemoryReportKind::ExplicitJemallocHeapSize,
        ReportKind::ExplicitSystemHeapSize => ServoMemoryReportKind::ExplicitSystemHeapSize,
        ReportKind::ExplicitNonHeapSize => ServoMemoryReportKind::ExplicitNonHeapSize,
        ReportKind::ExplicitUnknownLocationSize => {
            ServoMemoryReportKind::ExplicitUnknownLocationSize
        },
        ReportKind::NonExplicitSize => ServoMemoryReportKind::NonExplicitSize,
    }
}

pub(crate) fn control_kind(control: &EmbedderControl) -> ServoEmbedderControlKind {
    match control {
        EmbedderControl::SelectElement(_) => ServoEmbedderControlKind::SelectElement,
        EmbedderControl::ColorPicker(_) => ServoEmbedderControlKind::ColorPicker,
        EmbedderControl::FilePicker(_) => ServoEmbedderControlKind::FilePicker,
        EmbedderControl::InputMethod(_) => ServoEmbedderControlKind::InputMethod,
        EmbedderControl::SimpleDialog(_) => ServoEmbedderControlKind::SimpleDialog,
        EmbedderControl::ContextMenu(_) => ServoEmbedderControlKind::ContextMenu,
        EmbedderControl::Tooltip(_) => ServoEmbedderControlKind::Tooltip,
    }
}

pub(crate) fn control_id_string(id: EmbedderControlId) -> CString {
    to_cstring(&format!("{id:?}"))
}

pub(crate) fn select_option_count(options: &[SelectElementOptionOrOptgroup]) -> usize {
    options
        .iter()
        .map(|option| match option {
            SelectElementOptionOrOptgroup::Option(_) => 1,
            SelectElementOptionOrOptgroup::Optgroup { options, .. } => options.len(),
        })
        .sum()
}

pub(crate) fn select_option_at(
    options: &[SelectElementOptionOrOptgroup],
    index: usize,
) -> Option<(&str, bool, Option<&str>)> {
    fn visit<'a>(
        options: &'a [SelectElementOptionOrOptgroup],
        mut index: usize,
        group: Option<&'a str>,
    ) -> Option<(&'a str, bool, Option<&'a str>)> {
        for option in options {
            match option {
                SelectElementOptionOrOptgroup::Option(option) => {
                    if index == 0 {
                        return Some((&option.label, option.is_disabled, group));
                    }
                    index -= 1;
                },
                SelectElementOptionOrOptgroup::Optgroup { label, options } => {
                    for option in options {
                        if index == 0 {
                            return Some((&option.label, option.is_disabled, Some(label)));
                        }
                        index -= 1;
                    }
                },
            }
        }
        None
    }
    visit(options, index, None)
}

pub(crate) fn filter_patterns_to_c(patterns: &[FilterPattern]) -> Vec<CString> {
    patterns
        .iter()
        .map(|pattern| to_cstring(&pattern.0))
        .collect()
}

pub(crate) fn format_error(error: &servo_api::ServoError) -> String {
    format!("{error:?}")
}

#[cfg(test)]
mod tests {
    use super::to_cstring_bytes;

    #[test]
    fn byte_strings_preserve_non_utf8_obs_text() {
        let cstring = to_cstring_bytes(&[b'v', 0xff, 0x80]);
        assert_eq!(cstring.as_bytes(), &[b'v', 0xff, 0x80]);
    }

    #[test]
    fn byte_strings_normalize_interior_nul() {
        let cstring = to_cstring_bytes(&[b'a', 0, b'b']);
        assert_eq!(cstring.as_bytes(), b"a b");
    }
}
