#[cfg(windows)]
use std::os::windows::prelude::*;
use std::{
    convert::TryFrom,
    fmt::{Debug, Display},
    io::Cursor,
    path::{Path, PathBuf},
    sync::atomic::{AtomicI32, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_derive::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufStream as TokioBufStream},
};

use crate::message_proto::*;
// https://doc.rust-lang.org/std/os/windows/fs/trait.MetadataExt.html
use hbb_common::{
    anyhow::{anyhow, Context},
    bail,
    compress::{compress, decompress},
    config::Config,
    get_version_number,
    sha2::{Digest, Sha256},
    ResultType, Stream,
};

mod receive_destinations;
use receive_destinations::{ReceiveDestinations, DESTINATION_CONFLICT};

static NEXT_JOB_ID: AtomicI32 = AtomicI32::new(1);

pub fn get_next_job_id() -> i32 {
    NEXT_JOB_ID.fetch_add(1, Ordering::SeqCst)
}

pub fn update_next_job_id(id: i32) {
    NEXT_JOB_ID.store(id, Ordering::SeqCst);
}

#[derive(Clone, Copy, PartialEq)]
enum DirectoryRead {
    Browse,
    Inventory,
    Transfer,
}

pub fn read_dir(path: &Path, include_hidden: bool) -> ResultType<FileDirectory> {
    read_directory(path, include_hidden, DirectoryRead::Browse)
}

fn read_directory(
    path: &Path,
    include_hidden: bool,
    mode: DirectoryRead,
) -> ResultType<FileDirectory> {
    let require_complete = mode != DirectoryRead::Browse;
    let mut dir = FileDirectory {
        path: get_string(path),
        ..Default::default()
    };
    #[cfg(windows)]
    if "/" == &get_string(path) {
        let drives = unsafe { winapi::um::fileapi::GetLogicalDrives() };
        for i in 0..32 {
            if drives & (1 << i) != 0 {
                let name = format!(
                    "{}:",
                    std::char::from_u32('A' as u32 + i as u32).unwrap_or('A')
                );
                dir.entries.push(FileEntry {
                    name,
                    entry_type: FileType::DirDrive.into(),
                    ..Default::default()
                });
            }
        }
        return Ok(dir);
    }
    let entries = path
        .read_dir()
        .with_context(|| format!("Could not read {}", path.display()))?;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) if !require_complete => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("Could not read {}", path.display()));
            }
        };
        let p = entry.path();
        let name = entry.file_name();
        #[cfg(not(windows))]
        let is_hidden = name.as_encoded_bytes().starts_with(b".");
        #[cfg(not(windows))]
        if is_hidden && !include_hidden {
            continue;
        }
        let meta = match std::fs::symlink_metadata(&p) {
            Ok(meta) => meta,
            Err(_) if !require_complete => continue,
            Err(err) => return Err(err).with_context(|| format!("Could not read {}", p.display())),
        };
        // docs.microsoft.com/en-us/windows/win32/fileio/file-attribute-constants
        #[cfg(windows)]
        let is_hidden = meta.file_attributes() & 0x2 != 0;
        #[cfg(windows)]
        if is_hidden && !include_hidden {
            continue;
        }
        if mode == DirectoryRead::Transfer
            && !meta.is_file()
            && !meta.is_dir()
            && !meta.file_type().is_symlink()
        {
            bail!(
                "Cannot transfer {}: not a regular file or directory",
                p.display()
            );
        }
        let Some(name) = name.to_str() else {
            if require_complete && !meta.file_type().is_symlink() {
                bail!(
                    "Cannot transfer {}: its name is not valid Unicode",
                    p.display()
                );
            }
            continue;
        };
        let (entry_type, size) = {
            if p.is_dir() {
                if meta.file_type().is_symlink() {
                    (FileType::DirLink.into(), 0)
                } else {
                    (FileType::Dir.into(), 0)
                }
            } else if meta.file_type().is_symlink() {
                (FileType::FileLink.into(), 0)
            } else {
                (FileType::File.into(), meta.len())
            }
        };
        let modified_time = meta
            .modified()
            .map(|x| {
                x.duration_since(std::time::SystemTime::UNIX_EPOCH)
                    .map(|x| x.as_secs())
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        dir.entries.push(FileEntry {
            name: name.to_owned(),
            entry_type,
            is_hidden,
            size,
            modified_time,
            ..Default::default()
        });
    }
    Ok(dir)
}

#[inline]
pub fn get_file_name(p: &Path) -> String {
    p.file_name()
        .map(|p| p.to_str().unwrap_or(""))
        .unwrap_or("")
        .to_owned()
}

#[inline]
pub fn get_string(path: &Path) -> String {
    path.to_str().unwrap_or("").to_owned()
}

#[inline]
pub fn get_path(path: &str) -> PathBuf {
    Path::new(path).to_path_buf()
}

#[inline]
pub fn get_home_as_string() -> String {
    get_string(&Config::get_home())
}

fn read_dir_recursive(
    path: &Path,
    prefix: &Path,
    include_hidden: bool,
    mode: DirectoryRead,
) -> ResultType<Vec<FileEntry>> {
    let meta = path
        .metadata()
        .with_context(|| format!("Could not read {}", path.display()))?;
    let mut files = Vec::new();
    if meta.is_dir() {
        // to-do: symbol link handling, cp the link rather than the content
        // to-do: file mode, for unix
        let fd = read_directory(path, include_hidden, mode)?;
        for entry in fd.entries.iter() {
            match entry.entry_type.enum_value() {
                Ok(FileType::File) => {
                    let mut entry = entry.clone();
                    entry.name = get_string(&prefix.join(entry.name));
                    files.push(entry);
                }
                Ok(FileType::Dir) => {
                    files.extend(read_dir_recursive(
                        &path.join(&entry.name),
                        &prefix.join(&entry.name),
                        include_hidden,
                        mode,
                    )?);
                }
                _ => {}
            }
        }
        Ok(files)
    } else if meta.is_file() {
        let modified_time = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_secs());
        files.push(FileEntry {
            entry_type: FileType::File.into(),
            size: meta.len(),
            modified_time,
            ..Default::default()
        });
        Ok(files)
    } else {
        bail!("Not a file or directory: {}", path.display());
    }
}

pub fn get_recursive_files(path: &str, include_hidden: bool) -> ResultType<Vec<FileEntry>> {
    read_dir_recursive(
        Path::new(path),
        Path::new(""),
        include_hidden,
        DirectoryRead::Inventory,
    )
}

fn read_empty_dirs_recursive(path: &Path, include_hidden: bool) -> ResultType<Vec<FileDirectory>> {
    let meta = path
        .metadata()
        .with_context(|| format!("Could not read {}", path.display()))?;
    let mut dirs = Vec::new();
    if meta.is_dir() {
        let mut fd = read_directory(path, include_hidden, DirectoryRead::Transfer)?;
        // The file transfer skips links, so they do not make the output directory nonempty.
        fd.entries.retain(|entry| {
            matches!(
                entry.entry_type.enum_value(),
                Ok(FileType::File | FileType::Dir)
            )
        });
        if fd.entries.is_empty() {
            dirs.push(fd);
        } else {
            for entry in fd.entries.iter() {
                if entry.entry_type.enum_value() == Ok(FileType::Dir) {
                    dirs.extend(read_empty_dirs_recursive(
                        &path.join(&entry.name),
                        include_hidden,
                    )?);
                }
            }
        }
        Ok(dirs)
    } else if meta.is_file() {
        Ok(dirs)
    } else {
        bail!("Not a file or directory: {}", path.display());
    }
}

pub fn get_empty_dirs_recursive(
    path: &str,
    include_hidden: bool,
) -> ResultType<Vec<FileDirectory>> {
    read_empty_dirs_recursive(&get_path(path), include_hidden)
}

#[inline]
pub fn is_file_exists(file_path: &str) -> bool {
    return Path::new(file_path).exists();
}

#[inline]
pub fn can_enable_overwrite_detection(version: i64) -> bool {
    version >= get_version_number("1.1.10")
}

#[repr(i32)]
#[derive(Copy, Clone, Serialize, Debug, PartialEq)]
pub enum JobType {
    Generic = 0,
    Printer = 1,
}

impl Default for JobType {
    fn default() -> Self {
        JobType::Generic
    }
}

impl From<JobType> for file_transfer_send_request::FileType {
    fn from(t: JobType) -> Self {
        match t {
            JobType::Generic => file_transfer_send_request::FileType::Generic,
            JobType::Printer => file_transfer_send_request::FileType::Printer,
        }
    }
}

impl From<i32> for JobType {
    fn from(value: i32) -> Self {
        match value {
            0 => JobType::Generic,
            1 => JobType::Printer,
            _ => JobType::Generic,
        }
    }
}

impl Into<i32> for JobType {
    fn into(self) -> i32 {
        self as i32
    }
}

impl JobType {
    pub fn from_proto(t: ::protobuf::EnumOrUnknown<file_transfer_send_request::FileType>) -> Self {
        match t.enum_value() {
            Ok(file_transfer_send_request::FileType::Generic) => JobType::Generic,
            Ok(file_transfer_send_request::FileType::Printer) => JobType::Printer,
            _ => JobType::Generic,
        }
    }
}

#[derive(Debug)]
pub enum DataSource {
    FilePath(PathBuf),
    MemoryCursor(Cursor<Vec<u8>>),
}

impl Default for DataSource {
    fn default() -> Self {
        DataSource::FilePath(PathBuf::new())
    }
}

impl serde::Serialize for DataSource {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            DataSource::FilePath(p) => serializer.serialize_str(p.to_str().unwrap_or("")),
            DataSource::MemoryCursor(_) => serializer.serialize_str(""),
        }
    }
}

impl Display for DataSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DataSource::FilePath(p) => write!(f, "File: {}", p.to_string_lossy().to_string()),
            DataSource::MemoryCursor(_) => write!(f, "Bytes"),
        }
    }
}

impl DataSource {
    fn to_meta(&self) -> String {
        match self {
            DataSource::FilePath(p) => p.to_string_lossy().to_string(),
            DataSource::MemoryCursor(_) => "".to_string(),
        }
    }
}

enum DataStream {
    FileStream(File),
    BufStream(TokioBufStream<Cursor<Vec<u8>>>),
}

impl Debug for DataStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DataStream::FileStream(fs) => write!(f, "{:?}", fs),
            DataStream::BufStream(_) => write!(f, "BufStream"),
        }
    }
}

impl DataStream {
    async fn write_all(&mut self, buf: &[u8]) -> ResultType<()> {
        match self {
            DataStream::FileStream(fs) => fs.write_all(buf).await?,
            DataStream::BufStream(bs) => bs.write_all(buf).await?,
        }
        Ok(())
    }

    async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            DataStream::FileStream(fs) => fs.read(buf).await,
            DataStream::BufStream(bs) => bs.read(buf).await,
        }
    }
}

#[derive(Default, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct FileDigest {
    pub size: u64,
    pub modified: u64,
}

async fn staging_file_exists(path: &str) -> ResultType<bool> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => bail!("{DESTINATION_CONFLICT}: {path}"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("Checking transfer file {path}")),
    }
}

fn remove_staging_file(path: &str) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            log::warn!("Could not remove transfer file {path}: {error}");
            false
        }
    }
}

#[cfg(windows)]
fn open_staging_file_for_removal(path: &str) -> std::io::Result<Option<std::fs::File>> {
    use std::io::{Error, ErrorKind};
    use winapi::um::winnt::{
        DELETE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let file = match std::fs::OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_DELETE | FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if file.metadata()?.permissions().readonly() {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "Transfer file is read-only",
        ));
    }
    Ok(Some(file))
}

async fn prepare_download(path: &Path, digest: &FileDigest) -> ResultType<File> {
    let destination = get_string(path);
    let download_path = format!("{destination}.download");
    let digest_path = format!("{destination}.digest");
    let existing = staging_file_exists(&download_path).await?;
    let has_digest = staging_file_exists(&digest_path).await?;
    // A legitimate older partial download has both a staging file and a digest.
    if existing != has_digest
        || (existing
            && serde_json::from_slice::<FileDigest>(&tokio::fs::read(&digest_path).await?)
                .is_err())
    {
        bail!("{DESTINATION_CONFLICT}: {destination}");
    }
    let digest_data = serde_json::to_vec(digest)?;
    let download = OpenOptions::new()
        .write(true)
        .create_new(!existing)
        .open(&download_path)
        .await?;
    let mut created_digest = false;
    let initialized = async {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(!existing)
            .open(&digest_path)
            .await?;
        created_digest = !existing;
        if existing {
            // If the partial cannot be reset, its old digest must describe it.
            download.set_len(0).await?;
            file.set_len(0).await?;
        }
        file.write_all(&digest_data).await?;
        file.flush().await?;
        Ok::<_, std::io::Error>(())
    }
    .await;
    if let Err(error) = initialized {
        if !existing {
            drop(download);
            remove_staging_file(&download_path);
            if created_digest {
                remove_staging_file(&digest_path);
            }
        }
        return Err(error).with_context(|| format!("Preparing transfer to {destination}"));
    }
    Ok(download)
}

