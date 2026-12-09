#![windows_subsystem = "windows"]

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use bin_reader::{unpack_path_exists, BinaryReader};

pub mod bin_reader;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
const APP_METADATA: &[u8] = include_bytes!("../app_metadata.toml");
#[cfg(not(windows))]
const APP_METADATA: &[u8] = &[];
const APP_METADATA_CONFIG: &str = "meta.toml";
const META_LINE_PREFIX_TIMESTAMP: &str = "timestamp = ";
const APP_PREFIX: &str = "app";
const APPNAME_RUNTIME_ENV_KEY: &str = "RUSTDESK_APPNAME";
#[cfg(windows)]
const SET_FOREGROUND_WINDOW_ENV_KEY: &str = "SET_FOREGROUND_WINDOW";

fn default_unpack_dir(data_local_dir: &Path) -> PathBuf {
    data_local_dir.join(APP_PREFIX)
}
fn is_timestamp_matches(dir: &Path, ts: &mut u64) -> bool {
    let Ok(app_metadata) = std::str::from_utf8(APP_METADATA) else {
        return true;
    };
    for line in app_metadata.lines() {
        if line.starts_with(META_LINE_PREFIX_TIMESTAMP) {
            if let Ok(stored_ts) = line.replace(META_LINE_PREFIX_TIMESTAMP, "").parse::<u64>() {
                *ts = stored_ts;
                break;
            }
        }
    }
    if *ts == 0 {
        return true;
    }

    if let Ok(content) = std::fs::read_to_string(dir.join(APP_METADATA_CONFIG)) {
        for line in content.lines() {
            if line.starts_with(META_LINE_PREFIX_TIMESTAMP) {
                if let Ok(stored_ts) = line.replace(META_LINE_PREFIX_TIMESTAMP, "").parse::<u64>() {
                    return *ts == stored_ts;
                }
            }
        }
    }
    false
}

fn write_meta(dir: &Path, ts: u64) {
    let meta_file = dir.join(APP_METADATA_CONFIG);
    if ts != 0 {
        let content = format!("{}{}", META_LINE_PREFIX_TIMESTAMP, ts);
        // Ignore is ok here
        let _ = std::fs::write(meta_file, content);
    }
}

fn report_unpack_error(path: &str, error: std::io::Error) {
    let message = format!("Cannot unpack {path}: {error}");
    eprintln!("{message}");
    #[cfg(windows)]
    native_windows_gui::simple_message("SubnetDesk", &message);
}

fn setup(
    reader: BinaryReader,
    dir: Option<PathBuf>,
    clear: bool,
    _args: &Vec<String>,
    _ui: &mut bool,
) -> Option<PathBuf> {
    let dir = if let Some(dir) = dir {
        dir
    } else {
        match std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) {
            Some(root) => default_unpack_dir(&root),
            None => { eprintln!("Cannot locate the portable application directory"); return None; },
        }
    };

    if let Err(error) =
        unpack_path_exists(&dir).and_then(|_| unpack_path_exists(&dir.join(APP_METADATA_CONFIG)))
    {
        report_unpack_error(&dir.to_string_lossy(), error);
        return None;
    }
    // Reject redirected locations before replacing any files in the runtime.
    let destinations = match reader
        .files
        .iter()
        .map(|file| file.unpack_path(&dir))
        .collect::<std::io::Result<Vec<_>>>()
    {
        Ok(destinations) => destinations,
        Err(error) => {
            report_unpack_error(&dir.to_string_lossy(), error);
            return None;
        }
    };
    let mut ts = 0;
    if clear || !is_timestamp_matches(&dir, &mut ts) {
        #[cfg(windows)]
        if _args.is_empty() {
            *_ui = true;
            ui::setup();
        }
        // Keep userdata and the existing runtime intact until individual files are verified.
    }
    for (file, destination) in reader.files.iter().zip(destinations) {
        if let Err(error) = file.write_to_file(&destination) {
            report_unpack_error(&file.path, error);
            return None;
        }
    }
    write_meta(&dir, ts);
    #[cfg(linux)]
    reader.configure_permission(&dir);
    Some(dir.join(&reader.exe))
}

fn use_null_stdio() -> bool {
    #[cfg(windows)]
    {
        // When running in CMD on Windows 7, using Stdio::inherit() with spawn returns an "invalid handle" error.
        // Since using Stdio::null() didn’t cause any issues, and determining whether the program is launched from CMD or by double-clicking would require calling more APIs during startup, we also use Stdio::null() when launched by double-clicking on Windows 7.
        let is_windows_7 = is_windows_7();
        println!("is windows7: {}", is_windows_7);
        return is_windows_7;
    }
    #[cfg(not(windows))]
    false
}

