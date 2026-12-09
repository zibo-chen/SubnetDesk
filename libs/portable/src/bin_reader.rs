use std::{
    fs::{self},
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
};

#[cfg(windows)]
const BIN_DATA: &[u8] = include_bytes!("../data.bin");
#[cfg(not(windows))]
const BIN_DATA: &[u8] = &[];
// 4bytes
const LENGTH: usize = 4;
const IDENTIFIER_LENGTH: usize = 8;
const MD5_LENGTH: usize = 32;
const BUF_SIZE: usize = 4096;

pub(crate) struct BinaryData {
    pub md5_code: &'static [u8],
    // compressed gzip data
    pub raw: &'static [u8],
    pub path: String,
}

pub(crate) struct BinaryReader {
    pub files: Vec<BinaryData>,
    pub exe: String,
}

impl Default for BinaryReader {
    fn default() -> Self {
        let (files, exe) = BinaryReader::read();
        Self { files, exe }
    }
}

pub(crate) fn unpack_path_exists(path: &Path) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Portable archive path is redirected: {}", path.display()),
        ));
    }
    Ok(true)
}

impl BinaryData {
    fn decompress(&self) -> std::io::Result<Vec<u8>> {
        let cursor = Cursor::new(self.raw);
        let mut decoder = brotli::Decompressor::new(cursor, BUF_SIZE);
        let mut buf = Vec::new();
        decoder.read_to_end(&mut buf)?;
        Ok(buf)
    }

    pub fn unpack_path(&self, prefix: &Path) -> io::Result<PathBuf> {
        use std::path::Component;
        let normalized = self.path.replace('\\', "/");
        let relative = Path::new(&normalized);
        // generate.py stores paths with a leading ./ (or .\ on Windows).
        if relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
            || !relative
                .components()
                .any(|part| matches!(part, Component::Normal(_)))
            || normalized.contains(':')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid portable archive path",
            ));
        }
        let mut directory = prefix.to_path_buf();
        for component in relative.parent().into_iter().flat_map(Path::components) {
            directory.push(component);
            unpack_path_exists(&directory)?;
        }
        let destination = prefix.join(relative);
        unpack_path_exists(&destination)?;
        Ok(destination)
    }

    pub fn write_to_file(&self, destination: &Path) -> io::Result<()> {
        if unpack_path_exists(destination)? {
            // check md5
            let f = fs::read(destination)?;
            let digest = format!("{:x}", md5::compute(&f));
            let md5_record = String::from_utf8_lossy(self.md5_code);
            if digest == md5_record {
                // same, skip this file
                println!("skip {}", &self.path);
                return Ok(());
            } else {
                println!("writing {}", destination.display());
                println!("{} -> {}", md5_record, digest)
            }
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(destination, self.decompress()?)
    }
}

#[cfg(test)]
mod tests {
    use super::BinaryData;
    use std::{fs, io::ErrorKind};

    #[test]
    fn extracts_generator_relative_paths() {
        let root = std::env::temp_dir().join(format!("subnetdesk-unpack-test-{}", std::process::id()));
        // Brotli-compressed "hello", as stored by generate.py.
        let raw = &[11, 2, 128, 104, 101, 108, 108, 111, 3];
        for path in [r".\SubnetDesk.exe", "./librustdesk.dll", r".\data\app.so"] {
            let file = BinaryData {
                md5_code: b"5d41402abc4b2a76b9719d911017c592",
                raw,
                path: path.to_owned(),
            };
            let destination = file.unpack_path(&root).unwrap();
            file.write_to_file(&destination).unwrap();
            assert_eq!(fs::read(root.join(path.replace('\\', "/"))).unwrap(), b"hello");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_paths_outside_the_runtime_directory() {
        for path in [
            "", ".", "./", "../escape", r".\..\escape", "/escape", r"C:\escape",
            "C:escape", r"\\server\share\escape", "file:stream",
        ] {
            let file = BinaryData {
                md5_code: b"",
                raw: b"",
                path: path.to_owned(),
            };
            assert_eq!(
                file.unpack_path(std::path::Path::new("unused"))
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidData,
                "{path:?}",
            );
        }
    }
}

impl BinaryReader {
    fn read() -> (Vec<BinaryData>, String) {
        let mut base: usize = 0;
        let mut parsed = vec![];
        assert!(BIN_DATA.len() > IDENTIFIER_LENGTH, "bin data invalid!");
        let mut iden = String::from_utf8_lossy(&BIN_DATA[base..base + IDENTIFIER_LENGTH]);
        if iden != "rustdesk" {
            panic!("bin file is not valid!");
        }
        base += IDENTIFIER_LENGTH;
        loop {
            iden = String::from_utf8_lossy(&BIN_DATA[base..base + IDENTIFIER_LENGTH]);
            if iden == "rustdesk" {
                base += IDENTIFIER_LENGTH;
                break;
            }
            // start reading
            let mut offset = 0;
            let path_length = u32::from_be_bytes([
                BIN_DATA[base + offset],
                BIN_DATA[base + offset + 1],
                BIN_DATA[base + offset + 2],
                BIN_DATA[base + offset + 3],
            ]) as usize;
            offset += LENGTH;
            let path =
                String::from_utf8_lossy(&BIN_DATA[base + offset..base + offset + path_length])
                    .to_string();
            offset += path_length;
            // file sz
            let file_length = u32::from_be_bytes([
                BIN_DATA[base + offset],
                BIN_DATA[base + offset + 1],
                BIN_DATA[base + offset + 2],
                BIN_DATA[base + offset + 3],
            ]) as usize;
            offset += LENGTH;
            let raw = &BIN_DATA[base + offset..base + offset + file_length];
            offset += file_length;
            // md5
            let md5 = &BIN_DATA[base + offset..base + offset + MD5_LENGTH];
            offset += MD5_LENGTH;
            parsed.push(BinaryData {
                md5_code: md5,
                raw: raw,
                path: path,
            });
            base += offset;
        }
        // executable
        let executable = String::from_utf8_lossy(&BIN_DATA[base..]).to_string();
        (parsed, executable)
    }

    #[cfg(linux)]
    pub fn configure_permission(&self, prefix: &Path) {
        use std::os::unix::prelude::PermissionsExt;

        let exe_path = prefix.join(&self.exe);
        if exe_path.exists() {
            if let Ok(f) = fs::File::open(exe_path) {
                if let Ok(meta) = f.metadata() {
                    let mut permissions = meta.permissions();
                    permissions.set_mode(0o755);
                    f.set_permissions(permissions).ok();
                }
            }
        }
    }
}