#[derive(Default, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TransferJob {
    pub id: i32,
    pub r#type: JobType,
    pub remote: String,
    pub data_source: DataSource,
    pub show_hidden: bool,
    pub is_remote: bool,
    pub is_last_job: bool,
    pub is_resume: bool,
    pub file_num: i32,
    #[serde(skip_serializing)]
    files: Vec<FileEntry>,
    pub conn_id: i32, // server only

    #[serde(skip_serializing)]
    data_stream: Option<DataStream>,
    #[serde(skip_serializing)]
    transfer_error: Option<String>,
    #[serde(skip_serializing)]
    receiving_files: bool,
    #[serde(skip_serializing)]
    check_write_sizes: bool,
    #[serde(skip_serializing)]
    read_offset: u64,
    #[serde(skip_serializing)]
    upload: Option<UploadProgress>,
    pub total_size: u64,
    finished_size: u64,
    transferred: u64,
    enable_overwrite_detection: bool,
    file_confirmed: bool,
    // indicating the last file is skipped
    file_skipped: bool,
    file_is_waiting: bool,
    default_overwrite_strategy: Option<bool>,
    #[serde(skip_serializing)]
    digest: FileDigest,
    #[serde(skip_serializing)]
    receive_destinations: ReceiveDestinations,
}

#[derive(Debug)]
struct UploadProgress {
    committed: i32,
    waiting_for_result: bool,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct TransferJobMeta {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub remote: String,
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub show_hidden: bool,
    #[serde(default)]
    pub file_num: i32,
    #[serde(default)]
    pub is_remote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_manifest: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct RemoveJobMeta {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub is_remote: bool,
    #[serde(default)]
    pub no_confirm: bool,
}

#[inline]
fn get_ext(name: &str) -> &str {
    if let Some(i) = name.rfind('.') {
        return &name[i + 1..];
    }
    ""
}

#[inline]
fn is_compressed_file(name: &str) -> bool {
    let compressed_exts = ["xz", "gz", "zip", "7z", "rar", "bz2", "tgz", "png", "jpg"];
    let ext = get_ext(name);
    compressed_exts.contains(&ext)
}

pub fn validate_file_name_no_traversal(name: &str) -> ResultType<()> {
    if name.bytes().any(|b| b == 0) {
        bail!("file name contains null bytes");
    }
    let has_traversal = name
        .split(|c: char| c == '/' || (cfg!(windows) && c == '\\'))
        .filter(|s| !s.is_empty())
        .any(|s| s == "..");
    if has_traversal {
        bail!("path traversal detected in file name");
    }
    #[cfg(windows)]
    {
        if name.len() >= 2 {
            let bytes = name.as_bytes();
            if bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                bail!("absolute path detected in file name");
            }
        }
        if name.starts_with('/') || name.starts_with('\\') {
            bail!("absolute path detected in file name");
        }
    }
    #[cfg(not(windows))]
    if name.starts_with('/') {
        bail!("absolute path detected in file name");
    }
    Ok(())
}

fn validate_transfer_file_names(files: &[FileEntry]) -> ResultType<()> {
    // Single-file transfer may use an empty relative name, because
    // the destination file path is carried by transfer metadata.
    if files.len() == 1 && files.first().map_or(false, |f| f.name.is_empty()) {
        return Ok(());
    }
    for file in files {
        if file.name.is_empty() {
            bail!("empty file name in multi-file transfer");
        }
        validate_file_name_no_traversal(&file.name)?;
    }
    Ok(())
}

#[inline]
fn validate_fs_path_argument(path: &str, arg_name: &str) -> ResultType<()> {
    if path.is_empty() {
        bail!("{arg_name} cannot be empty");
    }
    if path.bytes().any(|b| b == 0) {
        bail!("{arg_name} contains null bytes");
    }
    Ok(())
}

fn validate_no_symlink_components(base: &PathBuf, name: &str) -> ResultType<()> {
    if name.is_empty() {
        return Ok(());
    }
    let mut current = base.clone();
    for component in Path::new(name).components() {
        match component {
            std::path::Component::Normal(seg) => {
                current.push(seg);
                // Best-effort guard: path-based checks are inherently TOCTOU-prone
                // if local filesystem state changes between validation and write.
                match std::fs::symlink_metadata(&current) {
                    Ok(meta) => {
                        // This is inherent to filesystem-based checks and acknowledged as a limitation.
                        // For true protection, you'd need openat(2) / O_NOFOLLOW at write time.
                        if meta.file_type().is_symlink() {
                            bail!("symlink path component is not allowed");
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        // Component does not exist yet, continue best-effort validation.
                    }
                    Err(err) => {
                        bail!(
                            "failed to validate path component '{}': {}",
                            current.display(),
                            err
                        );
                    }
                }
            }
            std::path::Component::CurDir => {}
            _ => {
                bail!("invalid file name component");
            }
        }
    }
    Ok(())
}

/// Validate an untrusted relative file name and existing path components before joining it.
pub fn join_validated_path(base: &PathBuf, name: &str) -> ResultType<PathBuf> {
    validate_file_name_no_traversal(name)?;
    validate_no_symlink_components(base, name)?;
    Ok(TransferJob::join(base, name))
}

impl TransferJob {
    #[allow(clippy::too_many_arguments)]
    pub fn new_write(
        id: i32,
        r#type: JobType,
        remote: String,
        data_source: DataSource,
        file_num: i32,
        show_hidden: bool,
        is_remote: bool,
        enable_overwrite_detection: bool,
    ) -> Self {
        log::info!("new write {}", data_source);
        Self {
            id,
            r#type,
            remote,
            data_source,
            file_num,
            show_hidden,
            is_remote,
            files: Vec::new(),
            total_size: 0,
            enable_overwrite_detection,
            receiving_files: true,
            ..Default::default()
        }
    }

    pub fn with_files(mut self, files: Vec<FileEntry>) -> ResultType<Self> {
        self.set_files(files)?;
        Ok(self)
    }

    pub fn new_read(
        id: i32,
        r#type: JobType,
        remote: String,
        data_source: DataSource,
        file_num: i32,
        show_hidden: bool,
        is_remote: bool,
        enable_overwrite_detection: bool,
    ) -> ResultType<Self> {
        log::info!("new read {}", data_source);
        let (files, total_size) = match &data_source {
            DataSource::FilePath(p) => {
                let p = p.to_str().ok_or(anyhow!("Invalid path"))?;
                let files = read_dir_recursive(
                    Path::new(p),
                    Path::new(""),
                    show_hidden,
                    DirectoryRead::Transfer,
                )?;
                let total_size = files.iter().map(|x| x.size).sum();
                (files, total_size)
            }
            DataSource::MemoryCursor(c) => (Vec::new(), c.get_ref().len() as u64),
        };
        Ok(Self {
            id,
            r#type,
            remote,
            data_source,
            file_num,
            show_hidden,
            is_remote,
            files,
            total_size,
            enable_overwrite_detection,
            ..Default::default()
        })
    }

    pub async fn get_buf_data(self) -> ResultType<Option<Vec<u8>>> {
        match self.data_stream {
            Some(DataStream::BufStream(mut bs)) => {
                bs.flush().await?;
                Ok(Some(bs.into_inner().into_inner()))
            }
            _ => Ok(None),
        }
    }

    #[inline]
    pub fn files(&self) -> &Vec<FileEntry> {
        &self.files
    }

    #[inline]
    pub fn set_files(&mut self, files: Vec<FileEntry>) -> ResultType<()> {
        self.set_files_with_size_check(files, true)
    }

    pub fn set_files_with_size_check(
        &mut self,
        files: Vec<FileEntry>,
        check_sizes: bool,
    ) -> ResultType<()> {
        validate_transfer_file_names(&files)?;
        let total_size = files
            .iter()
            .try_fold(0u64, |total, entry| total.checked_add(entry.size))
            .ok_or_else(|| anyhow!("Transfer file sizes exceed the supported total size"))?;
        if let DataSource::FilePath(base) = &self.data_source {
            for file in &files {
                validate_no_symlink_components(base, &file.name)?;
            }
            if self.r#type == JobType::Generic {
                self.receive_destinations
                    .reserve(files.iter().map(|file| Self::join(base, &file.name)))?;
            }
        }
        self.total_size = total_size;
        self.files = files;
        self.check_write_sizes = check_sizes;
        Ok(())
    }

    #[inline]
    pub fn set_digest(&mut self, size: u64, modified: u64) {
        self.digest.size = size;
        self.digest.modified = modified;
    }

    #[inline]
    pub fn id(&self) -> i32 {
        self.id
    }

    #[inline]
    pub fn total_size(&self) -> u64 {
        self.total_size
    }

    #[inline]
    pub fn finished_size(&self) -> u64 {
        self.finished_size
    }

    #[inline]
    pub fn transferred(&self) -> u64 {
        self.transferred
    }

    #[inline]
    pub fn file_num(&self) -> i32 {
        self.file_num
    }

    fn resolve_entry_path(&self, base: &PathBuf, name: &str) -> Option<PathBuf> {
        if self.r#type == JobType::Generic {
            match join_validated_path(base, name) {
                Ok(path) => Some(path),
                Err(err) => {
                    log::error!("Invalid file name in transfer job {}: {}", self.id, err);
                    None
                }
            }
        } else {
            Some(Self::join(base, name))
        }
    }

