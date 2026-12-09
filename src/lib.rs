mod keyboard;
/// cbindgen:ignore
pub mod platform;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use platform::{
    clip_cursor, get_cursor, get_cursor_data, get_cursor_pos, get_focused_display, set_cursor_pos,
    start_os_service,
};
#[cfg(not(any(target_os = "ios")))]
/// cbindgen:ignore
mod server;
#[cfg(not(any(target_os = "ios")))]
pub use self::server::*;
mod client;
#[cfg(target_os = "android")]
mod android_credentials;
#[cfg(windows)]
mod windows_lan_credentials;
/// cbindgen:ignore
pub mod common;
mod config_file;
#[cfg(not(any(target_os = "ios")))]
pub mod ipc;
#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
mod diagnostics;
mod device_type;
mod lan;
mod lan_devices;
mod lan_identity;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod lan_mdns;
mod lan_protocol;
mod lan_proxy;
mod lan_ui;
mod host_permissions;
mod lan_server;
#[cfg(all(
    feature = "flutter",
    feature = "software-update",
    not(any(target_os = "android", target_os = "ios"))
))]
mod software_update;
#[cfg(not(any(target_os = "android", target_os = "ios", feature = "flutter")))]
pub mod ui;
mod version;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod web_gateway;
pub use version::*;
#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
mod bridge_generated;
#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
pub mod flutter;
#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
pub mod flutter_ffi;
use common::*;
#[cfg(not(target_os = "ios"))]
mod clipboard;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod core_main;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod desktop_runtime;
#[cfg(all(target_os = "linux", feature = "drm", feature = "flutter"))]
static WAYLAND_GREETER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn is_wayland_greeter() -> bool {
    #[cfg(all(target_os = "linux", feature = "drm", feature = "flutter"))]
    return WAYLAND_GREETER.load(std::sync::atomic::Ordering::Acquire);
    #[cfg(not(all(target_os = "linux", feature = "drm", feature = "flutter")))]
    false
}

#[cfg(all(target_os = "linux", feature = "drm", feature = "flutter"))]
pub(crate) fn mark_wayland_greeter() {
    WAYLAND_GREETER.store(true, std::sync::atomic::Ordering::Release);
}

mod lang;
#[cfg(all(windows, feature = "flutter"))]
#[path = "platform/windows_file_drag_out.rs"]
mod windows_file_drag_out;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod port_forward;

#[cfg(all(feature = "flutter", feature = "plugin_framework"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod plugin;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod whiteboard;

mod ui_cm_interface;
mod ui_interface;
mod ui_session_interface;

#[cfg(feature = "plugin_framework")]
mod hbbs_http;

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub mod clipboard_file;

pub mod privacy_mode;

#[cfg(windows)]
pub mod virtual_display_manager;
#[cfg(any(windows, test))]
mod virtual_display_dpi;
