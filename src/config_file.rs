use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
};

#[cfg(windows)]
pub(crate) fn check_writable_profile(paths: &hbb_common::app_paths::AppPaths) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

    // The profile root can be writable while one of its subdirectories is blocked.
    for directory in [paths.config(), paths.logs(), paths.cache()] {
        let probe = directory.join(format!(".write-check-{}", uuid::Uuid::new_v4()));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
            .open(probe)
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("Cannot write to {}: {err}", directory.display()),
                )
            })?;
    }
    Ok(())
}

pub(crate) fn lock(path: &Path) -> hbb_common::ResultType<File> {
    lock_with_mode(path, false)?.ok_or_else(|| hbb_common::anyhow::anyhow!("Lock is busy"))
}

pub(crate) fn try_lock(path: &Path) -> hbb_common::ResultType<Option<File>> {
    lock_with_mode(path, true)
}

fn lock_with_mode(path: &Path, nonblocking: bool) -> hbb_common::ResultType<Option<File>> {
    let directory = path
        .parent()
        .filter(|_| path.is_absolute())
        .ok_or_else(|| hbb_common::anyhow::anyhow!("Configuration path is unavailable"))?;
    fs::create_dir_all(directory)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    #[cfg(unix)]
    {
        use hbb_common::libc::{flock, LOCK_EX, LOCK_NB};
        use std::os::unix::io::AsRawFd;
        let flags = if nonblocking { LOCK_EX | LOCK_NB } else { LOCK_EX };
        loop {
            if unsafe { flock(file.as_raw_fd(), flags) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if nonblocking && error.kind() == io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::{ERROR_LOCK_VIOLATION, HANDLE},
            Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY},
            System::IO::OVERLAPPED,
        };
        let flags = if nonblocking {
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY
        } else {
            LOCKFILE_EXCLUSIVE_LOCK
        };
        let result = unsafe {
            LockFileEx(
                HANDLE(file.as_raw_handle()),
                flags,
                None,
                1,
                0,
                &mut OVERLAPPED::default(),
            )
        };
        if let Err(error) = result {
            if nonblocking && error.code() == ERROR_LOCK_VIOLATION.to_hresult() {
                return Ok(None);
            }
            return Err(error.into());
        }
    }
    Ok(Some(file))
}

pub(crate) fn read(path: &Path) -> io::Result<Vec<u8>> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};

        // A short-lived exclusive handle must not hide the committed registry.
        retry_file_operation(&[ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION], || {
            fs::read(path)
        })
    }
    #[cfg(not(windows))]
    fs::read(path)
}

pub(crate) fn replace(path: &Path, data: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("tmp");
    let mut file = File::create(&temporary)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);

    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};

        // A reader that opened the previous file without delete sharing can
        // briefly block the atomic replacement. Keep the staged file intact.
        retry_file_operation(&[ERROR_SHARING_VIOLATION, ERROR_ACCESS_DENIED], || {
            fs::rename(&temporary, path)
        })
    }
    #[cfg(not(windows))]
    fs::rename(temporary, path)
}

#[cfg(windows)]
fn retry_file_operation<T>(
    retryable: &[windows::Win32::Foundation::WIN32_ERROR],
    mut operation: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    for _ in 0..10 {
        let result = operation();
        let should_retry = result
            .as_ref()
            .err()
            .and_then(io::Error::raw_os_error)
            .is_some_and(|code| retryable.iter().any(|error| error.0 as i32 == code));
        if !should_retry {
            return result;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    operation()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{os::windows::fs::OpenOptionsExt, thread, time::Duration};
    use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

    #[test]
    fn replace_waits_for_a_reader_to_release_the_previous_file() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let path = dir.join("settings.json");
        fs::write(&path, b"old").unwrap();
        let reader = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(&path)
            .unwrap();
        let result = thread::scope(|scope| {
            scope.spawn(move || {
                thread::sleep(Duration::from_millis(100));
                drop(reader);
            });
            replace(&path, b"updated")
        });
        let contents = fs::read(&path);
        fs::remove_dir_all(dir).unwrap();
        result.unwrap();
        assert_eq!(contents.unwrap(), b"updated");
    }
}