    pub async fn finish_write(&mut self) -> ResultType<()> {
        if let Some(error) = self.transfer_error.as_ref() {
            bail!("{error}");
        }
        let Some(DataStream::FileStream(file)) = self.data_stream.as_mut() else {
            return Ok(());
        };
        file.sync_all().await?;
        if self.r#type == JobType::Printer {
            self.data_stream.take();
            return Ok(());
        }
        let written = if self.check_write_sizes {
            Some(file.metadata().await?.len())
        } else {
            None
        };
        let DataSource::FilePath(base) = &self.data_source else {
            bail!("Missing transfer destination");
        };
        let entry = self
            .files
            .get(self.file_num as usize)
            .ok_or_else(|| anyhow!("Invalid transfer file number"))?;
        let path = self
            .resolve_entry_path(base, &entry.name)
            .ok_or_else(|| anyhow!("Invalid transfer destination"))?;
        if let Some(written) = written {
            if written != entry.size {
                bail!(
                    "Could not save {}: expected {} bytes, received {written}",
                    path.display(),
                    entry.size
                );
            }
        }
        let download_path = format!("{}.download", get_string(&path));
        // Keep the digest and the current file available for retry if the rename fails.
        tokio::fs::rename(&download_path, &path)
            .await
            .map_err(|err| anyhow!("Could not save {}: {err}", path.display()))?;
        self.data_stream.take();
        let digest_path = format!("{}.digest", get_string(&path));
        if let Err(err) = tokio::fs::remove_file(&digest_path).await {
            if err.kind() != std::io::ErrorKind::NotFound {
                log::warn!("Could not remove transfer digest {digest_path}: {err}");
            }
        }
        if let Err(err) = filetime::set_file_mtime(
            &path,
            filetime::FileTime::from_unix_time(entry.modified_time as _, 0),
        ) {
            log::warn!("Could not set modification time for {}: {err}", path.display());
        }
        Ok(())
    }

    pub fn remove_download_file(&mut self) {
        if self.r#type == JobType::Printer
            || !matches!(&self.data_stream, Some(DataStream::FileStream(_)))
        {
            return;
        }
        self.data_stream.take();
        if let DataSource::FilePath(p) = &self.data_source {
            let file_num = self.file_num as usize;
            if file_num < self.files.len() {
                let entry = &self.files[file_num];
                let Some(path) = self.resolve_entry_path(p, &entry.name) else {
                    return;
                };
                let download_path = format!("{}.download", get_string(&path));
                let digest_path = format!("{}.digest", get_string(&path));
                // Keep the partial file and its resume metadata together if
                // another Windows process denies deletion of either file.
                #[cfg(windows)]
                let _removal_handles =
                    match open_staging_file_for_removal(&download_path).and_then(|download| {
                        open_staging_file_for_removal(&digest_path).map(|digest| (download, digest))
                    }) {
                        Ok(handles) => handles,
                        Err(error) => {
                            log::warn!(
                                "Could not remove transfer files for {}: {error}",
                                path.display()
                            );
                            return;
                        }
                    };
                if remove_staging_file(&download_path) {
                    remove_staging_file(&digest_path);
                }
            }
        }
    }

    #[inline]
    pub fn set_finished_size_on_resume(&mut self) {
        if self.is_resume && self.file_num > 0 {
            let finished_size: u64 = self
                .files
                .iter()
                .take(self.file_num as usize)
                .map(|file| file.size)
                .sum();
            self.finished_size = finished_size;
        }
    }

    /// Returns true when this block commits a received file to its destination.
    pub async fn write(&mut self, block: FileTransferBlock) -> ResultType<bool> {
        if block.id != self.id {
            bail!("Wrong id");
        }
        if let Some(error) = self.transfer_error.as_ref() {
            bail!("{error}");
        }
        let result = self.write_block(block).await;
        if let Err(err) = &result {
            // A later Done may already be in flight after a write failure.
            self.transfer_error = Some(err.to_string());
        }
        result
    }

    async fn write_block(&mut self, block: FileTransferBlock) -> ResultType<bool> {
        let file_num = block.file_num as usize;
        if matches!(&self.data_source, DataSource::FilePath(_)) {
            if file_num >= self.files.len() {
                bail!("Wrong file number");
            }
            if block.file_num != self.file_num {
                self.finish_write().await?;
            }
        }
        match &self.data_source {
            DataSource::FilePath(p) => {
                if self.data_stream.is_none() {
                    self.file_num = block.file_num;
                    let entry = &self.files[file_num];
                    let stream = if self.r#type == JobType::Printer {
                        File::create(p).await?
                    } else {
                        let path = join_validated_path(p, &entry.name)?;
                        // NOTE: We intentionally keep path-based validation + regular file open here.
                        // This still has a known TOCTOU window for symlink races, but avoids a large
                        // cross-platform rewrite for now.
                        // Revisit with descriptor/handle-based no-follow open in future hardening.
                        if let Some(pp) = path.parent() {
                            tokio::fs::create_dir_all(pp).await?;
                        }
                        prepare_download(&path, &self.digest).await?
                    };
                    self.data_stream = Some(DataStream::FileStream(stream));
                }
            }
            DataSource::MemoryCursor(c) => {
                if self.data_stream.is_none() {
                    self.data_stream = Some(DataStream::BufStream(TokioBufStream::new(c.clone())));
                }
            }
        }
        if block.compressed {
            let tmp = decompress(&block.data);
            self.data_stream
                .as_mut()
                .ok_or(anyhow!("data stream is None"))?
                .write_all(&tmp)
                .await?;
            self.finished_size += tmp.len() as u64;
        } else {
            self.data_stream
                .as_mut()
                .ok_or(anyhow!("file is None"))?
                .write_all(&block.data)
                .await?;
            self.finished_size += block.data.len() as u64;
        }
        self.transferred += block.data.len() as u64;
        // A plain empty block is the sender's end-of-file marker. Commit the
        // file and advance the resume position before the next file arrives.
        if self.r#type == JobType::Generic
            && matches!(self.data_source, DataSource::FilePath(_))
            && block.data.is_empty()
            && !block.compressed
        {
            self.finish_write().await?;
            self.file_num += 1;
            return Ok(true);
        }
        Ok(false)
    }

    #[inline]
    pub fn join(p: &PathBuf, name: &str) -> PathBuf {
        if name.is_empty() {
            p.clone()
        } else {
            p.join(name)
        }
    }

    /// Open the data stream for the current file.
    /// Returns Ok(true) if job is done, Ok(false) otherwise.
    async fn open_data_stream(&mut self) -> ResultType<bool> {
        let file_num = self.file_num as usize;
        match &mut self.data_source {
            DataSource::FilePath(p) => {
                if file_num >= self.files.len() {
                    // job done
                    self.data_stream.take();
                    return Ok(true);
                };
                if self.data_stream.is_none() {
                    let entry = &self.files[file_num];
                    let path = Self::join(p, &entry.name);
                    let mut options = OpenOptions::new();
                    options.read(true);
                    #[cfg(unix)]
                    {
                        if !tokio::fs::metadata(&path).await?.is_file() {
                            bail!("Cannot transfer {}: not a regular file", path.display());
                        }
                        // The path can become a pipe between metadata and open.
                        options.custom_flags(libc::O_NONBLOCK);
                    }
                    let file = options.open(&path).await?;
                    let metadata = file.metadata().await?;
                    if !metadata.is_file() {
                        bail!("Cannot transfer {}: not a regular file", path.display());
                    }
                    if self.r#type == JobType::Generic {
                        Self::check_read_size(entry.size, metadata.len())?;
                    }
                    self.data_stream = Some(DataStream::FileStream(file));
                    self.read_offset = 0;
                    self.file_confirmed = false;
                    self.file_is_waiting = false;
                }
            }
            DataSource::MemoryCursor(c) => {
                if self.data_stream.is_none() {
                    let mut t = std::io::Cursor::new(Vec::new());
                    std::mem::swap(&mut t, c);
                    self.data_stream = Some(DataStream::BufStream(TokioBufStream::new(t)));
                }
            }
        }
        Ok(false)
    }

    /// Get current file's digest (last_modified, file_size) for overwrite detection.
    async fn get_current_digest(&self) -> ResultType<(u64, u64)> {
        let meta = match self.data_stream.as_ref().ok_or(anyhow!("file is None"))? {
            DataStream::FileStream(file) => file.metadata().await?,
            DataStream::BufStream(_) => bail!("No digest for buf stream"),
        };
        let last_modified = meta
            .modified()?
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_secs();
        Ok((last_modified, meta.len()))
    }

    async fn init_data_stream(&mut self, stream: &mut hbb_common::Stream) -> ResultType<()> {
        if self.open_data_stream().await? {
            return Ok(());
        }
        if self.r#type == JobType::Generic
            && self.enable_overwrite_detection
            && !self.file_confirmed()
            && !self.file_is_waiting()
        {
            self.send_current_digest(stream).await?;
            self.set_file_is_waiting(true);
        }
        Ok(())
    }

    /// Initialize data stream for CM (Connection Manager) scenario.
    /// Returns digest info (last_modified, file_size) if overwrite detection is enabled,
    /// so caller can send it via IPC instead of network stream.
    /// Returns Ok(None) if job is done or already initialized.
    pub async fn init_data_stream_for_cm(&mut self) -> ResultType<Option<(u64, u64)>> {
        if self.open_data_stream().await? {
            return Ok(None);
        }
        // For overwrite detection, return digest info instead of sending via stream
        if self.r#type == JobType::Generic
            && self.enable_overwrite_detection
            && !self.file_confirmed()
            && !self.file_is_waiting()
        {
            let digest = self.get_current_digest().await?;
            self.set_file_is_waiting(true);
            return Ok(Some(digest));
        }
        Ok(None)
    }

    pub async fn read(&mut self) -> ResultType<Option<FileTransferBlock>> {
        if let Some(error) = self.transfer_error.as_ref() {
            bail!("{error}");
        }
        if self.r#type == JobType::Generic {
            if self.enable_overwrite_detection && !self.file_confirmed() {
                return Ok(None);
            }
        }

        let file_num = self.file_num as usize;
        let name = match &self.data_source {
            DataSource::FilePath(p) => {
                if file_num >= self.files.len() {
                    self.data_stream.take();
                    return Ok(None);
                };
                if self.files.len() == 1 && self.files[file_num].name.is_empty() {
                    p.file_name()
                        .map(|p| p.to_str().unwrap_or(""))
                        .unwrap_or("")
                } else {
                    &self.files[file_num].name
                }
            }
            DataSource::MemoryCursor(..) => "",
        };
        const BUF_SIZE: usize = 128 * 1024;
        let mut buf: Vec<u8> = vec![0; BUF_SIZE];
        let mut compressed = false;
        let mut offset: usize = 0;
        loop {
            let n = self
                .data_stream
                .as_mut()
                .ok_or(anyhow!("data stream is None"))?
                .read(&mut buf[offset..])
                .await?;
            offset += n;
            if n == 0 || offset == BUF_SIZE {
                break;
            }
        }
        if self.r#type == JobType::Generic && matches!(self.data_source, DataSource::FilePath(_)) {
            let expected = self.files[file_num].size;
            let position = self.read_offset + offset as u64;
            if position > expected || offset < BUF_SIZE {
                // A short read reached EOF. An early EOF must not be sent as a
                // completed file, and a growing file must not overrun its size.
                Self::check_read_size(expected, position)?;
            }
            self.read_offset = position;
        }
        buf.truncate(offset);
        if offset == 0 {
            if matches!(self.data_source, DataSource::MemoryCursor(_)) {
                self.data_stream.take();
                return Ok(None);
            }
            self.file_num += 1;
            self.data_stream = None;
            self.file_confirmed = false;
            self.file_is_waiting = false;
        } else {
            self.finished_size += offset as u64;
            if matches!(self.data_source, DataSource::FilePath(_)) && !is_compressed_file(name) {
                let tmp = compress(&buf);
                if tmp.len() < buf.len() {
                    buf = tmp;
                    compressed = true;
                }
            }
            self.transferred += buf.len() as u64;
        }
        Ok(Some(FileTransferBlock {
            id: self.id,
            file_num: file_num as _,
            data: buf.into(),
            compressed,
            ..Default::default()
        }))
    }

    fn check_read_size(expected: u64, actual: u64) -> ResultType<()> {
        if actual != expected {
            bail!("Source file size changed: expected {expected} bytes, got {actual}");
        }
        Ok(())
    }

    // Only for generic job and file stream
    async fn send_current_digest(&mut self, stream: &mut Stream) -> ResultType<()> {
        let (last_modified, file_size) = self.get_current_digest().await?;
        let mut msg = Message::new();
        let mut resp = FileResponse::new();
        resp.set_digest(FileTransferDigest {
            id: self.id,
            file_num: self.file_num,
            last_modified,
            file_size,
            is_resume: self.is_resume,
            supports_large_resume_offset: true,
            ..Default::default()
        });
        msg.set_file_response(resp);
        stream.send(&msg).await?;
        log::info!(
            "id: {}, file_num: {}, digest message is sent. waiting for confirm. msg: {:?}",
            self.id,
            self.file_num,
            msg
        );
        Ok(())
    }

    pub fn set_overwrite_strategy(&mut self, overwrite_strategy: Option<bool>) {
        self.default_overwrite_strategy = overwrite_strategy;
    }

    pub fn default_overwrite_strategy(&self) -> Option<bool> {
        self.default_overwrite_strategy
    }

    pub fn set_file_confirmed(&mut self, file_confirmed: bool) {
        log::info!("id: {}, file_confirmed: {}", self.id, file_confirmed);
        self.file_confirmed = file_confirmed;
        self.file_skipped = false;
    }

    pub fn set_file_is_waiting(&mut self, file_is_waiting: bool) {
        self.file_is_waiting = file_is_waiting;
    }

    #[inline]
    pub fn file_is_waiting(&self) -> bool {
        self.file_is_waiting
    }

    #[inline]
    pub fn file_confirmed(&self) -> bool {
        self.file_confirmed
    }

    /// Indicating whether the last file is skipped
    #[inline]
    pub fn file_skipped(&self) -> bool {
        self.file_skipped
    }

    /// Indicating whether the whole task is skipped
    #[inline]
    pub fn job_skipped(&self) -> bool {
        self.file_skipped() && self.files.len() == 1
    }

    /// Check whether the job is completed after `read` returns `None`
    /// This is a helper function which gives additional lifecycle when the job reads `None`.
    /// If returns `true`, it means we can delete the job automatically. `False` otherwise.
    ///
    /// [`Note`]
    /// Conditions:
    /// 1. Files are not waiting for confirmation by peers.
    #[inline]
    pub fn job_completed(&self) -> bool {
        // has no error, Condition 2
        !self.enable_overwrite_detection || (!self.file_confirmed && !self.file_is_waiting)
    }

    /// Get job error message, useful for getting status when job had finished
    pub fn job_error(&self) -> Option<String> {
        if self.job_skipped() {
            return Some("skipped".to_string());
        }
        None
    }

    pub fn transfer_error(&self) -> Option<&str> {
        self.transfer_error.as_deref()
    }

    pub fn set_file_skipped(&mut self) -> bool {
        log::debug!("skip file {} in job {}", self.file_num, self.id);
        self.data_stream.take();
        self.set_file_confirmed(false);
        self.set_file_is_waiting(false);
        self.file_num += 1;
        self.file_skipped = true;
        true
    }

    async fn set_stream_offset(&mut self, offset: u64) -> ResultType<()> {
        let expected_size = if self.receiving_files {
            let entry = self
                .files
                .get(self.file_num as usize)
                .context("Invalid transfer file number")?;
            let DataSource::FilePath(base) = &self.data_source else {
                bail!("Missing transfer destination");
            };
            let path = join_validated_path(base, &entry.name)?;
            let path = get_string(&path);
            let download = OpenOptions::new()
                .read(true)
                .write(true)
                .open(format!("{path}.download"))
                .await?;
            let digest = format!("{path}.digest");
            if !staging_file_exists(&digest).await? {
                bail!("Missing transfer digest");
            }
            // Another transfer can replace the checkpoint after offset negotiation.
            let stored: FileDigest = serde_json::from_slice(&tokio::fs::read(&digest).await?)
                .context("Could not decode the transfer digest")?;
            if stored != self.digest {
                bail!("Transfer digest changed after the resume offset was selected");
            }
            self.data_stream = Some(DataStream::FileStream(download));
            self.check_write_sizes.then_some(entry.size)
        } else {
            // Reuse the source whose metadata was offered to the receiver.
            self.open_data_stream().await?;
            None
        };
        let Some(DataStream::FileStream(file)) = self.data_stream.as_mut() else {
            bail!("Missing file stream");
        };
        let metadata = file.metadata().await?;
        let length = metadata.len();
        if !metadata.is_file() || length < offset {
            bail!("Expected at least {offset} bytes, found {length}");
        }
        if expected_size.is_some_and(|size| length > size) {
            bail!("Staged file exceeds the expected transfer size");
        }
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        self.read_offset = offset;
        self.transferred += offset;
        self.finished_size += offset;
        Ok(())
    }

    pub async fn confirm(&mut self, r: &FileTransferSendConfirmRequest) -> bool {
        if self.transfer_error.is_some() {
            return false;
        }
        if self.file_num() != r.file_num {
            // This branch will always be hit if:
            // 1. `confirm()` is called in `ui_cm_interface.rs`
            // 2. Not resuming
            //
            // It is ok. Because `confirm()` in `ui_cm_interface.rs` is only used for resuming.
            log::info!("file num truncated, ignoring");
        } else {
            match r.union {
                Some(file_transfer_send_confirm_request::Union::Skip(s)) => {
                    if s {
                        self.set_file_skipped();
                    } else {
                        self.set_file_confirmed(true);
                    }
                }
                Some(file_transfer_send_confirm_request::Union::OffsetBlk(offset)) => {
                    let offset = r.resume_offset_bytes.max(u64::from(offset));
                    if offset > 0 {
                        if let Err(error) = self.set_stream_offset(offset).await {
                            let error = format!("Could not resume at offset {offset}: {error}");
                            log::warn!("File transfer {}: {error}", self.id);
                            if self.receiving_files {
                                self.data_stream.take();
                            }
                            self.transfer_error = Some(error);
                            return false;
                        }
                    }
                    self.set_file_confirmed(true);
                }
                _ => {}
            }
        }
        true
    }

    #[inline]
    pub fn gen_meta(&self) -> TransferJobMeta {
        TransferJobMeta {
            id: self.id,
            remote: self.remote.to_string(),
            to: self.data_source.to_meta(),
            file_num: self
                .upload
                .as_ref()
                .map_or(self.file_num, |upload| upload.committed),
            show_hidden: self.show_hidden,
            is_remote: self.is_remote,
            upload_manifest: self.upload.as_ref().map(|_| self.upload_manifest()),
        }
    }

    pub fn track_upload(&mut self) {
        if self.r#type == JobType::Generic && matches!(self.data_source, DataSource::FilePath(_)) {
            self.upload = Some(UploadProgress {
                committed: self.file_num,
                waiting_for_result: false,
            });
        }
    }

    pub fn upload_manifest(&self) -> String {
        let mut manifest = Sha256::new();
        for file in &self.files {
            manifest.update((file.name.len() as u64).to_le_bytes());
            manifest.update(file.name.as_bytes());
            manifest.update(file.size.to_le_bytes());
            manifest.update(file.modified_time.to_le_bytes());
        }
        format!("{:x}", manifest.finalize())
    }

    pub fn acknowledge_uploaded_file(&mut self, file_num: i32) {
        if let Some(upload) = &mut self.upload {
            if file_num >= upload.committed && file_num < self.file_num {
                upload.committed = file_num + 1;
            }
        }
    }

    pub fn needs_send_processing(&self) -> bool {
        !self.is_last_job
            && !self
                .upload
                .as_ref()
                .is_some_and(|upload| upload.waiting_for_result)
    }

    pub fn received_upload_result(&self, next_file_num: i32) -> bool {
        self.upload
            .as_ref()
            .is_some_and(|upload| upload.waiting_for_result)
            && next_file_num == self.file_num
    }
}

