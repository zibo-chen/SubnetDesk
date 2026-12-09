use std::{
    collections::BTreeSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
};

use hbb_common::{bail, ResultType};

pub(super) const DESTINATION_CONFLICT: &str = "Transfer destination conflict";
static ACTIVE: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
const DOWNLOAD_KEY_SUFFIX: &str = if cfg!(windows) {
    ".DOWNLOAD"
} else {
    ".download"
};
const DIGEST_KEY_SUFFIX: &str = if cfg!(windows) { ".DIGEST" } else { ".digest" };

/// Keep the output and its resume files exclusive until the receive job is dropped.
#[derive(Debug, Default)]
pub(super) struct ReceiveDestinations(BTreeSet<PathBuf>);

impl ReceiveDestinations {
    pub(super) fn reserve(
        &mut self,
        destinations: impl Iterator<Item = PathBuf>,
    ) -> ResultType<()> {
        let mut paths = BTreeSet::new();
        for destination in destinations {
            let path = destination_key(&destination)?;
            // These files hold the in-progress bytes and the metadata used to resume.
            for candidate in [
                with_suffix(&path, DOWNLOAD_KEY_SUFFIX),
                with_suffix(&path, DIGEST_KEY_SUFFIX),
                path,
            ] {
                if overlaps(&paths, &candidate) {
                    bail!(DESTINATION_CONFLICT);
                }
                paths.insert(candidate);
            }
        }

        let mut active = ACTIVE.lock().unwrap();
        for path in &self.0 {
            active.remove(path);
        }
        if paths.iter().any(|path| overlaps(&active, path)) {
            active.extend(self.0.iter().cloned());
            bail!(DESTINATION_CONFLICT);
        }
        active.extend(paths.iter().cloned());
        self.0 = paths;
        Ok(())
    }
}

impl Drop for ReceiveDestinations {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            let mut active = ACTIVE.lock().unwrap();
            for path in &self.0 {
                active.remove(path);
            }
        }
    }
}

fn overlaps(paths: &BTreeSet<PathBuf>, candidate: &Path) -> bool {
    candidate.ancestors().any(|path| paths.contains(path))
        || paths
            .range(PathBuf::from(candidate)..)
            .next()
            .is_some_and(|path| path.starts_with(candidate))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn destination_key(destination: &Path) -> ResultType<PathBuf> {
    let absolute = if destination.is_absolute() {
        destination.to_path_buf()
    } else {
        std::env::current_dir()?.join(destination)
    };
    // Resolve the containing directory without following the destination itself.
    // Some of the directory tree may only be created when the first block arrives.
    for parent in absolute.ancestors().skip(1) {
        match fs::canonicalize(parent) {
            Ok(resolved) => {
                let path = resolved.join(absolute.strip_prefix(parent)?);
                #[cfg(windows)]
                let path = windows_destination_key(&path)?;
                return Ok(path);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    bail!("Could not resolve the transfer destination directory");
}

#[cfg(windows)]
fn windows_destination_key(path: &Path) -> ResultType<PathBuf> {
    use std::{
        convert::TryFrom,
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
        ptr::null_mut,
    };
    use winapi::um::winnls::LCMapStringEx;

    // Invariant, non-linguistic casing follows Windows file name comparison.
    const LOCALE_NAME_INVARIANT: [u16; 1] = [0];
    const LCMAP_UPPERCASE: u32 = 0x0000_0200;
    let source: Vec<u16> = path.as_os_str().encode_wide().collect();
    let source_len = i32::try_from(source.len())?;
    let map = |dest, capacity| unsafe {
        LCMapStringEx(
            LOCALE_NAME_INVARIANT.as_ptr(),
            LCMAP_UPPERCASE,
            source.as_ptr(),
            source_len,
            dest,
            capacity,
            null_mut(),
            null_mut(),
            0,
        )
    };
    let capacity = map(null_mut(), 0);
    if capacity == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut mapped = vec![0; capacity as usize];
    let length = map(mapped.as_mut_ptr(), capacity);
    if length == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    mapped.truncate(length as usize);
    Ok(OsString::from_wide(&mapped).into())
}