#[cfg(windows)]
fn is_windows_7() -> bool {
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;

    unsafe {
        let mut version_info = OSVERSIONINFOW::default();
        version_info.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;

        if RtlGetVersion(&mut version_info).is_ok() {
            // Windows 7 is version 6.1
            println!(
                "Windows version: {}.{}",
                version_info.dwMajorVersion, version_info.dwMinorVersion
            );
            return version_info.dwMajorVersion == 6 && version_info.dwMinorVersion == 1;
        }
    }
    false
}

fn execute(path: PathBuf, args: Vec<String>, _ui: bool) {
    println!("executing {}", path.display());
    // setup env
    let exe = std::env::current_exe().unwrap_or_default();
    let exe_name = exe.file_name().unwrap_or_default();
    // run executable
    let mut cmd = Command::new(&path);
    cmd.args(args);
    if let Some(root) = exe.parent() {
        if let Some(previous) = std::env::var_os("SUBNETDESK_PORTABLE_ROOT") {
            let previous = Path::new(&previous);
            let same_root = previous == root
                || matches!(
                    (previous.canonicalize(), root.canonicalize()),
                    (Ok(previous), Ok(root)) if previous == root
                );
            if !same_root {
                // Another portable copy exported this profile for its own subprocesses.
                cmd.env_remove("SUBNETDESK_DATA_DIR");
            }
        }
        cmd.env("SUBNETDESK_PORTABLE_ROOT", root);
    }
    if let Some(app_dir) = path.parent() { cmd.current_dir(app_dir); }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(winapi::um::winbase::CREATE_NO_WINDOW);
        if _ui {
            cmd.env(SET_FOREGROUND_WINDOW_ENV_KEY, "1");
        }
    }

    cmd.env(APPNAME_RUNTIME_ENV_KEY, exe_name);
    if use_null_stdio() {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    } else {
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
    }
    match cmd.spawn() {
        Ok(_child) => {
            #[cfg(windows)]
            if _ui { unsafe {
                winapi::um::winuser::AllowSetForegroundWindow(_child.id() as u32);
            } }
        }
        Err(err) => {
            eprintln!("Cannot start {}: {err}", path.display());
            #[cfg(windows)]
            native_windows_gui::simple_message("SubnetDesk", &format!("Cannot start {}: {err}", path.display()));
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut ui = false;
    let reader = BinaryReader::default();
    if let Some(exe) = setup(reader, None, false, &args, &mut ui) {
        execute(exe, args, ui);
    } else {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::default_unpack_dir;
    use std::path::Path;

    #[test]
    fn portable_runtime_stays_beside_the_launcher() {
        assert_eq!(
            default_unpack_dir(Path::new(r"D:\SubnetDesk")),
            Path::new(r"D:\SubnetDesk").join("app")
        );
    }

    #[cfg(unix)]
    #[test]
    fn redirected_runtime_path_stops_unpacking_before_any_replacement() {
        use super::{setup, BinaryReader};
        use crate::bin_reader::BinaryData;
        use std::{
            fs,
            os::unix::fs::symlink,
            time::{SystemTime, UNIX_EPOCH},
        };

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "subnetdesk-unpack-{}-{timestamp}",
            std::process::id()
        ));
        let app = root.join("app");
        let outside = root.join("outside");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir(&outside).unwrap();
        let executable = app.join("SubnetDesk.exe");
        fs::write(&executable, b"old program").unwrap();
        symlink(&outside, app.join("data")).unwrap();

        let file = |path: &str| BinaryData {
            md5_code: b"",
            raw: b"\x8f\x08\x80subnetdesk fixture\x03",
            path: path.to_owned(),
        };
        let reader = BinaryReader {
            files: vec![file("SubnetDesk.exe"), file("data/resource.bin")],
            exe: "SubnetDesk.exe".to_owned(),
        };
        let result = setup(reader, Some(app), false, &Vec::new(), &mut false);
        let program = fs::read(executable).unwrap();
        let outside_writes = fs::read_dir(&outside).unwrap().count();
        fs::remove_dir_all(root).unwrap();

        assert!(result.is_none());
        assert_eq!(program, b"old program");
        assert_eq!(outside_writes, 0);
    }
}