#[inline]
pub fn new_error<T: std::string::ToString>(id: i32, err: T, file_num: i32) -> Message {
    let mut resp = FileResponse::new();
    resp.set_error(FileTransferError {
        id,
        error: err.to_string(),
        file_num,
        ..Default::default()
    });
    let mut msg_out = Message::new();
    msg_out.set_file_response(resp);
    msg_out
}

#[inline]
pub fn new_dir(id: i32, path: String, files: Vec<FileEntry>) -> Message {
    let mut resp = FileResponse::new();
    resp.set_dir(FileDirectory {
        id,
        path,
        entries: files,
        ..Default::default()
    });
    let mut msg_out = Message::new();
    msg_out.set_file_response(resp);
    msg_out
}

#[inline]
pub fn new_block(block: FileTransferBlock) -> Message {
    let mut resp = FileResponse::new();
    resp.set_block(block);
    let mut msg_out = Message::new();
    msg_out.set_file_response(resp);
    msg_out
}

#[inline]
pub fn new_send_confirm(r: FileTransferSendConfirmRequest) -> Message {
    let mut msg_out = Message::new();
    let mut action = FileAction::new();
    action.set_send_confirm(r);
    msg_out.set_file_action(action);
    msg_out
}

#[inline]
pub fn new_receive(
    id: i32,
    path: String,
    file_num: i32,
    files: Vec<FileEntry>,
    total_size: u64,
) -> Message {
    let mut action = FileAction::new();
    action.set_receive(FileTransferReceiveRequest {
        id,
        path,
        files,
        file_num,
        total_size,
        ..Default::default()
    });
    let mut msg_out = Message::new();
    msg_out.set_file_action(action);
    msg_out
}

#[inline]
pub fn new_send(
    id: i32,
    r#type: JobType,
    path: String,
    file_num: i32,
    include_hidden: bool,
) -> Message {
    log::info!("new send: {}, id: {}", path, id);
    let mut action = FileAction::new();
    let t: file_transfer_send_request::FileType = r#type.into();
    action.set_send(FileTransferSendRequest {
        id,
        path,
        include_hidden,
        file_num,
        file_type: t.into(),
        ..Default::default()
    });
    let mut msg_out = Message::new();
    msg_out.set_file_action(action);
    msg_out
}

#[inline]
pub fn new_done(id: i32, file_num: i32) -> Message {
    let mut resp = FileResponse::new();
    resp.set_done(FileTransferDone {
        id,
        file_num,
        ..Default::default()
    });
    let mut msg_out = Message::new();
    msg_out.set_file_response(resp);
    msg_out
}

pub fn new_file_committed(id: i32, file_num: i32) -> Message {
    let mut response = FileResponse::new();
    response.set_file_committed(FileTransferDone {
        id,
        file_num,
        ..Default::default()
    });
    let mut message = Message::new();
    message.set_file_response(response);
    message
}

#[inline]
pub fn remove_job(id: i32, jobs: &mut Vec<TransferJob>) -> Option<TransferJob> {
    jobs.iter()
        .position(|x| x.id() == id)
        .map(|index| jobs.remove(index))
}

#[inline]
pub fn get_job(id: i32, jobs: &mut [TransferJob]) -> Option<&mut TransferJob> {
    jobs.iter_mut().find(|x| x.id() == id)
}

#[inline]
pub fn get_job_immutable(id: i32, jobs: &[TransferJob]) -> Option<&TransferJob> {
    jobs.iter().find(|x| x.id() == id)
}

async fn init_jobs(jobs: &mut Vec<TransferJob>, stream: &mut hbb_common::Stream) -> ResultType<()> {
    let mut failed = Vec::new();
    for job in jobs.iter_mut() {
        if !job.needs_send_processing() {
            continue;
        }
        if let Err(err) = job.init_data_stream(stream).await {
            stream
                .send(&new_error(job.id(), err, job.file_num()))
                .await?;
            failed.push(job.id());
        }
    }
    jobs.retain(|job| !failed.contains(&job.id()));
    Ok(())
}

pub async fn handle_read_jobs(
    jobs: &mut Vec<TransferJob>,
    stream: &mut hbb_common::Stream,
) -> ResultType<String> {
    init_jobs(jobs, stream).await?;

    let mut job_log = Default::default();
    let mut finished = Vec::new();
    for job in jobs.iter_mut() {
        if !job.needs_send_processing() {
            continue;
        }
        match job.read().await {
            Err(err) => {
                job_log = serialize_transfer_job(job, false, false, &err.to_string());
                stream
                    .send(&new_error(job.id(), err, job.file_num()))
                    .await?;
                finished.push(job.id());
            }
            Ok(Some(block)) => {
                stream.send(&new_block(block)).await?;
            }
            Ok(None) => {
                if job.job_completed() {
                    job_log = serialize_transfer_job(job, true, false, "");
                    match job.job_error() {
                        Some(err) => {
                            job_log = serialize_transfer_job(job, false, false, &err);
                            stream
                                .send(&new_error(job.id(), err, job.file_num()))
                                .await?;
                            finished.push(job.id());
                        }
                        None => {
                            stream.send(&new_done(job.id(), job.file_num())).await?;
                            if let Some(upload) = &mut job.upload {
                                upload.waiting_for_result = true;
                            } else {
                                finished.push(job.id());
                            }
                        }
                    }
                } else {
                    // waiting confirmation.
                }
            }
        }
        // Break to handle jobs one by one.
        break;
    }
    for id in finished {
        let _ = remove_job(id, jobs);
    }
    Ok(job_log)
}

pub fn remove_all_empty_dir(path: &Path) -> ResultType<()> {
    let fd = read_dir(path, true)?;
    for entry in fd.entries.iter() {
        match entry.entry_type.enum_value() {
            Ok(FileType::Dir) => {
                remove_all_empty_dir(&path.join(&entry.name)).ok();
            }
            Ok(FileType::DirLink) | Ok(FileType::FileLink) => {
                std::fs::remove_file(path.join(&entry.name)).ok();
            }
            _ => {}
        }
    }
    std::fs::remove_dir(path).ok();
    Ok(())
}

#[inline]
pub fn remove_file(file: &str) -> ResultType<()> {
    validate_fs_path_argument(file, "file path")?;
    std::fs::remove_file(get_path(file))?;
    Ok(())
}

#[inline]
pub fn create_dir(dir: &str) -> ResultType<()> {
    validate_fs_path_argument(dir, "directory path")?;
    std::fs::create_dir_all(get_path(dir))?;
    Ok(())
}

#[inline]
pub fn rename_file(path: &str, new_name: &str) -> ResultType<()> {
    validate_fs_path_argument(path, "path")?;
    if new_name.is_empty() {
        bail!("new file name cannot be empty");
    }
    validate_file_name_no_traversal(new_name)?;
    let path = std::path::Path::new(&path);
    if path.exists() {
        let dir = path
            .parent()
            .ok_or(anyhow!("Parent directoy of {path:?} not exists"))?;
        let new_path = dir.join(&new_name);
        std::fs::rename(&path, &new_path)?;
        Ok(())
    } else {
        bail!("{path:?} not exists");
    }
}

#[inline]
pub fn transform_windows_path(entries: &mut Vec<FileEntry>) {
    for entry in entries {
        entry.name = entry.name.replace('\\', "/");
    }
}

pub enum DigestCheckResult {
    IsSame,
    NeedConfirm(FileTransferDigest),
    NoSuchFile,
}

pub fn resume_offset(transferred_size: u64) -> u32 {
    // Older peers only read the 32-bit byte offset.
    u32::try_from(transferred_size).unwrap_or(u32::MAX)
}

pub fn file_confirmation(
    id: i32,
    file_num: i32,
    overwrite: bool,
    offset: u64,
    supports_large_resume_offset: bool,
) -> FileTransferSendConfirmRequest {
    let mut confirmation = FileTransferSendConfirmRequest {
        id,
        file_num,
        ..Default::default()
    };
    if overwrite {
        let legacy_offset = resume_offset(offset);
        confirmation.set_offset_blk(legacy_offset);
        if supports_large_resume_offset && offset > u64::from(legacy_offset) {
            confirmation.resume_offset_bytes = offset;
        }
    } else {
        confirmation.set_skip(true);
    }
    confirmation
}

