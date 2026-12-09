use base::message_proto::{FileDragOutBlock, FileDragOutFile, FileDragOutOffer};
use hbb_common::{anyhow::Context, bail, ResultType};
use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io::Read,
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};
use winapi::um::winbase::FILE_FLAG_OPEN_REPARSE_POINT;
use winapi::um::winnt::FILE_ATTRIBUTE_REPARSE_POINT;

const MAX_FILES: u32 = 32;
const BLOCK_SIZE: usize = 512 * 1024;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

extern "C" {
    fn subnetdesk_capture_explorer_drag(paths: *mut u16, capacity: u32, max_files: u32) -> u32;
}

pub(crate) fn enabled() -> bool {
    (option_env!("SUBNETDESK_EXPERIMENTAL_DRAG_OUT") == Some("1")
        || std::env::var_os("SUBNETDESK_EXPERIMENTAL_DRAG_OUT").is_some_and(|value| value == "1"))
        && crate::desktop_runtime::is_host()
}

pub(crate) struct Export {
    pub id: u32,
    files: Vec<ExportFile>,
    last_activity: Instant,
}

struct ExportFile {
    file: Option<File>,
    size: u64,
    offset: u64,
}

impl Export {
    pub fn capture(id: u32, max_files: u32) -> ResultType<(Self, FileDragOutOffer)> {
        static CAPTURE: Mutex<()> = Mutex::new(());
        let _capture = CAPTURE
            .try_lock()
            .ok()
            .context("Explorer drag capture is busy")?;
        let max_files = max_files.clamp(1, MAX_FILES);
        let mut paths = vec![0u16; 65_536];
        // Native code packs NUL-terminated UTF-16 paths into this bounded buffer.
        let count = unsafe {
            subnetdesk_capture_explorer_drag(paths.as_mut_ptr(), paths.len() as u32, max_files)
        };
        if count == 0 || count > max_files {
            bail!("No supported Explorer file selection");
        }

        let mut files = Vec::with_capacity(count as usize);
        let mut offer = FileDragOutOffer::new();
        for path in paths.split(|unit| *unit == 0).take(count as usize) {
            let (file, info) = ExportFile::open(PathBuf::from(OsString::from_wide(path)))?;
            files.push(file);
            offer.files.push(info);
        }
        if files.len() != count as usize {
            bail!("Invalid Explorer file selection");
        }
        if let [file] = offer.files.as_slice() {
            offer.name.clone_from(&file.name);
            offer.size = file.size;
        }
        Ok((
            Self {
                id,
                files,
                last_activity: Instant::now(),
            },
            offer,
        ))
    }

    pub fn expired(&self) -> bool {
        self.last_activity.elapsed() > IDLE_TIMEOUT
    }

    pub fn read(&mut self, file_index: u32, offset: u64) -> ResultType<FileDragOutBlock> {
        if self.expired() {
            bail!("Explorer drag expired");
        }
        let file = self
            .files
            .get_mut(file_index as usize)
            .context("Unknown dragged file")?;
        let data = file.read(offset)?;
        self.last_activity = Instant::now();
        Ok(FileDragOutBlock {
            file_index,
            offset,
            data: data.into(),
            ..Default::default()
        })
    }
}

impl ExportFile {
    fn open(path: PathBuf) -> ResultType<(Self, FileDragOutFile)> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("Explorer drag has no UTF-8 filename")?
            .to_owned();
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || metadata.len() > i64::MAX as u64
        {
            bail!("Explorer drag is not a supported regular file");
        }
        let size = metadata.len();
        Ok((
            Self {
                file: (size > 0).then_some(file),
                size,
                offset: 0,
            },
            FileDragOutFile {
                name,
                size,
                ..Default::default()
            },
        ))
    }

    fn read(&mut self, offset: u64) -> ResultType<Vec<u8>> {
        if offset != self.offset || offset >= self.size {
            bail!("Invalid dragged file offset");
        }
        let mut file = self.file.take().context("Dragged file is closed")?;
        let count = (self.size - offset).min(BLOCK_SIZE as u64) as usize;
        let mut data = vec![0; count];
        file.read_exact(&mut data)?;
        self.offset += count as u64;
        if self.offset < self.size {
            self.file = Some(file);
        }
        Ok(data)
    }
}
