#[cfg(target_os = "macos")]
use librustdesk::*;

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    if let Err(err) = hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen") {
        eprintln!("Cannot initialize SubnetDesk service profile: {err}");
        std::process::exit(1);
    }
    crate::common::load_custom_client();
    hbb_common::init_log(false, "service");
    crate::start_os_service();
}