#[inline]
pub fn is_write_need_confirmation(
    is_resume: bool,
    file_path: &str,
    digest: &FileTransferDigest,
) -> ResultType<DigestCheckResult> {
    let path = Path::new(file_path);
    let digest_file = format!("{}.digest", file_path);
    let download_file = format!("{}.download", file_path);
    if is_resume && Path::new(&digest_file).exists() && Path::new(&download_file).exists() {
        // If the digest file exists, it means the file was transferred before.
        // We can use the digest file to check whether the file is the same.
        if let Ok(content) = std::fs::read_to_string(digest_file) {
            if let Ok(local_digest) = serde_json::from_str::<FileDigest>(&content) {
                let is_identical = local_digest.modified == digest.last_modified
                    && local_digest.size == digest.file_size;
                if is_identical {
                    if let Ok(download_metadata) = std::fs::metadata(download_file) {
                        // Get the file size of the local file
                        // Offer an offset only for a nonempty, plausible partial file.
                        let transferred_size = download_metadata.len();
                        if transferred_size > 0 && transferred_size <= digest.file_size {
                            return Ok(DigestCheckResult::NeedConfirm(FileTransferDigest {
                                id: digest.id,
                                file_num: digest.file_num,
                                last_modified: digest.last_modified,
                                file_size: digest.file_size,
                                is_identical,
                                transferred_size: if digest.supports_large_resume_offset {
                                    transferred_size
                                } else {
                                    u64::from(resume_offset(transferred_size))
                                },
                                supports_large_resume_offset: digest.supports_large_resume_offset,
                                ..Default::default()
                            }));
                        }
                    }
                }
            }
        }
    }

    if path.exists() && path.is_file() {
        let metadata = std::fs::metadata(path)?;
        let modified_time = metadata.modified()?;
        let remote_mt = Duration::from_secs(digest.last_modified);
        let local_mt = modified_time.duration_since(UNIX_EPOCH)?;
        // [Note]
        // We decide to give the decision whether to override the existing file to users,
        // which obey the behavior of the file manager in our system.
        let mut is_identical = false;
        if remote_mt == local_mt && digest.file_size == metadata.len() {
            is_identical = true;
        }
        Ok(DigestCheckResult::NeedConfirm(FileTransferDigest {
            id: digest.id,
            file_num: digest.file_num,
            last_modified: local_mt.as_secs(),
            file_size: metadata.len(),
            is_identical,
            ..Default::default()
        }))
    } else {
        // If the file does not exist, or the digest file and download file do not exist, we return NoSuchFile.
        Ok(DigestCheckResult::NoSuchFile)
    }
}

pub fn serialize_transfer_jobs(jobs: &[TransferJob]) -> String {
    let mut v = vec![];
    for job in jobs {
        let value = serde_json::to_value(job).unwrap_or_default();
        v.push(value);
    }
    serde_json::to_string(&v).unwrap_or_default()
}

