#[cfg(any(target_os = "windows", target_os = "macos"))]
use crate::client::translate;
#[cfg(not(debug_assertions))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::platform::breakdown_callback;
use base::config::keys;
#[cfg(not(debug_assertions))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use base::platform::register_breakdown_handler;
use hbb_common::{config, log};
#[cfg(windows)]
use tauri_winrt_notification::{Duration, Sound, Toast};

#[macro_export]
macro_rules! my_println{
    ($($arg:tt)*) => {
        #[cfg(not(windows))]
        println!("{}", format_args!($($arg)*));
        #[cfg(windows)]
        crate::platform::message_box(
            &format!("{}", format_args!($($arg)*))
        );
    };
}

#[cfg(all(target_os = "linux", feature = "drm", feature = "flutter"))]
const GREETER_HOST_COMMAND: &str = "--wayland-greeter-host";
#[cfg(all(target_os = "linux", feature = "drm", feature = "flutter"))]
const CONFIGURE_GREETER_COMMAND: &str = "--configure-wayland-greeter";

/// shared by flutter and sciter main function
///
/// [Note]
/// If it returns [`None`], then the process will terminate, and flutter gui will not be started.
/// If it returns [`Some`], then the process will continue, and flutter gui will be started.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn core_main() -> Option<Vec<String>> {
    #[cfg(all(target_os = "linux", feature = "drm", feature = "flutter"))]
    {
        let mut args = std::env::args().skip(1);
        if let Some(command @ (GREETER_HOST_COMMAND | CONFIGURE_GREETER_COMMAND)) =
            args.next().as_deref()
        {
            // Initialization exports the effective directory, even for the default user profile.
            let explicit_profile = std::env::var_os("SUBNETDESK_DATA_DIR")
                .is_some_and(|directory| !directory.is_empty())
                || (command == GREETER_HOST_COMMAND
                    && args.any(|arg| arg == "--data-dir" || arg.starts_with("--data-dir=")));
            if !explicit_profile {
                eprintln!("SubnetDesk {command} failed: set SUBNETDESK_DATA_DIR to the dedicated greeter profile");
                std::process::exit(1);
            }
        }
    }
    let paths = initialize_app_paths();
    #[cfg(windows)]
    let paths = paths.and_then(crate::config_file::check_writable_profile);
    if let Err(err) = paths {
        eprintln!("Cannot open SubnetDesk data directory: {err}");
        #[cfg(windows)]
        {
            if is_windows_interactive_startup(std::env::args().skip(1)) {
                crate::platform::windows::show_data_directory_error(&err);
            }
            std::process::exit(1);
        }
        #[cfg(not(windows))]
        return None;
    }
    #[cfg(all(target_os = "linux", feature = "drm"))]
    {
        const DRM_SERVICE_COMMAND: &str = "--wayland-drm-service";
        if std::env::args().nth(1).as_deref() == Some(DRM_SERVICE_COMMAND) {
            hbb_common::init_log(false, "wayland-drm-service");
            if let Err(err) = crate::platform::linux::run_wayland_drm_service() {
                eprintln!("SubnetDesk {DRM_SERVICE_COMMAND} failed: {err:#}");
                std::process::exit(1);
            }
            return None;
        }
    }
    #[cfg(all(target_os = "linux", feature = "drm", feature = "flutter"))]
    {
        let mut args = std::env::args().skip(1);
        let result = match args.next().as_deref() {
            Some(GREETER_HOST_COMMAND) => {
                hbb_common::init_log(false, "wayland-greeter-host");
                Some((
                    GREETER_HOST_COMMAND,
                    crate::platform::linux::run_wayland_greeter_host(),
                ))
            }
            Some(CONFIGURE_GREETER_COMMAND) => Some((
                CONFIGURE_GREETER_COMMAND,
                match (args.next(), args.next()) {
                    (Some(username), None) => {
                        crate::platform::linux::configure_wayland_greeter(&username)
                    }
                    _ => Err(hbb_common::anyhow::anyhow!("Expected one LAN username").into()),
                },
            )),
            _ => None,
        };
        if let Some((command, result)) = result {
            if let Err(err) = result {
                eprintln!("SubnetDesk {command} failed: {err:#}");
                std::process::exit(1);
            }
            return None;
        }
    }
    if !crate::common::global_init() {
        return None;
    }
    crate::load_custom_client();
    #[cfg(windows)]
    if !crate::platform::windows::bootstrap() {
        // return None to terminate the process
        return None;
    }
    let mut args = Vec::new();
    let mut flutter_args = Vec::new();
    let mut i = 0;
    let mut _is_elevate = false;
    let mut _is_run_as_system = false;
    let mut _is_quick_support = false;
    let mut _is_flutter_invoke_new_connection = false;
    let mut background = false;
    #[cfg(all(target_os = "linux", feature = "flutter"))]
    let mut software_rendering = false;
    let mut skip_data_dir_value = false;
    for arg in std::env::args() {
        if i > 0 {
            if skip_data_dir_value {
                skip_data_dir_value = false;
                i += 1;
                continue;
            }
            if arg == "--data-dir" {
                skip_data_dir_value = true;
                i += 1;
                continue;
            }
            if arg.starts_with("--data-dir=") || arg == "--portable" {
                i += 1;
                continue;
            }
            if matches!(arg.as_str(), "--background" | "--tray") {
                background = true;
                i += 1;
                continue;
            }
            #[cfg(all(target_os = "linux", feature = "flutter"))]
            if arg == "--software-rendering" {
                software_rendering = true;
                i += 1;
                continue;
            }
            #[cfg(feature = "flutter")]
            if [
                "--connect",
                "--play",
                "--file-transfer",
                "--view-camera",
                "--port-forward",
                "--terminal",
                "--rdp",
            ]
            .contains(&arg.as_str())
            {
                _is_flutter_invoke_new_connection = true;
            }
            if arg == "--elevate" {
                _is_elevate = true;
            } else if arg == "--run-as-system" {
                _is_run_as_system = true;
            } else if arg == "--quick_support" {
                _is_quick_support = true;
            } else if arg == "--no-server" {
                // UI processes never start an incoming listener.
            } else {
                args.push(arg);
            }
        }
        i += 1;
    }
    if background {
        flutter_args.push("--background".to_owned());
    }
    #[cfg(not(debug_assertions))]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    register_breakdown_handler(breakdown_callback);
    #[cfg(all(target_os = "linux", feature = "flutter"))]
    if software_rendering
        || config::Config::get_bool_option(keys::OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER)
    {
        std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
    }
    #[cfg(windows)]
    if args.contains(&"--connect".to_string()) || args.contains(&"--view-camera".to_string()) {
        base::platform::windows::start_cpu_performance_monitor();
    }
    #[cfg(feature = "flutter")]
    if _is_flutter_invoke_new_connection {
        return core_main_invoke_new_connection(std::env::args());
    }
    #[cfg(windows)]
    let click_setup = false;
    if args.contains(&"--noinstall".to_string()) {
        args.clear();
    }
    // The portable wrapper injects `--install` when its name ends with `install.exe`,
    // including `no-install.exe`. Drop the argument instead of exiting so disabled
    // clients can continue running as portable applications.
    if config::is_disable_installation() {
        args.retain(|arg| arg != "--install");
        flutter_args.retain(|arg| arg != "--install");
    }
    if args.len() > 0 {
        if args[0] == "--version" {
            println!("{}", crate::VERSION);
            return None;
        } else if args[0] == "--build-date" {
            println!("{}", crate::BUILD_DATE);
            return None;
        }
    }
    let mut log_name = "".to_owned();
    // Keep portable-service logs under a stable directory name.
    let has_portable_service_shmem_arg = args
        .iter()
        .any(|arg| arg.starts_with("--portable-service-shmem-name="));
    if has_portable_service_shmem_arg {
        log_name = "portable-service".to_owned();
    } else if args.len() > 0 && args[0].starts_with("--") {
        let name = args[0].replace("--", "");
        if !name.is_empty() {
            log_name = name;
        }
    }
    hbb_common::init_log(false, &log_name);

    // linux uni (url) go here.
    #[cfg(all(target_os = "linux", feature = "flutter"))]
    if args.len() > 0 && args[0].starts_with(&crate::get_uri_prefix()) {
        return try_send_by_dbus(args[0].clone());
    }

    #[cfg(windows)]
    if _is_elevate || _is_run_as_system {
        crate::platform::elevate_or_run_as_system(click_setup, _is_elevate, _is_run_as_system);
        return None;
    }
    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    init_plugins(&args);
    if args.is_empty() || crate::common::is_empty_uni_link(&args[0]) {
        #[cfg(target_os = "macos")]
        {
            crate::platform::macos::try_remove_temp_update_dir(None);
        }

        #[cfg(windows)]
        hbb_common::config::PeerConfig::preload_peers();
        match crate::desktop_runtime::claim_ui() {
            Ok(true) => {},
            Ok(false) => {
                #[cfg(windows)]
                {
                    flutter_args.push("--existing-instance".to_owned());
                    return Some(flutter_args);
                }
                #[cfg(not(windows))]
                {
                    if !background {
                        if let Err(err) = crate::ipc::send_url_scheme(String::new()) {
                            log::debug!("Existing application is still starting: {err}");
                        }
                    }
                    return None;
                }
            },
            Err(err) => { log::error!("Cannot start desktop runtime: {err:#}"); return None; },
        }
        crate::ui_interface::start_option_status_sync();
    } else {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        // Root CLI management commands must talk to the user `--server` main IPC;
        // `connect()` still limits this routing to empty-postfix main IPC only.
        let _user_main_ipc_scope = if crate::platform::is_installed()
            && is_root()
            && is_user_main_ipc_scope_cli_command(&args)
        {
            Some(crate::ipc::UserMainIpcScope::new())
        } else {
            None
        };

        #[cfg(windows)]
        {
            use crate::platform;
            if args[0] == "--uninstall" {
                if let Err(err) = platform::uninstall_me(true) {
                    log::error!("Failed to uninstall: {}", err);
                }
                return None;
            } else if args[0] == "--update" {
                if config::is_disable_installation() {
                    return None;
                }

                let text = match crate::platform::prepare_custom_client_update() {
                    Err(e) => {
                        log::error!("Error preparing custom client update: {}", e);
                        "Update failed!".to_string()
                    }
                    Ok(false) => "Update failed!".to_string(),
                    Ok(true) => match platform::update_me(false) {
                        Ok(_) => "Updated successfully!".to_string(),
                        Err(err) => {
                            log::error!("Failed with error: {err}");
                            "Update failed!".to_string()
                        }
                    },
                };
                Toast::new(Toast::POWERSHELL_APP_ID)
                    .title(&config::APP_NAME.read().unwrap())
                    .text1(&translate(text))
                    .sound(Some(Sound::Default))
                    .duration(Duration::Short)
                    .show()
                    .ok();
                return None;
            } else if args[0] == "--after-install" {
                if let Err(err) = platform::run_after_install() {
                    log::error!("Failed to after-install: {}", err);
                }
                return None;
            } else if args[0] == "--before-uninstall" {
                if let Err(err) = platform::run_before_uninstall() {
                    log::error!("Failed to before-uninstall: {}", err);
                }
                return None;
            } else if args[0] == "--silent-install" {
                if config::is_disable_installation() {
                    return None;
                }
                let debug = parse_silent_install_debug(&args);
                let options = platform::get_silent_install_options();
                let res = platform::install_me(options, "".to_owned(), true, debug);
                let text = match res {
                    Ok(_) => translate("Installation Successful!".to_string()),
                    Err(err) => {
                        println!("Failed with error: {err}");
                        translate("Installation failed!".to_string())
                    }
                };
                Toast::new(Toast::POWERSHELL_APP_ID)
                    .title(&config::APP_NAME.read().unwrap())
                    .text1(&text)
                    .sound(Some(Sound::Default))
                    .duration(Duration::Short)
                    .show()
                    .ok();
                return None;
            } else if args[0] == "--uninstall-cert" {
                #[cfg(windows)]
                hbb_common::allow_err!(crate::platform::windows::uninstall_cert());
                return None;
            } else if args[0] == "--install-idd" {
                #[cfg(windows)]
                if crate::virtual_display_manager::is_virtual_display_supported() {
                    hbb_common::allow_err!(
                        crate::virtual_display_manager::rustdesk_idd::install_update_driver()
                    );
                }
                return None;
            } else if args[0] == "--portable-service" {
                crate::platform::elevate_or_run_as_system(
                    click_setup,
                    _is_elevate,
                    _is_run_as_system,
                );
                return None;
            } else if args[0] == "--uninstall-amyuni-idd" {
                #[cfg(windows)]
                hbb_common::allow_err!(
                    crate::virtual_display_manager::amyuni_idd::uninstall_driver()
                );
                return None;
            } else if args[0] == "--uninstall-remote-printer" {
                #[cfg(windows)]
                legacy_printer_cleanup::uninstall_printer(&crate::get_app_name());
                log::info!("Legacy remote printer cleanup completed");
                return None;
            }
        }
        #[cfg(target_os = "macos")]
        {
            use crate::platform;
            if args[0] == "--update" {
                if args.len() > 1 && args[1].ends_with(".dmg") {
                    // Version check is unnecessary unless downgrading to an older version
                    // that lacks "update dmg" support. This is a special case since we cannot
                    // detect the version before extracting the DMG, so we skip the check.
                    let dmg_path = &args[1];
                    println!("Updating from DMG: {}", dmg_path);
                    match platform::update_from_dmg(dmg_path) {
                        Ok(_) => {
                            println!("Update process from DMG started successfully.");
                            // The new process will handle the rest. We can exit.
                        }
                        Err(err) => {
                            eprintln!("Failed to start update from DMG: {}", err);
                        }
                    }
                } else {
                    println!("Starting update process...");
                    log::info!("Starting update process...");
                    let _text = match platform::update_me() {
                        Ok(_) => {
                            println!("{}", translate("Updated successfully!".to_string()));
                            log::info!("Updated successfully!");
                        }
                        Err(err) => {
                            eprintln!("Update failed with error: {}", err);
                            log::error!("Update failed with error: {err}");
                        }
                    };
                }
                return None;
            }
        }
        if args[0] == "--remove" {
            if args.len() == 2 {
                // sleep a while so that process of removed exe exit
                std::thread::sleep(std::time::Duration::from_secs(1));
                std::fs::remove_file(&args[1]).ok();
                return None;
            }
        } else if args[0] == "--install-service" {
            #[cfg(windows)]
            let installed = crate::platform::windows::installed_runtime();
            #[cfg(not(windows))]
            let installed = crate::platform::is_installed();
            if installed {
                crate::platform::install_service();
            } else {
                log::error!("Install SubnetDesk before registering its system service");
            }
            return None;
        } else if args[0] == "--uninstall-service" {
            crate::platform::uninstall_service(false, true);
            return None;
        } else if args[0] == "--service" {
            #[cfg(target_os = "linux")]
            // A per-session worker must resolve the active user's own profile.
            std::env::remove_var("SUBNETDESK_DATA_DIR");
            crate::start_os_service();
            return None;
        } else if args[0] == "--server" {
            #[cfg(windows)]
            {
                if !crate::platform::is_root() {
                    log::error!("The Windows host must be launched by the SubnetDesk service");
                    return None;
                }
                crate::privacy_mode::restore_reg_connectivity(true, false);
            }
            #[cfg(target_os = "linux")]
            {
                scrap::wayland::pipewire::use_remote_desktop_portal();
                if let Err(err) = std::thread::Builder::new()
                    .name("wayland-portal-restore".into())
                    .spawn(crate::host_permissions::maintain_wayland_authorization)
                {
                    log::warn!("Could not start Wayland authorization restoration: {err}");
                }
            }
            #[cfg(not(target_os = "macos"))]
            crate::start_server(true, false);
            #[cfg(target_os = "macos")]
            {
                use tao::event_loop::{ControlFlow, EventLoopBuilder};
                use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
                // Input dispatch requires the main run loop, even for a hidden LaunchAgent.
                let mut events = EventLoopBuilder::new().build();
                events.set_activation_policy(ActivationPolicy::Accessory);
                std::thread::spawn(|| {
                    crate::start_server(true, false);
                    std::process::exit(0);
                });
                events.run(|_, _, control| *control = ControlFlow::Wait);
            }
            #[cfg(not(target_os = "macos"))]
            return None;
        } else if args[0] == "--import-config" || args[0] == "--import-config-force" {
            if args.len() == 2 {
                let filepath;
                let path = std::path::Path::new(&args[1]);
                if !path.is_absolute() {
                    let mut cur = std::env::current_dir().unwrap();
                    cur.push(path);
                    filepath = cur.to_str().unwrap().to_string();
                } else {
                    filepath = path.to_str().unwrap().to_string();
                }
                import_config(&filepath, args[0] == "--import-config-force");
            }
            return None;
        } else if args[0] == "--set-unlock-pin" {
            if config::Config::is_disable_unlock_pin() {
                println!("Unlock PIN is disabled!");
                return None;
            }
            #[cfg(feature = "flutter")]
            if args.len() == 2 {
                if crate::platform::is_installed() && is_root() {
                    if let Err(err) = crate::ipc::set_unlock_pin(args[1].to_owned(), false) {
                        println!("{err}");
                    } else {
                        println!("Done!");
                    }
                } else {
                    println!("Installation and administrative privileges required!");
                }
            }
            return None;
        } else if args[0] == "--option" {
            if is_cli_setting_change_disabled() {
                println!("Settings are disabled!");
                return None;
            }
            if crate::platform::is_installed() && is_root() {
                if args.len() == 2 {
                    let options = crate::ipc::get_options();
                    println!("{}", options.get(&args[1]).unwrap_or(&"".to_owned()));
                } else if args.len() == 3 {
                    crate::ipc::set_option(&args[1], &args[2]);
                }
            } else {
                println!("Installation and administrative privileges required!");
            }
            return None;
        } else if args[0] == "--check-hwcodec-config" {
            #[cfg(feature = "hwcodec")]
            crate::ipc::hwcodec_process();
            return None;
        } else if args[0] == "--terminal-helper" {
            // Terminal helper process - runs as user to create ConPTY
            // This is needed because ConPTY has compatibility issues with CreateProcessAsUserW
            #[cfg(target_os = "windows")]
            {
                let helper_args: Vec<String> = args[1..].to_vec();
                if let Err(e) = crate::server::terminal_helper::run_terminal_helper(&helper_args) {
                    log::error!("Terminal helper failed: {}", e);
                }
            }
            return None;
        } else if args[0] == "--cm" {
            // call connection manager to establish connections
            // meanwhile, return true to call flutter window to show control panel
            crate::ui_interface::start_option_status_sync();
        } else if args[0] == "--cm-no-ui" {
            #[cfg(feature = "flutter")]
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                crate::ui_interface::start_option_status_sync();
                crate::flutter::connection_manager::start_cm_no_ui();
            }
            return None;
        } else if args[0] == "--whiteboard" {
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                crate::whiteboard::run();
            }
            return None;
        } else if args[0] == "-gtk-sudo" {
            // rustdesk service kill `rustdesk --` processes
            #[cfg(target_os = "linux")]
            if args.len() > 2 {
                crate::platform::gtk_sudo::exec();
            }
            return None;
        } else {
            #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            if args[0] == "--plugin-install" {
                if args.len() == 2 {
                    crate::plugin::change_uninstall_plugin(&args[1], false);
                } else if args.len() == 3 {
                    crate::plugin::install_plugin_with_url(&args[1], &args[2]);
                }
                return None;
            } else if args[0] == "--plugin-uninstall" {
                if args.len() == 2 {
                    crate::plugin::change_uninstall_plugin(&args[1], true);
                }
                return None;
            }
        }
    }
    //_async_logger_holder.map(|x| x.flush());
    #[cfg(feature = "flutter")]
    return Some(flutter_args);
    #[cfg(not(feature = "flutter"))]
    return Some(args);
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn initialize_app_paths() -> std::io::Result<&'static hbb_common::app_paths::AppPaths> {
    validate_data_dir_args(std::env::args().skip(1))?;
    #[cfg(windows)]
    {
        use std::{env, path::PathBuf};

        if crate::platform::windows::installed_runtime() {
            // Keep the UI and LocalSystem profiles private to their respective accounts.
            // Do not trust a portable launcher's inherited directory in an installed copy.
            env::remove_var("SUBNETDESK_PORTABLE_ROOT");
            let profile = hbb_common::directories_next::BaseDirs::new()
                .ok_or_else(|| std::io::Error::other("Missing local application data directory"))?
                .data_local_dir()
                .join("SubnetDesk");
            env::set_var("SUBNETDESK_DATA_DIR", profile);
            return hbb_common::app_paths::initialize(&crate::get_app_name(), "com.zibochen");
        }
        let executable = env::current_exe()?;
        let directory = executable
            .parent()
            .ok_or_else(|| std::io::Error::other("Executable has no parent directory"))?;
        let root = directory
            .parent()
            .filter(|_| {
                directory
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case("app"))
            })
            .unwrap_or(directory);
        match (
            env::var_os("SUBNETDESK_PORTABLE_ROOT").map(PathBuf::from),
            env::var_os("SUBNETDESK_DATA_DIR"),
        ) {
            (None, _) => env::set_var("SUBNETDESK_PORTABLE_ROOT", root),
            (Some(previous), Some(_)) => {
                let same_root = previous == root
                    || matches!(
                        (previous.canonicalize(), root.canonicalize()),
                        (Ok(previous), Ok(root)) if previous == root
                    );
                if !same_root {
                    // An already initialized copy exports both variables for its helpers.
                    env::remove_var("SUBNETDESK_DATA_DIR");
                    env::set_var("SUBNETDESK_PORTABLE_ROOT", root);
                }
            }
            (Some(_), None) => {}
        }
        let paths = hbb_common::app_paths::initialize(&crate::get_app_name(), "com.zibochen")?;
        // DATA_DIR now carries the effective profile. Helpers still belong to this package.
        env::set_var("SUBNETDESK_PORTABLE_ROOT", root);
        Ok(paths)
    }
    #[cfg(not(windows))]
    hbb_common::app_paths::initialize(&crate::get_app_name(), "com.zibochen")
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn validate_data_dir_args(mut args: impl Iterator<Item = String>) -> std::io::Result<()> {
    while let Some(arg) = args.next() {
        let missing_path = match arg.as_str() {
            "--data-dir" => !args
                .next()
                .is_some_and(|path| !path.is_empty() && !path.starts_with("--")),
            "--data-dir=" => true,
            _ => false,
        };
        if missing_path {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "--data-dir requires a non-empty directory path",
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn is_windows_interactive_startup(args: impl Iterator<Item = String>) -> bool {
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                args.next_if(|path| !path.starts_with("--"));
            }
            "--portable" | "--noinstall" => {}
            arg if arg.starts_with("--data-dir=") || arg.starts_with("subnetdesk://") => {}
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod data_dir_tests {
    use super::validate_data_dir_args;

    #[test]
    fn data_dir_requires_a_path_before_creating_a_profile() {
        for args in [
            &["--data-dir="][..],
            &["--data-dir"],
            &["--data-dir", ""],
            &["--data-dir", "--background"],
        ] {
            let error =
                validate_data_dir_args(args.iter().map(|arg| (*arg).to_owned())).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        }
        for args in [
            &["--background"][..],
            &["--data-dir", r"D:\SubnetDesk 数据 & 配置"],
            &["--data-dir=--literal"],
            &["--data-dir", "."],
        ] {
            validate_data_dir_args(args.iter().map(|arg| (*arg).to_owned())).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_data_dir_value_does_not_hide_the_background_flag() {
        assert!(!super::is_windows_interactive_startup(
            ["--data-dir", "--background"]
                .into_iter()
                .map(str::to_owned)
        ));
    }
}

#[inline]
#[cfg(all(feature = "flutter", feature = "plugin_framework"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn init_plugins(args: &Vec<String>) {
    if args.is_empty() || "--server" == (&args[0] as &str) {
        #[cfg(debug_assertions)]
        let load_plugins = true;
        #[cfg(not(debug_assertions))]
        let load_plugins = crate::platform::is_installed();
        if load_plugins {
            crate::plugin::init();
        }
    } else if "--service" == (&args[0] as &str) {
        hbb_common::allow_err!(crate::plugin::remove_uninstalled());
    }
}

fn import_config(path: &str, force: bool) {
    use hbb_common::{config::*, get_exe_time, get_modified_time};
    let path2 = path.replace(".toml", "2.toml");
    let path2 = std::path::Path::new(&path2);
    let path = std::path::Path::new(path);
    log::info!("import config from {:?} and {:?}", path, path2);
    let config: Config = load_path(path.into());
    if config.is_empty() {
        log::info!("Empty source config, skipped");
        return;
    }
    if force
        || (get_modified_time(&path) > get_modified_time(&Config::file())
            && get_modified_time(&path) < get_exe_time())
    {
        if store_path(Config::file(), config).is_err() {
            log::info!("config written");
        }
    }
    let config2: Config2 = load_path(path2.into());
    if force || get_modified_time(&path2) > get_modified_time(&Config2::file()) {
        if store_path(Config2::file(), config2).is_err() {
            log::info!("config2 written");
        }
    }
}

/// invoke a new connection
///
/// [Note]
/// this is for invoke new connection from dbus.
/// If it returns [`None`], then the process will terminate, and flutter gui will not be started.
/// If it returns [`Some`], then the process will continue, and flutter gui will be started.
#[cfg(feature = "flutter")]
fn core_main_invoke_new_connection(mut args: std::env::Args) -> Option<Vec<String>> {
    let mut authority = None;
    let mut id = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--connect" | "--play" | "--file-transfer" | "--view-camera" | "--port-forward"
            | "--terminal" | "--rdp" => {
                authority = Some((&arg.to_string()[2..]).to_owned());
                id = args.next();
            }
            _ => {}
        }
    }
    let mut uni_links = Default::default();
    if let Some(authority) = authority {
        if let Some(mut id) = id {
            let app_name = crate::get_app_name();
            let ext = format!(".{}", app_name.to_lowercase());
            if id.ends_with(&ext) {
                id = id.replace(&ext, "");
            }
            uni_links = format!("{}{}/{}", crate::get_uri_prefix(), authority, id);
        }
    }
    if uni_links.is_empty() {
        return None;
    }

    #[cfg(target_os = "linux")]
    return try_send_by_dbus(uni_links);

    #[cfg(windows)]
    {
        use winapi::um::winuser::WM_USER;
        let res = crate::platform::send_message_to_hnwd(
            &crate::platform::FLUTTER_RUNNER_WIN32_WINDOW_CLASS,
            &crate::get_app_name(),
            (WM_USER + 2) as _, // referred from unilinks desktop pub
            uni_links.as_str(),
            false,
        );
        return if res { None } else { Some(Vec::new()) };
    }
    #[cfg(target_os = "macos")]
    {
        return if let Err(_) = crate::ipc::send_url_scheme(uni_links) {
            Some(Vec::new())
        } else {
            None
        };
    }
}

#[cfg(all(target_os = "linux", feature = "flutter"))]
fn try_send_by_dbus(uni_links: String) -> Option<Vec<String>> {
    use crate::dbus::invoke_new_connection;

    match invoke_new_connection(uni_links) {
        Ok(()) => {
            return None;
        }
        Err(err) => {
            log::error!("{}", err.as_ref());
            // return Some to invoke this url by self
            return Some(Vec::new());
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn is_root() -> bool {
    #[cfg(windows)]
    {
        return crate::platform::is_elevated(None).unwrap_or_default()
            || crate::platform::is_root();
    }
    #[allow(unreachable_code)]
    crate::platform::is_root()
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn is_user_main_ipc_scope_cli_command(args: &[String]) -> bool {
    matches!(
        args.first().map(String::as_str),
        Some("--set-unlock-pin") | Some("--option")
    )
}

#[inline]
fn is_cli_setting_change_disabled() -> bool {
    let option = keys::OPTION_ALLOW_COMMAND_LINE_SETTINGS_WHEN_SETTINGS_DISABLED;
    let allow_command_line_settings =
        config::option2bool(option, &crate::get_builtin_option(option));
    config::is_disable_settings() && !allow_command_line_settings
}

#[cfg(windows)]
fn parse_silent_install_debug(args: &[String]) -> bool {
    args.iter().skip(1).any(|arg| arg == "debug")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn user_main_ipc_scope_cli_command_matches_management_commands_only() {
        for command in [
            "--set-unlock-pin",
            "--option",
        ] {
            assert!(is_user_main_ipc_scope_cli_command(&args(&[command])));
        }

        for command in [
            "--service",
            "--server",
            "--tray",
            "--cm",
            "--check-hwcodec-config",
            "--connect",
            "--password",
            "--get-id",
            "--set-id",
            "--config",
            "--assign",
            "--deploy",
        ] {
            assert!(!is_user_main_ipc_scope_cli_command(&args(&[command])));
        }
    }
}

/// Check if the executable is a Quick Support version.
/// Note: This function must be kept in sync with `libs/portable/src/main.rs`.
#[cfg(windows)]
#[inline]
fn is_quick_support_exe(exe: &str) -> bool {
    let exe = exe.to_lowercase();
    exe.contains("-qs-") || exe.contains("-qs.exe") || exe.contains("_qs.exe")
}
