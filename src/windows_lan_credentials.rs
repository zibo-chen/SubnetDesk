use hbb_common::{anyhow::Context, ResultType};
use sha2::{Digest, Sha256};
use std::{fs, io, path::PathBuf, ptr};
use winapi::um::{
    dpapi::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN},
    winbase::LocalFree,
    wincrypt::DATA_BLOB,
};
use zeroize::{Zeroize, Zeroizing};

fn credential_file(service: &str, account: &str) -> ResultType<(PathBuf, [u8; 32])> {
    let profile = hbb_common::app_paths::get().context("Desktop data directory is unavailable")?;
    let identifier = Sha256::digest(format!("{service}\0{account}")).into();
    let path = profile
        .config()
        .join("lan-credentials")
        .join(format!("{}.dat", hex::encode(identifier)));
    Ok((path, identifier))
}

fn transform(input: &[u8], identifier: &[u8], protect: bool) -> ResultType<Zeroizing<Vec<u8>>> {
    // DPAPI takes mutable pointers for these input-only buffers.
    let mut input = DATA_BLOB {
        cbData: input.len().try_into()?,
        pbData: input.as_ptr().cast_mut(),
    };
    let mut entropy = DATA_BLOB {
        cbData: identifier.len().try_into()?,
        pbData: identifier.as_ptr().cast_mut(),
    };
    let mut output = DATA_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    let result = unsafe {
        if protect {
            CryptProtectData(
                &mut input,
                ptr::null(),
                &mut entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &mut input,
                ptr::null_mut(),
                &mut entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if result == 0 {
        return Err(io::Error::last_os_error())
            .context("Windows could not protect or read the LAN password");
    }
    if output.pbData.is_null() {
        return Err(
            io::Error::new(io::ErrorKind::InvalidData, "Empty protected LAN password").into(),
        );
    }
    let bytes = unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
    let result = Zeroizing::new(bytes.to_vec());
    bytes.zeroize();
    unsafe {
        LocalFree(output.pbData.cast());
    }
    Ok(result)
}

pub(crate) fn store(service: &str, account: &str, password: &str) -> ResultType<()> {
    let (path, identifier) = credential_file(service, account)?;
    let protected = transform(password.as_bytes(), &identifier, true)?;
    let _lock = crate::config_file::lock(&path.with_extension("lock"))?;
    crate::config_file::replace(&path, &protected)?;
    Ok(())
}

pub(crate) fn load(service: &str, account: &str) -> ResultType<Option<Zeroizing<Vec<u8>>>> {
    let (path, identifier) = credential_file(service, account)?;
    match fs::read(path) {
        Ok(protected) => transform(&protected, &identifier, false).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Existing profiles can still read passwords saved by older versions.
            match keyring::Entry::new(service, account)?.get_password() {
                Ok(password) => Ok(Some(Zeroizing::new(password.into_bytes()))),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(error) => Err(error.into()),
            }
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn delete(service: &str, account: &str) -> ResultType<()> {
    let (path, _) = credential_file(service, account)?;
    let _lock = crate::config_file::lock(&path.with_extension("lock"))?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match keyring::Entry::new(service, account)?.delete_password() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(error) => Err(error.into()),
            }
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_protects_lan_passwords_for_the_requested_credential() {
        let password = "portable 测试 password".as_bytes();
        let identifier = [0x1a; 32];
        let protected = transform(password, &identifier, true).unwrap();
        assert_ne!(&protected[..], password);
        assert_eq!(
            &transform(&protected, &identifier, false).unwrap()[..],
            password,
        );
        assert!(transform(&protected, &[0x2b; 32], false).is_err());
    }
}