pub fn serialize_transfer_job(job: &TransferJob, done: bool, cancel: bool, error: &str) -> String {
    let mut value = serde_json::to_value(job).unwrap_or_default();
    value["done"] = json!(done);
    value["cancel"] = json!(cancel);
    value["error"] = json!(error);
    serde_json::to_string(&value).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(prefix: &str) -> Self {
            Self {
                path: std::env::temp_dir()
                    .join(format!("{prefix}_{}", hbb_common::uuid::Uuid::new_v4())),
            }
        }

        fn join(&self, path: &str) -> PathBuf {
            self.path.join(path)
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[cfg(any(unix, windows))]
    #[cfg_attr(windows, ignore = "requires symlink privilege to create test symlink")]
    #[test]
    fn transfer_preserves_a_folder_containing_only_skipped_links() {
        let root = TestTempDir::new("subnetdesk_transfer_only_links");
        let folder = root.join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let outside = root.join("outside.txt");
        std::fs::write(&outside, b"unselected contents").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, folder.join("shortcut")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&outside, folder.join("shortcut")).unwrap();

        assert!(get_recursive_files(&get_string(&folder), true).unwrap().is_empty());
        let empty = get_empty_dirs_recursive(&get_string(&folder), true).unwrap();
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].path, get_string(&folder));
        assert!(empty[0].entries.is_empty());
    }

    #[test]
    fn transfer_applies_hidden_selection_to_files_and_empty_folders() {
        let root = TestTempDir::new("subnetdesk_transfer_hidden_entries");
        std::fs::create_dir(&root.path).unwrap();
        std::fs::write(root.join("visible.txt"), b"visible").unwrap();
        let hidden_file = root.join(".hidden.txt");
        let hidden_dir = root.join(".empty");
        std::fs::write(&hidden_file, b"hidden").unwrap();
        std::fs::create_dir(&hidden_dir).unwrap();
        #[cfg(windows)]
        for path in [&hidden_file, &hidden_dir] {
            let wide = path
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>();
            unsafe {
                use winapi::um::{fileapi::SetFileAttributesW, winnt::FILE_ATTRIBUTE_HIDDEN};
                assert_ne!(SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN), 0);
            }
        }

        let path = get_string(&root.path);
        let visible = get_recursive_files(&path, false).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].name, "visible.txt");
        assert!(get_empty_dirs_recursive(&path, false).unwrap().is_empty());

        let all = get_recursive_files(&path, true).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|entry| entry.name == ".hidden.txt"));
        let empty = get_empty_dirs_recursive(&path, true).unwrap();
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].path, get_string(&hidden_dir));
    }

    #[cfg(unix)]
    fn create_fifo(path: &Path) {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    #[cfg(unix)]
    #[test]
    fn recursive_transfer_reports_a_named_pipe() {
        let root = TestTempDir::new("subnetdesk_transfer_fifo");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("file.txt"), b"regular contents").unwrap();
        create_fifo(&nested.join("events.fifo"));

        let path = get_string(&root.path);
        let inventory = get_recursive_files(&path, true).unwrap();
        assert!(inventory
            .iter()
            .any(|entry| entry.name == "nested/events.fifo"));
        let transfer = TransferJob::new_read(
            321,
            JobType::Generic,
            "destination".to_owned(),
            DataSource::FilePath(root.path.clone()),
            0,
            true,
            false,
            true,
        );
        for error in [
            transfer.expect_err("the named pipe must stop the transfer"),
            get_empty_dirs_recursive(&path, true).unwrap_err(),
        ] {
            assert_err_contains(error, "events.fifo: not a regular file or directory");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transfer_rejects_a_source_replaced_by_a_named_pipe() {
        use std::os::unix::fs::OpenOptionsExt;

        let root = TestTempDir::new("subnetdesk_transfer_replaced_source");
        std::fs::create_dir(&root.path).unwrap();
        let source = root.join("source.txt");
        std::fs::write(&source, []).unwrap();
        let mut job = TransferJob::new_read(
            321,
            JobType::Generic,
            "destination.txt".to_owned(),
            DataSource::FilePath(source.clone()),
            0,
            true,
            false,
            true,
        )
        .unwrap();
        std::fs::remove_file(&source).unwrap();
        create_fifo(&source);
        // Keep the pipe open so a regression fails the assertion without hanging the test.
        let _pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&source)
            .unwrap();

        let error = job.init_data_stream_for_cm().await.unwrap_err();
        assert_err_contains(error, "source.txt: not a regular file");
        assert!(job.data_stream.is_none());
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn transfer_reports_paths_without_unicode_names() {
        use std::ffi::OsString;
        #[cfg(target_os = "linux")]
        use std::os::unix::ffi::OsStringExt;
        #[cfg(windows)]
        use std::os::windows::ffi::OsStringExt;

        #[cfg(target_os = "linux")]
        let name = OsString::from_vec(vec![b'x', 0xff]);
        #[cfg(windows)]
        let name = OsString::from_wide(&[b'x' as u16, 0xd800]);
        let root = TestTempDir::new("subnetdesk_transfer_unicode_names");
        let folder = root.join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let invalid_path = folder.join(&name);
        std::fs::write(&invalid_path, b"cannot encode the name").unwrap();
        std::fs::write(folder.join("visible.txt"), b"visible").unwrap();

        let listed = read_dir(&folder, true).unwrap();
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(listed.entries[0].name, "visible.txt");
        let path = get_string(&folder);
        assert_err_contains(
            get_recursive_files(&path, false).unwrap_err(),
            "name is not valid Unicode",
        );
        assert_err_contains(
            get_empty_dirs_recursive(&path, false).unwrap_err(),
            "name is not valid Unicode",
        );

        #[cfg(target_os = "linux")]
        std::fs::rename(
            &invalid_path,
            folder.join(OsString::from_vec(vec![b'.', 0xff])),
        )
        .unwrap();
        #[cfg(windows)]
        {
            use winapi::um::{fileapi::SetFileAttributesW, winnt::FILE_ATTRIBUTE_HIDDEN};
            let wide = invalid_path
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>();
            assert_ne!(
                unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN) },
                0
            );
        }
        let visible = get_recursive_files(&path, false).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].name, "visible.txt");
        assert!(get_empty_dirs_recursive(&path, false).unwrap().is_empty());
        assert_err_contains(
            get_recursive_files(&path, true).unwrap_err(),
            "name is not valid Unicode",
        );
    }

    #[cfg(unix)]
    #[test]
    fn recursive_transfer_fails_when_a_selected_subdirectory_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;

        let root = TestTempDir::new("subnetdesk_transfer_unreadable_directory");
        let blocked = root.join(".restricted");
        fs::create_dir_all(&blocked).unwrap();
        fs::write(root.join("visible.txt"), b"visible").unwrap();
        fs::write(blocked.join("draft.txt"), b"draft").unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
        let can_read = fs::read_dir(&blocked).is_ok();
        let root_path = get_string(&root.path);
        let files = get_recursive_files(&root_path, true);
        let empty_dirs = get_empty_dirs_recursive(&root_path, true);
        let visible = get_recursive_files(&root_path, false);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();

        // Privileged test users may be allowed to list the directory anyway.
        if !can_read {
            assert!(format!("{:#}", files.unwrap_err()).contains(".restricted"));
            assert!(format!("{:#}", empty_dirs.unwrap_err()).contains(".restricted"));
        }
        let visible = visible.unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].name, "visible.txt");
    }

    fn new_file_entry(name: &str) -> FileEntry {
        sized_file_entry(name, 0)
    }

    fn sized_file_entry(name: &str, size: u64) -> FileEntry {
        FileEntry {
            name: name.to_owned(),
            size,
            ..Default::default()
        }
    }

    fn new_validation_job(id: i32) -> TransferJob {
        TransferJob::new_write(
            id,
            JobType::Generic,
            "/fake/remote".to_string(),
            DataSource::FilePath(std::env::temp_dir().join(format!("rustdesk_validation_{id}"))),
            0,
            false,
            true,
            false,
        )
    }

    fn new_write_job(id: i32, download_dir: PathBuf, name: &str) -> ResultType<TransferJob> {
        new_sized_write_job(id, download_dir, name, 0)
    }

    fn new_sized_write_job(
        id: i32,
        download_dir: PathBuf,
        name: &str,
        size: u64,
    ) -> ResultType<TransferJob> {
        let job = TransferJob::new_write(
            id,
            JobType::Generic,
            "/fake/remote".to_string(),
            DataSource::FilePath(download_dir),
            0,
            false,
            true,
            false,
        )
        .with_files(vec![sized_file_entry(name, size)])?;
        Ok(job)
    }

    #[tokio::test]
    async fn upload_checkpoint_waits_for_each_committed_file_and_the_final_result() {
        let directory = TestTempDir::new("subnetdesk_upload_checkpoint");
        std::fs::create_dir_all(&directory.path).unwrap();
        std::fs::write(directory.join("first.txt"), b"first").unwrap();
        std::fs::write(directory.join("second.txt"), b"second").unwrap();
        let mut job = TransferJob::new_read(
            325,
            JobType::Generic,
            "destination".to_owned(),
            DataSource::FilePath(directory.path.clone()),
            0,
            false,
            false,
            false,
        )
        .unwrap();
        job.track_upload();
        let manifest = job.gen_meta().upload_manifest.unwrap();
        let mut jobs = vec![job];

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(address).await.unwrap();
        let (accepted, client_address) = listener.accept().await.unwrap();
        let mut sender = Stream::from(client, address);
        let mut receiver = Stream::from(accepted, client_address);
        for expected in [0, 0, 1, 1] {
            handle_read_jobs(&mut jobs, &mut sender).await.unwrap();
            let bytes = receiver.next().await.unwrap().unwrap();
            let packet =
                <Message as hbb_common::protobuf::Message>::parse_from_bytes(&bytes).unwrap();
            assert!(packet.file_response().has_block());
            assert_eq!(packet.file_response().block().file_num, expected);
        }
        assert_eq!(jobs[0].file_num(), 2);
        assert_eq!(jobs[0].gen_meta().file_num, 0);
        jobs[0].acknowledge_uploaded_file(0);
        assert_eq!(jobs[0].gen_meta().file_num, 1);
        jobs[0].acknowledge_uploaded_file(2);
        assert_eq!(jobs[0].gen_meta().file_num, 1);

        handle_read_jobs(&mut jobs, &mut sender).await.unwrap();
        let bytes = receiver.next().await.unwrap().unwrap();
        let packet = <Message as hbb_common::protobuf::Message>::parse_from_bytes(&bytes).unwrap();
        assert_eq!(packet.file_response().done().file_num, 2);
        assert!(!jobs[0].needs_send_processing());
        assert_eq!(jobs[0].gen_meta().file_num, 1);
        jobs[0].acknowledge_uploaded_file(1);
        assert_eq!(jobs[0].gen_meta().file_num, 2);
        assert!(!jobs[0].received_upload_result(1));
        assert!(jobs[0].received_upload_result(2));
        assert_eq!(
            jobs[0].gen_meta().upload_manifest.as_deref(),
            Some(manifest.as_str())
        );
        jobs[0].files.reverse();
        assert_ne!(jobs[0].upload_manifest(), manifest);
    }

    #[tokio::test]
    async fn a_source_truncated_during_transfer_fails_without_sending_done() {
        let dir = TestTempDir::new("rustdesk_truncated_source");
        std::fs::create_dir_all(&dir.path).unwrap();
        let source = dir.join("source.txt");
        std::fs::write(&source, vec![b'a'; 256 * 1024]).unwrap();
        let mut jobs = vec![TransferJob::new_read(
            319,
            JobType::Generic,
            "destination.txt".to_owned(),
            DataSource::FilePath(source.clone()),
            0,
            false,
            false,
            false,
        )
        .unwrap()];

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(address).await.unwrap();
        let (accepted, client_address) = listener.accept().await.unwrap();
        let mut sender = Stream::from(client, address);
        let mut receiver = Stream::from(accepted, client_address);
        handle_read_jobs(&mut jobs, &mut sender).await.unwrap();
        let bytes = receiver.next().await.unwrap().unwrap();
        let first = <Message as hbb_common::protobuf::Message>::parse_from_bytes(&bytes).unwrap();
        assert!(first.file_response().has_block());
        assert!(!first.file_response().block().data.is_empty());
        let destination = dir.join("destination.txt");
        std::fs::write(&destination, b"previous contents").unwrap();
        let mut download = new_write_job(319, destination.clone(), "").unwrap();
        download
            .write(first.file_response().block().clone())
            .await
            .unwrap();
        let Some(DataStream::FileStream(file)) = download.data_stream.as_mut() else {
            panic!("expected the partial download file to be open");
        };
        file.flush().await.unwrap();

        std::fs::OpenOptions::new()
            .write(true)
            .open(&source)
            .unwrap()
            .set_len(32)
            .unwrap();
        let log = handle_read_jobs(&mut jobs, &mut sender).await.unwrap();
        let bytes = receiver.next().await.unwrap().unwrap();
        let next = <Message as hbb_common::protobuf::Message>::parse_from_bytes(&bytes).unwrap();
        assert!(next.file_response().has_error());
        assert!(next.file_response().error().error.contains("size changed"));
        assert_eq!(next.file_response().error().file_num, 0);
        assert!(jobs.is_empty());
        drop(download);
        assert_eq!(std::fs::read(&destination).unwrap(), b"previous contents");
        assert_eq!(
            std::fs::metadata(dir.join("destination.txt.download"))
                .unwrap()
                .len(),
            128 * 1024
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&log).unwrap()["done"],
            false
        );
    }

    #[tokio::test]
    async fn source_size_check_counts_bytes_before_the_resume_offset() {
        let dir = TestTempDir::new("rustdesk_read_resume");
        std::fs::create_dir_all(&dir.path).unwrap();
        let source = dir.join("source.txt");
        std::fs::write(&source, b"abcdef").unwrap();
        let mut job = TransferJob::new_read(
            320,
            JobType::Generic,
            "destination.txt".to_owned(),
            DataSource::FilePath(source),
            0,
            false,
            false,
            true,
        )
        .unwrap();
        assert_eq!(job.init_data_stream_for_cm().await.unwrap().unwrap().1, 6);
        job.confirm(&FileTransferSendConfirmRequest {
            id: 320,
            file_num: 0,
            union: Some(file_transfer_send_confirm_request::Union::OffsetBlk(3)),
            ..Default::default()
        })
        .await;
        let block = job.read().await.unwrap().unwrap();
        assert_eq!(&block.data[..], b"def");
        assert!(job.read().await.unwrap().unwrap().data.is_empty());
        assert!(job.init_data_stream_for_cm().await.unwrap().is_none());
        assert!(job.read().await.unwrap().is_none());
        assert!(job.job_completed());
    }

    #[tokio::test]
    async fn resumed_sender_reads_the_source_even_with_staging_files_beside_it() {
        let dir = TestTempDir::new("subnetdesk_resume_source");
        fs::create_dir_all(&dir.path).unwrap();
        let source = dir.join("source.txt");
        fs::write(&source, b"abcdef").unwrap();
        fs::write(dir.join("source.txt.download"), b"other transfer").unwrap();
        fs::write(dir.join("source.txt.digest"), b"{}").unwrap();
        let mut job = TransferJob::new_read(
            321,
            JobType::Generic,
            "destination.txt".to_owned(),
            DataSource::FilePath(source),
            0,
            false,
            false,
            true,
        )
        .unwrap();
        job.init_data_stream_for_cm().await.unwrap();
        let mut confirmation = FileTransferSendConfirmRequest {
            id: job.id(),
            ..Default::default()
        };
        confirmation.set_offset_blk(3);
        assert!(job.confirm(&confirmation).await);
        let block = job.read().await.unwrap().unwrap();
        assert_eq!(&block.data[..], b"def");
        assert_eq!(
            fs::read(dir.join("source.txt.download")).unwrap(),
            b"other transfer"
        );
    }

    #[tokio::test]
    async fn resume_refuses_to_publish_a_shortened_staging_file() {
        let dir = TestTempDir::new("subnetdesk_resume_changed");
        fs::create_dir_all(&dir.path).unwrap();
        let destination = dir.join("file.txt");
        let staging = dir.join("file.txt.download");
        fs::write(&destination, b"previous contents").unwrap();
        fs::write(&staging, b"abcd").unwrap();
        fs::write(dir.join("file.txt.digest"), b"{\"size\":10,\"modified\":1}").unwrap();
        let mut job = new_sized_write_job(322, dir.path.clone(), "file.txt", 10).unwrap();
        job.set_digest(10, 1);
        let digest = FileTransferDigest {
            id: job.id(),
            file_size: 10,
            last_modified: 1,
            ..Default::default()
        };
        let DigestCheckResult::NeedConfirm(resume) =
            is_write_need_confirmation(true, &get_string(&destination), &digest).unwrap()
        else {
            panic!("expected a resumable offset");
        };
        assert_eq!(resume.transferred_size, 4);
        fs::write(&staging, b"ab").unwrap();

        let mut confirmation = FileTransferSendConfirmRequest {
            id: job.id(),
            ..Default::default()
        };
        confirmation.set_offset_blk(resume.transferred_size as u32);
        let confirmed = job.confirm(&confirmation).await;
        let block = FileTransferBlock {
            id: job.id(),
            data: b"efghij".to_vec().into(),
            ..Default::default()
        };
        let written = job.write(block).await;
        let finished = job.finish_write().await;
        assert_eq!(fs::read(&destination).unwrap(), b"previous contents");
        assert_eq!(fs::read(&staging).unwrap(), b"ab");
        assert!(!confirmed);
        assert_err_contains(written.unwrap_err(), "offset 4");
        assert_err_contains(finished.unwrap_err(), "offset 4");
        drop(job);

        let mut retry = new_sized_write_job(322, dir.path.clone(), "file.txt", 10).unwrap();
        retry.set_digest(10, 1);
        let DigestCheckResult::NeedConfirm(resume) =
            is_write_need_confirmation(true, &get_string(&destination), &digest).unwrap()
        else {
            panic!("expected a new resumable offset");
        };
        assert_eq!(resume.transferred_size, 2);
        confirmation.set_offset_blk(resume.transferred_size as u32);
        assert!(retry.confirm(&confirmation).await);
        retry
            .write(FileTransferBlock {
                id: retry.id(),
                data: b"cdefghij".to_vec().into(),
                ..Default::default()
            })
            .await
            .unwrap();
        retry.finish_write().await.unwrap();
        assert_eq!(fs::read(destination).unwrap(), b"abcdefghij");
        assert!(!staging.exists());
    }

    #[tokio::test]
    async fn resume_rejects_a_checkpoint_replaced_after_the_offset_was_chosen() {
        let dir = TestTempDir::new("subnetdesk_resume_replaced");
        fs::create_dir_all(&dir.path).unwrap();
        let destination = dir.join("file.txt");
        let staging = dir.join("file.txt.download");
        let sidecar = dir.join("file.txt.digest");
        fs::write(&destination, b"previous contents").unwrap();
        fs::write(&staging, b"abcd").unwrap();
        fs::write(&sidecar, br#"{"size":10,"modified":1}"#).unwrap();
        let mut job = new_sized_write_job(326, dir.path.clone(), "file.txt", 10).unwrap();
        job.is_resume = true;
        job.set_digest(10, 1);
        let digest = FileTransferDigest {
            id: job.id(),
            file_size: 10,
            last_modified: 1,
            ..Default::default()
        };
        let DigestCheckResult::NeedConfirm(resume) =
            is_write_need_confirmation(true, &get_string(&destination), &digest).unwrap()
        else {
            panic!("expected a resumable offset");
        };
        assert_eq!(resume.transferred_size, 4);

        // Another transfer has stored a different revision of the same size.
        fs::write(&staging, b"WXYZ").unwrap();
        let replacement = br#"{"size":10,"modified":2}"#;
        fs::write(&sidecar, replacement).unwrap();
        let mut confirmation = FileTransferSendConfirmRequest {
            id: job.id(),
            ..Default::default()
        };
        confirmation.set_offset_blk(resume.transferred_size as u32);
        assert!(!job.confirm(&confirmation).await);
        assert_err_contains(
            job.write(FileTransferBlock {
                id: job.id(),
                data: b"efghij".to_vec().into(),
                ..Default::default()
            })
            .await
            .unwrap_err(),
            "digest changed",
        );
        assert_err_contains(job.finish_write().await.unwrap_err(), "digest changed");
        assert_eq!(fs::read(&destination).unwrap(), b"previous contents");
        assert_eq!(fs::read(&staging).unwrap(), b"WXYZ");
        assert_eq!(fs::read(sidecar).unwrap(), replacement);
        drop(job);

        let mut retry = new_sized_write_job(326, dir.path.clone(), "file.txt", 10).unwrap();
        retry.set_digest(10, 2);
        assert!(retry.confirm(&confirmation).await);
        retry
            .write(FileTransferBlock {
                id: retry.id(),
                data: b"123456".to_vec().into(),
                ..Default::default()
            })
            .await
            .unwrap();
        retry.finish_write().await.unwrap();
        assert_eq!(fs::read(destination).unwrap(), b"WXYZ123456");
    }

    fn assert_err_contains(err: anyhow::Error, expected: &str) {
        assert!(
            err.to_string().contains(expected),
            "expected error containing '{}', got: {}",
            expected,
            err
        );
    }

    #[tokio::test]
    async fn simultaneous_receivers_cannot_share_a_download_destination() {
        let directory = TestTempDir::new("subnetdesk_parallel_receive");
        std::fs::create_dir_all(&directory.path).unwrap();
        let mut first = new_sized_write_job(310, directory.path.clone(), "file.txt", 14).unwrap();
        first
            .write(FileTransferBlock {
                id: first.id(),
                data: b"first transfer".to_vec().into(),
                ..Default::default()
            })
            .await
            .unwrap();

        for name in [
            "file.txt",
            "file.txt.download",
            "file.txt.digest",
            "file.txt/nested",
        ] {
            let error = new_write_job(310, directory.path.clone(), name).unwrap_err();
            assert_err_contains(error, "Transfer destination conflict");
        }
        #[cfg(windows)]
        assert_err_contains(
            new_write_job(310, directory.path.clone(), "FILE.TXT").unwrap_err(),
            "Transfer destination conflict",
        );
        let unrelated = new_write_job(310, directory.path.clone(), "other.txt").unwrap();
        first.finish_write().await.unwrap();
        drop(first);
        let retry = new_write_job(310, directory.path.clone(), "file.txt").unwrap();
        assert_eq!(
            std::fs::read(directory.join("file.txt")).unwrap(),
            b"first transfer"
        );
        drop((unrelated, retry));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_receivers_distinguish_unicode_names_using_filesystem_casing() {
        let directory = TestTempDir::new("subnetdesk_windows_filenames");
        fs::create_dir_all(&directory.path).unwrap();
        let mut ordinary =
            new_sized_write_job(330, directory.path.clone(), "k-notes.txt", 5).unwrap();
        let mut kelvin =
            new_sized_write_job(331, directory.path.clone(), "K-notes.txt", 6).unwrap();
        let accented = new_write_job(332, directory.path.clone(), "résumé.txt").unwrap();
        assert_err_contains(
            new_write_job(333, directory.path.clone(), "RÉSUMÉ.txt").unwrap_err(),
            "Transfer destination conflict",
        );

        for (job, contents) in [
            (&mut ordinary, b"first".as_slice()),
            (&mut kelvin, b"second".as_slice()),
        ] {
            job.write(FileTransferBlock {
                id: job.id(),
                data: contents.to_vec().into(),
                ..Default::default()
            })
            .await
            .unwrap();
            job.finish_write().await.unwrap();
        }
        assert_eq!(fs::read(directory.join("k-notes.txt")).unwrap(), b"first");
        assert_eq!(
            fs::read(directory.join("K-notes.txt")).unwrap(),
            b"second"
        );
        drop(accented);
    }

    #[tokio::test]
    async fn receiving_preserves_unrelated_files_with_staging_suffixes() {
        for names in [
            vec!["report.txt.download"],
            vec!["report.txt.digest"],
            vec!["report.txt.download", "report.txt.digest"],
        ] {
            let directory = TestTempDir::new("subnetdesk_staging_collision");
            fs::create_dir_all(&directory.path).unwrap();
            for name in &names {
                fs::write(directory.join(name), b"Existing user file").unwrap();
            }
            let mut job =
                new_sized_write_job(322, directory.path.clone(), "report.txt", 3).unwrap();
            let result = job
                .write(FileTransferBlock {
                    id: job.id(),
                    data: b"new".to_vec().into(),
                    ..Default::default()
                })
                .await;
            assert_err_contains(result.unwrap_err(), "Transfer destination conflict");
            job.remove_download_file();
            assert!(!directory.join("report.txt").exists());
            for name in names {
                assert_eq!(
                    fs::read(directory.join(name)).unwrap(),
                    b"Existing user file"
                );
            }
        }
    }

    #[test]
    fn cancelling_before_any_file_data_preserves_existing_sidecars() {
        let directory = TestTempDir::new("subnetdesk_cancel_before_file");
        fs::create_dir_all(&directory.path).unwrap();
        let existing = directory.join("report.txt.download");
        fs::write(&existing, b"Existing user file").unwrap();
        let mut job = new_sized_write_job(323, directory.path.clone(), "report.txt", 3).unwrap();
        job.remove_download_file();
        assert_eq!(fs::read(existing).unwrap(), b"Existing user file");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn cancelling_preserves_resume_files_if_windows_denies_deletion() {
        use std::os::windows::fs::OpenOptionsExt;
        use winapi::um::winnt::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        for blocked in [None, Some("download"), Some("digest")] {
            let directory = TestTempDir::new("subnetdesk_cancel_sharing");
            let mut job =
                new_sized_write_job(324, directory.path.clone(), "report.txt", 8).unwrap();
            job.set_digest(8, 1);
            job.write(FileTransferBlock {
                id: job.id(),
                data: b"abc".to_vec().into(),
                ..Default::default()
            })
            .await
            .unwrap();
            let blocker = blocked.map(|suffix| {
                fs::OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .open(directory.join(&format!("report.txt.{suffix}")))
                    .unwrap()
            });
            job.remove_download_file();
            drop(job);
            drop(blocker);

            assert!(!directory.join("report.txt").exists());
            assert_eq!(
                directory.join("report.txt.download").exists(),
                blocked.is_some()
            );
            assert_eq!(
                directory.join("report.txt.digest").exists(),
                blocked.is_some()
            );
        }
    }

    #[tokio::test]
    async fn restarting_from_zero_keeps_unfinished_data_out_of_the_destination() {
        let directory = TestTempDir::new("subnetdesk_restart_transfer");
        std::fs::create_dir_all(&directory.path).unwrap();
        let path = directory.join("file.txt");
        std::fs::write(&path, b"existing destination").unwrap();
        std::fs::write(directory.join("file.txt.download"), b"partial earlier transfer").unwrap();
        std::fs::write(
            directory.join("file.txt.digest"),
            b"{\"size\":64,\"modified\":1}",
        )
        .unwrap();
        let mut job = new_sized_write_job(303, directory.path.clone(), "file.txt", 8).unwrap();
        let mut confirmation = FileTransferSendConfirmRequest {
            id: job.id(),
            file_num: 0,
            ..Default::default()
        };
        confirmation.set_offset_blk(0);
        assert!(job.confirm(&confirmation).await);

        job.write(FileTransferBlock {
            id: job.id(),
            file_num: 0,
            data: b"new data".to_vec().into(),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"existing destination");
        job.finish_write().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new data");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn failed_restart_preserves_the_digest_of_the_existing_partial() {
        use std::{
            os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
            ptr,
        };
        use winapi::{
            shared::winerror::ERROR_USER_MAPPED_FILE,
            um::{
                memoryapi::{CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_READ},
                winnt::PAGE_READONLY,
            },
        };

        let directory = TestTempDir::new("subnetdesk_restart_mapped_file");
        fs::create_dir_all(&directory.path).unwrap();
        let download = directory.join("file.txt.download");
        let digest = directory.join("file.txt.digest");
        let old_digest = br#"{"size":9,"modified":1}"#;
        fs::write(&download, b"old").unwrap();
        fs::write(&digest, old_digest).unwrap();
        let partial = fs::File::open(&download).unwrap();
        let mapping = unsafe {
            CreateFileMappingW(
                partial.as_raw_handle().cast(),
                ptr::null_mut(),
                PAGE_READONLY,
                0,
                0,
                ptr::null(),
            )
        };
        assert!(!mapping.is_null());
        let mapping = unsafe { OwnedHandle::from_raw_handle(mapping.cast()) };
        let view = unsafe { MapViewOfFile(mapping.as_raw_handle().cast(), FILE_MAP_READ, 0, 0, 0) };
        assert!(!view.is_null());

        let result = prepare_download(
            &directory.join("file.txt"),
            &FileDigest {
                size: 9,
                modified: 2,
            },
        )
        .await;
        assert_ne!(unsafe { UnmapViewOfFile(view) }, 0);
        let error = result.unwrap_err();
        assert_eq!(
            error
                .root_cause()
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(ERROR_USER_MAPPED_FILE as i32),
        );
        assert_eq!(fs::read(&download).unwrap(), b"old");
        assert_eq!(fs::read(&digest).unwrap(), old_digest);
    }

    #[tokio::test]
    async fn a_wrong_size_download_cannot_replace_the_destination() {
        for expected in [0, 10] {
            let directory = TestTempDir::new("subnetdesk_wrong_download_size");
            std::fs::create_dir_all(&directory.path).unwrap();
            let target = directory.join("file.txt");
            std::fs::write(&target, b"original destination").unwrap();
            let mut job =
                new_sized_write_job(320, directory.path.clone(), "file.txt", expected).unwrap();
            job.write(FileTransferBlock {
                id: job.id(),
                data: b"part".to_vec().into(),
                ..Default::default()
            })
            .await
            .unwrap();

            assert_err_contains(job.finish_write().await.unwrap_err(), "expected");
            assert_eq!(std::fs::read(&target).unwrap(), b"original destination");
            assert_eq!(
                std::fs::read(directory.join("file.txt.download")).unwrap(),
                b"part"
            );
            assert!(directory.join("file.txt.digest").exists());
        }
    }

    #[tokio::test]
    async fn completed_file_survives_an_interrupted_batch() {
        let directory = TestTempDir::new("subnetdesk_interrupted_receive_batch");
        std::fs::create_dir_all(&directory.path).unwrap();
        let files = vec![
            sized_file_entry("first.txt", 5),
            sized_file_entry("second.txt", 6),
            sized_file_entry("empty.txt", 0),
        ];
        let receive = |file_num| {
            TransferJob::new_write(
                324,
                JobType::Generic,
                String::new(),
                DataSource::FilePath(directory.path.clone()),
                file_num,
                false,
                true,
                true,
            )
            .with_files(files.clone())
            .unwrap()
        };
        let block = |file_num, data: &[u8]| FileTransferBlock {
            id: 324,
            file_num,
            data: data.to_vec().into(),
            ..Default::default()
        };
        let mut job = receive(0);
        job.write(block(0, b"first")).await.unwrap();
        assert!(!directory.join("first.txt").exists());
        job.write(block(0, b"")).await.unwrap();
        let checkpoint = job.gen_meta().file_num;
        assert_eq!(checkpoint, 1);
        assert_eq!(
            std::fs::read(directory.join("first.txt")).unwrap(),
            b"first"
        );

        job.set_digest(6, 1);
        job.write(block(1, b"sec")).await.unwrap();
        let Some(DataStream::FileStream(file)) = job.data_stream.as_mut() else {
            panic!("expected the partial download file to be open");
        };
        file.flush().await.unwrap();
        assert_eq!(job.gen_meta().file_num, checkpoint);
        drop(job);
        assert!(!directory.join("first.txt.download").exists());
        assert!(!directory.join("second.txt").exists());
        assert_eq!(
            std::fs::read(directory.join("second.txt.download")).unwrap(),
            b"sec"
        );

        let mut resumed = receive(checkpoint);
        resumed.is_resume = true;
        resumed.set_digest(6, 1);
        resumed.set_finished_size_on_resume();
        let mut confirmation = FileTransferSendConfirmRequest {
            id: resumed.id(),
            file_num: checkpoint,
            ..Default::default()
        };
        confirmation.set_offset_blk(3);
        assert!(resumed.confirm(&confirmation).await);
        resumed.write(block(1, b"ond")).await.unwrap();
        resumed.write(block(1, b"")).await.unwrap();
        resumed.write(block(2, b"")).await.unwrap();
        resumed.finish_write().await.unwrap();
        assert_eq!(resumed.finished_size(), 11);
        assert_eq!(resumed.gen_meta().file_num, 3);
        assert_eq!(
            std::fs::read(directory.join("first.txt")).unwrap(),
            b"first"
        );
        assert_eq!(
            std::fs::read(directory.join("second.txt")).unwrap(),
            b"second"
        );
        assert_eq!(
            std::fs::metadata(directory.join("empty.txt")).unwrap().len(),
            0
        );
    }

    #[tokio::test]
    async fn failed_file_in_a_batch_cannot_be_finalized_by_a_later_done() {
        let directory = TestTempDir::new("subnetdesk_failed_file_batch");
        let first = directory.join("first.txt");
        std::fs::create_dir_all(&first).unwrap();
        let mut job = TransferJob::new_write(
            304,
            JobType::Generic,
            String::new(),
            DataSource::FilePath(directory.path.clone()),
            0,
            false,
            false,
            true,
        )
        .with_files(vec![
            sized_file_entry("first.txt", 10),
            sized_file_entry("second.txt", 11),
        ])
        .unwrap();
        job.write(FileTransferBlock {
            id: job.id(),
            data: b"first file".to_vec().into(),
            ..Default::default()
        })
        .await
        .unwrap();

        let next = FileTransferBlock {
            id: job.id(),
            file_num: 1,
            data: b"second file".to_vec().into(),
            ..Default::default()
        };
        assert_err_contains(job.write(next.clone()).await.unwrap_err(), "first.txt");
        std::fs::remove_dir(&first).unwrap();
        assert_err_contains(job.write(next).await.unwrap_err(), "first.txt");
        assert_err_contains(job.finish_write().await.unwrap_err(), "first.txt");
        assert!(!first.exists());
        assert!(!directory.join("second.txt.download").exists());
        assert_eq!(std::fs::read(directory.join("first.txt.download")).unwrap(), b"first file");
        assert!(directory.join("first.txt.digest").exists());
    }

    #[tokio::test]
    async fn resumed_transfer_preserves_existing_bytes() {
        for compressed in [false, true] {
            let directory = TestTempDir::new("subnetdesk_resume");
            std::fs::create_dir_all(&directory.path).unwrap();
            let prefix = b"already received ";
            let suffix = b"remaining file contents";
            let size = (prefix.len() + suffix.len()) as u64;
            std::fs::write(directory.join("file.txt.download"), prefix).unwrap();
            std::fs::write(
                directory.join("file.txt.digest"),
                json!(FileDigest { size, modified: 1 }).to_string(),
            )
            .unwrap();
            let mut job = new_sized_write_job(302, directory.path.clone(), "file.txt", size).unwrap();
            job.set_digest(size, 1);
            let mut confirmation = FileTransferSendConfirmRequest {
                id: job.id(),
                file_num: 0,
                ..Default::default()
            };
            confirmation.set_offset_blk(prefix.len() as u32);
            assert!(job.confirm(&confirmation).await);
            job.write(FileTransferBlock {
                id: job.id(),
                file_num: 0,
                compressed,
                data: if compressed {
                    compress(suffix)
                } else {
                    suffix.to_vec()
                }
                .into(),
                ..Default::default()
            })
            .await
            .unwrap();
            assert_eq!(job.finished_size, (prefix.len() + suffix.len()) as u64);
            job.finish_write().await.unwrap();
            assert_eq!(
                std::fs::read(directory.join("file.txt")).unwrap(),
                [prefix.as_slice(), suffix.as_slice()].concat()
            );
            assert!(!directory.join("file.txt.download").exists());
            assert!(!directory.join("file.txt.digest").exists());
        }
    }

    #[test]
    fn oversized_staging_file_is_not_offered_for_resume() {
        let directory = TestTempDir::new("subnetdesk_oversized_resume");
        std::fs::create_dir_all(&directory.path).unwrap();
        let path = directory.join("file.txt");
        std::fs::write(directory.join("file.txt.download"), b"too many bytes").unwrap();
        std::fs::write(
            directory.join("file.txt.digest"),
            json!(FileDigest { size: 4, modified: 42 }).to_string(),
        )
        .unwrap();
        let digest = FileTransferDigest {
            file_size: 4,
            last_modified: 42,
            ..Default::default()
        };
        let result = is_write_need_confirmation(true, &get_string(&path), &digest).unwrap();
        assert!(matches!(result, DigestCheckResult::NoSuchFile));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn large_partial_transfer_resumes_at_the_wire_offset_limit() {
        verify_large_partial_transfer(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn large_partial_transfer_resumes_at_the_exact_negotiated_offset() {
        verify_large_partial_transfer(true).await;
    }

    #[cfg(unix)]
    async fn verify_large_partial_transfer(supports_large_resume_offset: bool) {
        use protobuf::Message;
        use std::io::{Read, Seek, SeekFrom, Write};

        let directory = TestTempDir::new("subnetdesk_large_resume");
        fs::create_dir_all(&directory.path).unwrap();
        let source = directory.join("source.bin");
        let destination = directory.join("destination.bin");
        let offset_limit = u64::from(u32::MAX);
        let tail = b"last bytes of this file";
        let prefix = &tail[..8];
        let expected_offset = offset_limit + if supports_large_resume_offset {
            prefix.len() as u64
        } else {
            0
        };
        let size = offset_limit + tail.len() as u64;
        let mut file = fs::File::create(&source).unwrap();
        file.seek(SeekFrom::Start(offset_limit)).unwrap();
        file.write_all(tail).unwrap();
        drop(file);

        let mut partial = fs::File::create(directory.join("destination.bin.download")).unwrap();
        partial.seek(SeekFrom::Start(offset_limit)).unwrap();
        partial.write_all(prefix).unwrap();
        drop(partial);
        fs::write(
            directory.join("destination.bin.digest"),
            json!(FileDigest { size, modified: 42 }).to_string(),
        )
        .unwrap();

        let mut receiver =
            new_sized_write_job(323, directory.path.clone(), "destination.bin", size).unwrap();
        receiver.set_digest(size, 42);
        let digest = FileTransferDigest {
            id: receiver.id(),
            file_size: size,
            last_modified: 42,
            supports_large_resume_offset,
            ..Default::default()
        };
        let DigestCheckResult::NeedConfirm(resume) =
            is_write_need_confirmation(true, &get_string(&destination), &digest).unwrap()
        else {
            panic!("expected a resume offset");
        };
        assert_eq!(resume.transferred_size, expected_offset);
        assert_eq!(
            resume.supports_large_resume_offset,
            supports_large_resume_offset
        );

        let mut sender = TransferJob::new_read(
            receiver.id(),
            JobType::Generic,
            "destination.bin".to_owned(),
            DataSource::FilePath(source),
            0,
            false,
            false,
            true,
        )
        .unwrap();
        sender.init_data_stream_for_cm().await.unwrap();
        let confirmation = file_confirmation(
            receiver.id(),
            0,
            true,
            resume.transferred_size,
            resume.supports_large_resume_offset,
        );
        let bytes = confirmation.write_to_bytes().unwrap();
        let confirmation = FileTransferSendConfirmRequest::parse_from_bytes(&bytes).unwrap();
        assert_eq!(confirmation.offset_blk(), u32::MAX);
        assert_eq!(
            confirmation.resume_offset_bytes,
            if supports_large_resume_offset {
                expected_offset
            } else {
                0
            }
        );
        assert!(sender.confirm(&confirmation).await);
        assert!(receiver.confirm(&confirmation).await);
        let block = sender.read().await.unwrap().unwrap();
        assert_eq!(
            block.data.as_ref(),
            &tail[(expected_offset - offset_limit) as usize..]
        );
        receiver.write(block).await.unwrap();
        receiver.finish_write().await.unwrap();

        let mut received = fs::File::open(destination).unwrap();
        assert_eq!(received.metadata().unwrap().len(), size);
        received.seek(SeekFrom::Start(offset_limit)).unwrap();
        let mut received_tail = Vec::new();
        received.read_to_end(&mut received_tail).unwrap();
        assert_eq!(received_tail, tail);
    }

    #[test]
    fn resume_offset_handles_larger_checkpoints_from_older_peers() {
        assert_eq!(resume_offset(0), 0);
        assert_eq!(resume_offset(4096), 4096);
        assert_eq!(resume_offset(u64::from(u32::MAX) + 1), u32::MAX);
        assert_eq!(resume_offset(u64::MAX), u32::MAX);
        let confirmation = file_confirmation(1, 0, true, u64::from(u32::MAX) + 10, false);
        assert_eq!(confirmation.offset_blk(), u32::MAX);
        assert_eq!(confirmation.resume_offset_bytes, 0);
    }

    #[test]
    fn path_traversal_e2e_write_rejects_relative_escape() {
        let tmp_root = TestTempDir::new("rustdesk_e2e_relative");
        let downloads = tmp_root.join("downloads");
        std::fs::create_dir_all(&downloads).expect("create downloads dir");

        let err = new_write_job(1, downloads, "../traversal_proof.txt")
            .expect_err("relative path traversal must be rejected");
        assert_err_contains(err, "path traversal");
        assert!(!tmp_root.join("traversal_proof.txt").exists());
    }

    #[test]
    fn path_traversal_e2e_write_rejects_absolute_path() {
        let tmp_root = TestTempDir::new("rustdesk_e2e_absolute");
        let downloads = tmp_root.join("downloads");
        let absolute_target = tmp_root.join("fake_ssh").join("authorized_keys");
        std::fs::create_dir_all(&downloads).expect("create downloads dir");

        let err = new_write_job(2, downloads, &absolute_target.to_string_lossy())
            .expect_err("absolute path must be rejected");
        assert_err_contains(err, "absolute path");
        assert!(!absolute_target.exists());
    }

    #[test]
    #[cfg_attr(windows, ignore = "requires symlink privilege to create test symlink")]
    fn path_traversal_e2e_write_rejects_symlink_escape() {
        let tmp_root = TestTempDir::new("rustdesk_e2e_symlink");
        let downloads = tmp_root.join("downloads");
        let outside = tmp_root.join("outside");
        let escaped_target = outside.join("escape.txt");
        std::fs::create_dir_all(&downloads).expect("create downloads dir");
        std::fs::create_dir_all(&outside).expect("create outside dir");

        let symlink_path = downloads.join("link");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside, &symlink_path).expect("create symlink for test");
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::symlink_dir;
            symlink_dir(&outside, &symlink_path).expect("create directory symlink for test");
        }

        let err = new_write_job(3, downloads, "link/escape.txt")
            .expect_err("symlink traversal must be rejected");
        assert_err_contains(err, "symlink");
        assert!(!escaped_target.exists());
    }

    #[test]
    fn set_files_rejects_an_overflowing_total_size() {
        let mut job = new_validation_job(322);
        let error = job
            .set_files(vec![
                sized_file_entry("one.txt", u64::MAX),
                sized_file_entry("two.txt", 1),
            ])
            .unwrap_err();
        assert_err_contains(error, "supported total size");
        assert!(job.files().is_empty());
    }

    #[test]
    fn set_files_allows_single_empty_name_for_single_file_transfer() {
        let mut job = new_validation_job(101);
        assert!(job.set_files(vec![new_file_entry("")]).is_ok());
    }

    #[test]
    fn set_files_rejects_empty_name_in_multi_file_transfer() {
        let mut job = new_validation_job(102);
        let err = job
            .set_files(vec![new_file_entry(""), new_file_entry("ok.txt")])
            .expect_err("empty name in multi-file transfer must be rejected");
        assert_err_contains(err, "empty file name");
    }

    #[test]
    fn set_files_rejects_null_byte_name() {
        let mut job = new_validation_job(103);
        let err = job
            .set_files(vec![new_file_entry("bad\0name.txt")])
            .expect_err("null byte in file name must be rejected");
        assert_err_contains(err, "null bytes");
    }

    #[test]
    fn set_files_rejects_mixed_entries_when_one_is_traversal() {
        let mut job = new_validation_job(104);
        let err = job
            .set_files(vec![
                new_file_entry("safe/file.txt"),
                new_file_entry("../../escape.txt"),
            ])
            .expect_err("any traversal entry must reject the full file list");
        assert_err_contains(err, "path traversal");
    }

    #[cfg(windows)]
    #[test]
    fn set_files_rejects_unc_absolute_path() {
        let mut job = new_validation_job(105);
        let err = job
            .set_files(vec![new_file_entry("\\\\server\\share\\payload.txt")])
            .expect_err("UNC absolute path must be rejected");
        assert_err_contains(err, "absolute path");
    }

    #[cfg(not(windows))]
    #[test]
    fn set_files_allows_backslash_prefixed_name_on_unix() {
        let mut job = new_validation_job(105);
        assert!(job
            .set_files(vec![new_file_entry("\\\\server\\share\\payload.txt")])
            .is_ok());
    }

    #[test]
    fn remove_file_rejects_empty_path() {
        let err = remove_file("").expect_err("empty file path must be rejected");
        assert_err_contains(err, "cannot be empty");
    }

    #[test]
    fn remove_file_rejects_null_byte_path() {
        let err = remove_file("bad\0path").expect_err("null byte path must be rejected");
        assert_err_contains(err, "null bytes");
    }

    #[test]
    fn create_dir_rejects_empty_path() {
        let err = create_dir("").expect_err("empty directory path must be rejected");
        assert_err_contains(err, "cannot be empty");
    }

    #[test]
    fn create_dir_rejects_null_byte_path() {
        let err = create_dir("bad\0path").expect_err("null byte path must be rejected");
        assert_err_contains(err, "null bytes");
    }

    #[test]
    fn rename_file_rejects_invalid_new_name() {
        let tmp_root = TestTempDir::new("rustdesk_rename_invalid");
        let src = tmp_root.join("source.txt");
        std::fs::create_dir_all(&tmp_root.path).expect("create temp dir");
        std::fs::write(&src, b"content").expect("create source file");

        let src_str = src.to_string_lossy().to_string();

        let err_empty =
            rename_file(&src_str, "").expect_err("empty new file name must be rejected");
        assert_err_contains(err_empty, "cannot be empty");

        let err_traversal = rename_file(&src_str, "../escape.txt")
            .expect_err("traversal new file name must be rejected");
        assert_err_contains(err_traversal, "path traversal");

        let err_null = rename_file(&src_str, "bad\0name.txt")
            .expect_err("null byte in new file name must be rejected");
        assert_err_contains(err_null, "null bytes");

        #[cfg(windows)]
        {
            let err_abs = rename_file(&src_str, "C:\\Windows\\Temp\\payload.txt")
                .expect_err("absolute new file name must be rejected");
            assert_err_contains(err_abs, "absolute path");
        }
        #[cfg(not(windows))]
        {
            let err_abs = rename_file(&src_str, "/tmp/payload.txt")
                .expect_err("absolute new file name must be rejected");
            assert_err_contains(err_abs, "absolute path");
        }
    }

    #[test]
    fn rename_file_accepts_valid_new_name() {
        let tmp_root = TestTempDir::new("rustdesk_rename_ok");
        let src = tmp_root.join("rename_src.txt");
        let dst = tmp_root.join("renamed.txt");
        std::fs::create_dir_all(&tmp_root.path).expect("create temp dir");
        std::fs::write(&src, b"content").expect("create source file");

        let src_str = src.to_string_lossy().to_string();
        rename_file(&src_str, "renamed.txt").expect("rename should succeed");

        assert!(!src.exists());
        assert!(dst.exists());
    }

    #[cfg(windows)]
    #[test]
    fn set_files_rejects_windows_drive_absolute_path() {
        let mut job = new_validation_job(106);
        let err = job
            .set_files(vec![new_file_entry("C:\\Windows\\Temp\\payload.txt")])
            .expect_err("drive-letter absolute path must be rejected");
        assert_err_contains(err, "absolute path");
    }

    #[cfg(windows)]
    #[test]
    fn set_files_rejects_windows_verbatim_drive_absolute_path() {
        let mut job = new_validation_job(1061);
        let err = job
            .set_files(vec![new_file_entry(r"\\?\C:\Windows\Temp\x.txt")])
            .expect_err("verbatim drive absolute path must be rejected");
        assert_err_contains(err, "absolute path");
    }
}
