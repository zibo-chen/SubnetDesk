use hbb_common::config::{Config, LocalConfig};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

pub(super) fn load(key: &str) -> io::Result<String> {
    match fs::read_to_string(Config::path(format!("{key}.token"))) {
        Ok(token) => Ok(token),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(LocalConfig::get_option(key))
        }
        Err(error) => Err(error),
    }
}

pub(super) fn save(key: &str, token: &str) -> io::Result<()> {
    write_token(&Config::path(format!("{key}.token")), token)
}

fn write_token(path: &Path, token: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|_| path.is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Profile directory unavailable"))?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".portal-token-{}", hbb_common::uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let saved = (|| {
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if saved.is_err() {
        let _ = fs::remove_file(temp);
    }
    saved
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn rotating_or_clearing_a_token_replaces_the_previous_private_file() {
        let root = std::env::temp_dir().join(hbb_common::uuid::Uuid::new_v4().to_string());
        let path = root.join("wayland-control-restore-token.token");
        write_token(&path, "first").unwrap();
        write_token(&path, "rotated").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "rotated");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        write_token(&path, "").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "");
        fs::remove_dir_all(root).unwrap();
    }
}
