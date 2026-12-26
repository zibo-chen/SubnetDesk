//! Passive incoming-control checks and user-session authorization.
use hbb_common::ResultType;

#[cfg(target_os = "linux")]
pub(crate) fn maintain_wayland_authorization() {
    use hbb_common::config::{option2bool, Config};
    use scrap::wayland::pipewire;
    use std::time::Duration;

    if !crate::platform::linux::current_is_wayland() {
        return;
    }
    let hosting_enabled = || {
        Config::lan_credentials_configured()
            && !option2bool("stop-service", &Config::get_option("stop-service"))
    };
    let mut recovery = pipewire::ControlSessionRecovery::default();
    while !crate::desktop_runtime::is_stopping() {
        if hosting_enabled() {
            if let Err(err) = recovery.poll() {
                hbb_common::log::warn!("Could not restore the Wayland portal session: {err}");
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

pub(crate) fn ready() -> bool {
    #[cfg(all(target_os = "linux", feature = "drm"))]
    if crate::is_wayland_greeter() {
        return crate::server::drm_capturer::is_available_cached();
    }
    #[cfg(target_os = "macos")]
    return crate::platform::macos::is_can_screen_recording(false)
        && crate::platform::macos::is_process_trusted(false);

    #[cfg(target_os = "windows")]
    return crate::platform::is_root() && crate::is_server();

    #[cfg(target_os = "linux")]
    {
        if !crate::platform::linux::current_is_wayland() {
            return true;
        }
        // The portal request holds this mutex while waiting for the user.
        // Passive polling must not block the listener or the settings screen.
        return match scrap::wayland::pipewire::RDP_SESSION_INFO.try_lock() {
            Ok(session) => session.as_ref().is_some_and(|info| info.can_control()),
            Err(std::sync::TryLockError::WouldBlock) => false,
            Err(std::sync::TryLockError::Poisoned(err)) => {
                hbb_common::log::error!("Cannot check Wayland authorization: {err}");
                false
            }
        };
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    true
}

/// Runs on the bridge worker pool, including blocking platform permission UI.
pub(crate) fn request() -> ResultType<()> {
    #[cfg(target_os = "windows")]
    if !crate::platform::windows::is_self_service_running() {
        hbb_common::bail!("Install SubnetDesk and start its system service to allow remote access.");
    }
    #[cfg(target_os = "macos")]
    {
        if !crate::platform::macos::is_installed() {
            hbb_common::bail!("Move SubnetDesk to Applications before enabling remote access.");
        }
        if !crate::platform::macos::is_installed_daemon(false) {
            crate::platform::macos::install_service();
        }
        crate::platform::macos::is_can_screen_recording(true);
        crate::platform::macos::is_process_trusted(true);
    }
    #[cfg(target_os = "linux")]
    if !crate::is_server() {
        return match crate::ipc::get_config("wayland-request-control")? {
            Some(error) if error.is_empty() => Ok(()),
            Some(error) => Err(hbb_common::anyhow::anyhow!(error)),
            None => Err(hbb_common::anyhow::anyhow!("No permission response from service")),
        };
    }
    #[cfg(target_os = "linux")]
    if crate::platform::linux::current_is_wayland() {
        // The existing portal path requests screen selection and input consent.
        // Keep its live session; a stored restore token alone is not permission.
        scrap::wayland::pipewire::request_control_session()?;
    }
    Ok(())
}
