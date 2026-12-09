use crate::{
    ipc::{self, new_listener, Connection, Data, DataPortableService, IPC_TOKEN_LEN},
    platform::set_path_permission,
};
use base::message_proto::{KeyEvent, MouseEvent};
use core::slice;
use hbb_common::{
    allow_err,
    anyhow::anyhow,
    bail, log,
    protobuf::Message,
    tokio::{self, sync::mpsc},
    ResultType,
};
#[cfg(feature = "vram")]
use scrap::AdapterDevice;
use scrap::{Capturer, Frame, TraitCapturer, TraitPixelBuffer};
use std::{
    mem::{align_of, size_of},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use winapi::{
    shared::minwindef::{BOOL, FALSE, TRUE},
    um::{
        wingdi::CCHDEVICENAME,
        winuser::{self, CURSORINFO, PCURSORINFO},
    },
};
use windows::Win32::Storage::FileSystem::{FILE_GENERIC_EXECUTE, FILE_GENERIC_READ};

use super::{video_qos, video_service::CAPTURE_FIRST_FRAME_TIMEOUT};

const SIZE_COUNTER: usize = size_of::<AtomicU32>() * 2;
const FRAME_ALIGN: usize = 64;

const ADDR_IPC_TOKEN: usize = 0;
const ADDR_CURSOR_PARA: usize = ADDR_IPC_TOKEN + IPC_TOKEN_LEN;
const ADDR_CURSOR_COUNTER: usize = ADDR_CURSOR_PARA + size_of::<CURSORINFO>();

const ADDR_CAPTURER_PARA: usize = ADDR_CURSOR_COUNTER + SIZE_COUNTER;
const ADDR_CAPTURE_FRAME_INFO: usize = ADDR_CAPTURER_PARA + size_of::<CapturerPara>();
const ADDR_CAPTURE_WOULDBLOCK: usize = ADDR_CAPTURE_FRAME_INFO + size_of::<FrameInfo>();
const ADDR_CAPTURE_FRAME_COUNTER: usize = ADDR_CAPTURE_WOULDBLOCK + size_of::<i32>();

const _: () = assert!(ADDR_CURSOR_COUNTER % align_of::<AtomicU32>() == 0);
const _: () = assert!(ADDR_CAPTURE_FRAME_COUNTER % align_of::<AtomicU32>() == 0);
const _: () = assert!(ADDR_CAPTURER_PARA % align_of::<CapturerPara>() == 0);
const _: () = assert!(ADDR_CAPTURE_FRAME_INFO % align_of::<FrameInfo>() == 0);

const ADDR_CAPTURE_FRAME: usize =
    (ADDR_CAPTURE_FRAME_COUNTER + SIZE_COUNTER + FRAME_ALIGN - 1) / FRAME_ALIGN * FRAME_ALIGN;
const MIN_RUNTIME_SHMEM_LEN: usize = ADDR_CAPTURE_FRAME + FRAME_ALIGN;

const IPC_SUFFIX: &str = "_portable_service";
pub const SHMEM_NAME: &str = "_portable_service";
pub const SHMEM_ARG_PREFIX: &str = "--portable-service-shmem-name=";
const SHMEM_NAME_MAX_LEN: usize = 64;
const MAX_NACK: usize = 3;
const PORTABLE_SERVICE_STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DXGI_FAIL_TIME: usize = 5;
const CAPTURE_DESKTOP_CHECK_INTERVAL: Duration = Duration::from_millis(250);

#[inline]
fn is_valid_portable_service_shmem_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= SHMEM_NAME_MAX_LEN
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

#[inline]
pub fn portable_service_shmem_arg(name: &str) -> String {
    format!("{SHMEM_ARG_PREFIX}{name}")
}

#[inline]
fn is_valid_portable_service_ipc_token(token: &str) -> bool {
    token.len() == IPC_TOKEN_LEN
        && token
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

#[inline]
fn read_ipc_token_from_shmem(shmem: &SharedMemory) -> Option<String> {
    if shmem.len() < ADDR_IPC_TOKEN + IPC_TOKEN_LEN {
        log::error!(
            "Portable service shared memory too small: len={}, need>={}",
            shmem.len(),
            ADDR_IPC_TOKEN + IPC_TOKEN_LEN
        );
        return None;
    }
    unsafe {
        let ptr = shmem.as_ptr().add(ADDR_IPC_TOKEN);
        let bytes = slice::from_raw_parts(ptr, IPC_TOKEN_LEN);
        let end = bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(IPC_TOKEN_LEN);
        if end == 0 {
            return None;
        }
        let token = std::str::from_utf8(&bytes[..end]).ok()?.to_owned();
        if is_valid_portable_service_ipc_token(&token) {
            Some(token)
        } else {
            None
        }
    }
}

#[inline]
fn validate_runtime_shmem_layout(shmem: &SharedMemory) -> ResultType<()> {
    if shmem.len() < MIN_RUNTIME_SHMEM_LEN {
        bail!(
            "Portable service shared memory too small for runtime layout: len={}, need>={}",
            shmem.len(),
            MIN_RUNTIME_SHMEM_LEN
        );
    }
    Ok(())
}

#[inline]
fn is_valid_capture_frame_length(shmem_len: usize, frame_len: usize) -> bool {
    let frame_capacity = shmem_len.saturating_sub(ADDR_CAPTURE_FRAME);
    frame_len > 0 && frame_len <= frame_capacity
}

#[inline]
fn write_ipc_token_to_shmem(shmem: &SharedMemory, token: &str) -> ResultType<()> {
    if !is_valid_portable_service_ipc_token(token) {
        bail!("Invalid portable service ipc token");
    }
    shmem.write(ADDR_IPC_TOKEN, token.as_bytes());
    Ok(())
}

#[inline]
fn clear_ipc_token_in_shmem(shmem: &SharedMemory) {
    shmem.write(ADDR_IPC_TOKEN, &[0u8; IPC_TOKEN_LEN]);
}

#[inline]
fn portable_service_arg_value_candidate_from_arg<'a>(
    arg: &'a str,
    prefix: &str,
) -> Option<&'a str> {
    let mut value = arg.strip_prefix(prefix)?;
    value = value.trim_start();
    value = value
        .strip_prefix('"')
        .or_else(|| value.strip_prefix('\''))
        .unwrap_or(value);
    value = value.split_whitespace().next().unwrap_or_default();
    value = value.trim_matches(|c| c == '"' || c == '\'');
    Some(value)
}

#[inline]
pub fn portable_service_shmem_name_from_args() -> Option<String> {
    for arg in std::env::args() {
        if let Some(value) = portable_service_arg_value_candidate_from_arg(&arg, SHMEM_ARG_PREFIX) {
            if is_valid_portable_service_shmem_name(value) {
                return Some(value.to_owned());
            }
            log::error!(
                "Invalid portable service shared memory name argument: '{}'",
                value
            );
            return None;
        }
    }
    None
}

#[inline]
pub fn has_portable_service_shmem_arg() -> bool {
    std::env::args().any(|arg| arg.starts_with(SHMEM_ARG_PREFIX))
}

/// Pagefile-backed, session-local mapping. No link file or captured frame is written to disk.
pub struct SharedMemory {
    handle: winapi::shared::ntdef::HANDLE,
    ptr: *mut u8,
    len: usize,
    committed: AtomicUsize,
}

unsafe impl Send for SharedMemory {}
unsafe impl Sync for SharedMemory {}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        unsafe {
            winapi::um::memoryapi::UnmapViewOfFile(self.ptr as _);
            winapi::um::handleapi::CloseHandle(self.handle);
        }
    }
}

impl SharedMemory {
    fn mapping_name(name: &str) -> ResultType<Vec<u16>> {
        if !is_valid_portable_service_shmem_name(name) { bail!("Invalid secure desktop mapping name"); }
        Ok(crate::platform::wide_string(&format!("Local\\SubnetDesk-{name}")))
    }

    pub fn create(name: &str, size: usize) -> ResultType<Self> {
        use winapi::um::{
            handleapi::INVALID_HANDLE_VALUE,
            memoryapi::CreateFileMappingW,
            winnt::{PAGE_READWRITE, SEC_RESERVE},
        };
        let name = Self::mapping_name(name)?;
        // The elevated caller's default DACL grants this user and SYSTEM access.
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null_mut(),
                PAGE_READWRITE | SEC_RESERVE,
                ((size as u64) >> 32) as u32,
                size as u32,
                name.as_ptr(),
            )
        };
        if handle.is_null() { return Err(std::io::Error::last_os_error().into()); }
        if unsafe { winapi::um::errhandlingapi::GetLastError() } == winapi::shared::winerror::ERROR_ALREADY_EXISTS {
            unsafe { winapi::um::handleapi::CloseHandle(handle); }
            bail!("Secure desktop mapping already exists");
        }
        Self::map(handle)
    }

    pub fn open_existing(name: &str) -> ResultType<Self> {
        let name = Self::mapping_name(name)?;
        let handle = unsafe { winapi::um::memoryapi::OpenFileMappingW(winapi::um::memoryapi::FILE_MAP_ALL_ACCESS, FALSE, name.as_ptr()) };
        if handle.is_null() { return Err(std::io::Error::last_os_error().into()); }
        Self::map(handle)
    }

    fn map(handle: winapi::shared::ntdef::HANDLE) -> ResultType<Self> {
        use winapi::um::memoryapi::{MapViewOfFile, FILE_MAP_ALL_ACCESS};
        let ptr = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, 0) };
        if ptr.is_null() {
            let error = std::io::Error::last_os_error();
            unsafe { winapi::um::handleapi::CloseHandle(handle); }
            return Err(error.into());
        }
        let mut mapping = Self {
            handle,
            ptr: ptr.cast(),
            len: 0,
            committed: AtomicUsize::new(0),
        };
        mapping.len = mapping.mapped_len()?;
        mapping.commit_prefix(MIN_RUNTIME_SHMEM_LEN)?;
        Ok(mapping)
    }

    fn mapped_len(&self) -> ResultType<usize> {
        use winapi::um::{memoryapi::VirtualQuery, winnt::MEMORY_BASIC_INFORMATION};
        // Windows reports the committed prefix and the reserved tail as separate regions.
        let mut len = 0usize;
        loop {
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            let address = self.ptr.wrapping_add(len);
            if unsafe {
                VirtualQuery(address.cast(), &mut info, size_of::<MEMORY_BASIC_INFORMATION>())
            } == 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            if info.AllocationBase != self.ptr.cast() {
                return Ok(len);
            }
            len = len
                .checked_add(info.RegionSize)
                .filter(|next| *next > len)
                .ok_or_else(|| anyhow!("Invalid secure desktop mapping region"))?;
        }
    }

    fn commit_prefix(&self, len: usize) -> ResultType<()> {
        use winapi::um::{
            memoryapi::VirtualAlloc,
            winnt::{MEM_COMMIT, PAGE_READWRITE},
        };
        if len > self.len {
            bail!("Secure desktop mapping capacity exceeded");
        }
        if len <= self.committed.load(Ordering::Relaxed) {
            return Ok(());
        }
        if unsafe { VirtualAlloc(self.ptr.cast(), len, MEM_COMMIT, PAGE_READWRITE) }.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        self.committed.fetch_max(len, Ordering::Relaxed);
        Ok(())
    }

    pub fn as_ptr(&self) -> *mut u8 { self.ptr }
    pub fn len(&self) -> usize { self.len }

    pub fn write(&self, addr: usize, data: &[u8]) {
        assert!(addr <= self.len && data.len() <= self.len - addr, "Shared memory write out of bounds");
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.add(addr), data.len()); }
    }
}

mod utils {
    use core::slice;
    use std::{
        mem::size_of,
        sync::atomic::{AtomicI32, AtomicU32, Ordering},
    };

    use super::{
        CapturerPara, FrameInfo, SharedMemory, ADDR_CAPTURER_PARA, ADDR_CAPTURE_FRAME_INFO,
        ADDR_CAPTURE_WOULDBLOCK,
    };

    #[inline]
    pub fn unread_counter(counter: *const u8) -> Option<u32> {
        unsafe {
            let written = AtomicU32::from_ptr(counter.cast_mut().cast()).load(Ordering::Acquire);
            let read = AtomicU32::from_ptr(counter.add(size_of::<u32>()).cast_mut().cast())
                .load(Ordering::Acquire);
            (written != read).then_some(written)
        }
    }

    #[inline]
    pub fn acknowledge_counter(counter: *const u8, written: u32) {
        unsafe {
            AtomicU32::from_ptr(counter.add(size_of::<u32>()).cast_mut().cast())
                .store(written, Ordering::Release);
        }
    }

    #[inline]
    pub fn counter_ready(counter: *const u8) -> bool {
        let Some(written) = unread_counter(counter) else {
            return false;
        };
        acknowledge_counter(counter, written);
        true
    }

    #[inline]
    pub fn counter_equal(counter: *const u8) -> bool {
        unread_counter(counter).is_none()
    }

    #[inline]
    pub fn increase_counter(counter: *mut u8) {
        unsafe {
            AtomicU32::from_ptr(counter.cast()).fetch_add(1, Ordering::Release);
        }
    }

    #[inline]
    pub fn align(v: usize, align: usize) -> usize {
        (v + align - 1) / align * align
    }

    #[inline]
    pub fn capture_params(shmem: &SharedMemory) -> &CapturerPara {
        // The mapped address is aligned, and the fields are only accessed as atomics.
        unsafe { &*shmem.as_ptr().add(ADDR_CAPTURER_PARA).cast() }
    }

    pub fn capture_would_block(shmem: &SharedMemory) -> &AtomicI32 {
        unsafe { AtomicI32::from_ptr(shmem.as_ptr().add(ADDR_CAPTURE_WOULDBLOCK).cast()) }
    }

    #[inline]
    pub fn set_frame_info(shmem: &SharedMemory, info: FrameInfo) {
        let ptr = &info as *const FrameInfo as *const u8;
        let data;
        unsafe {
            data = slice::from_raw_parts(ptr, size_of::<FrameInfo>());
        }
        shmem.write(ADDR_CAPTURE_FRAME_INFO, data);
    }
}

// functions called in separate SYSTEM user process.
pub mod server {
    use base::message_proto::PointerDeviceEvent;

    use crate::display_service;

    use super::*;

    lazy_static::lazy_static! {
        static ref EXIT: Arc<Mutex<bool>> = Default::default();
        static ref FORCE_EXIT_ARMED: AtomicBool = AtomicBool::new(false);
    }

    pub fn run_portable_service() {
        let shmem_name = match portable_service_shmem_name_from_args() {
            Some(name) => name,
            None => {
                if has_portable_service_shmem_arg() {
                    log::error!(
                        "Invalid portable service shared memory argument, aborting startup"
                    );
                } else {
                    log::error!(
                        "Missing portable service shared memory argument, aborting startup"
                    );
                }
                return;
            }
        };
        let shmem = match SharedMemory::open_existing(&shmem_name) {
            Ok(shmem) => Arc::new(shmem),
            Err(e) => {
                log::error!("Failed to open existing shared memory: {:?}", e);
                return;
            }
        };
        if let Err(e) = validate_runtime_shmem_layout(shmem.as_ref()) {
            log::error!("{}", e);
            return;
        }
        let ipc_token = match read_ipc_token_from_shmem(shmem.as_ref()) {
            Some(token) => token,
            None => {
                log::error!(
                    "Missing portable service ipc token in shared memory, aborting startup"
                );
                return;
            }
        };
        let shmem1 = shmem.clone();
        let shmem2 = shmem.clone();
        let mut threads = vec![];
        threads.push(std::thread::spawn(|| {
            run_get_cursor_info(shmem1);
        }));
        threads.push(std::thread::spawn(|| {
            run_capture(shmem2);
        }));
        threads.push(std::thread::spawn(move || {
            run_ipc_client(ipc_token);
        }));
        // Detached shutdown watchdog:
        // - gives graceful shutdown/cleanup a short window
        // - force-exits the process if workers are still stuck
        std::thread::spawn(|| {
            run_exit_check();
        });
        let record_pos_handle = crate::input_service::try_start_record_cursor_pos();
        // Arm forced-exit watchdog only for worker join phase.
        // Once join phase completes, cleanup should not be interrupted by forced exit.
        FORCE_EXIT_ARMED.store(true, Ordering::SeqCst);
        for th in threads.drain(..) {
            th.join().ok();
            log::info!("thread joined");
        }
        FORCE_EXIT_ARMED.store(false, Ordering::SeqCst);

        crate::input_service::try_stop_record_cursor_pos();
        if let Some(handle) = record_pos_handle {
            match handle.join() {
                Ok(_) => log::info!("record_pos_handle joined"),
                Err(e) => log::error!("record_pos_handle join error {:?}", &e),
            }
        }
        drop(shmem);
    }

    fn run_exit_check() {
        const FORCED_EXIT_DELAY: Duration = Duration::from_secs(3);
        loop {
            if EXIT.lock().unwrap().clone() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Fallback only: normal shutdown path should complete and process should exit naturally.
        // This forced exit is a last resort when worker threads are stuck and graceful teardown
        // does not finish in time.
        std::thread::sleep(FORCED_EXIT_DELAY);
        if FORCE_EXIT_ARMED.load(Ordering::SeqCst) {
            log::warn!(
                "Portable service shutdown watchdog fallback triggered: forcing process exit after {:?}",
                FORCED_EXIT_DELAY
            );
            std::process::exit(0);
        }
    }

    fn run_get_cursor_info(shmem: Arc<SharedMemory>) {
        loop {
            if EXIT.lock().unwrap().clone() {
                break;
            }
            unsafe {
                let para = shmem.as_ptr().add(ADDR_CURSOR_PARA) as *mut CURSORINFO;
                (*para).cbSize = size_of::<CURSORINFO>() as _;
                let result = winuser::GetCursorInfo(para);
                if result == TRUE {
                    utils::increase_counter(shmem.as_ptr().add(ADDR_CURSOR_COUNTER));
                }
            }
            // more frequent in case of `Error of mouse_cursor service`
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn run_capture(shmem: Arc<SharedMemory>) {
        let mut c = None;
        let mut active_request = 0;
        let mut requested_display = String::new();
        let mut last_timeout_ms: i32 = 33;
        let mut spf = Duration::from_millis(last_timeout_ms as _);
        let mut first_frame_captured = false;
        let mut first_frame_started = Instant::now();
        let mut last_desktop_check = Instant::now();
        let mut session_state = crate::platform::CaptureSessionState::default();
        let mut dxgi_failed_times = 0;
        let mut fallback_to_gdi = false;
        let mut display_width = 0;
        let mut display_height = 0;
        loop {
            if EXIT.lock().unwrap().clone() {
                break;
            }
            unsafe {
                let para = utils::capture_params(&shmem);
                let request = para.request.load(Ordering::Acquire);
                if request == 0 {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                let force_gdi = para.force_gdi.load(Ordering::Relaxed);
                let timeout_ms = para.timeout_ms.load(Ordering::Relaxed);
                if request != active_request {
                    c = None;
                    dxgi_failed_times = 0;
                    fallback_to_gdi = false;
                    requested_display = para.display_name();
                    active_request = request;
                }
                if timeout_ms != last_timeout_ms
                    && timeout_ms >= 1000 / video_qos::MAX_FPS as i32
                    && timeout_ms <= 1000 / video_qos::MIN_FPS as i32
                {
                    last_timeout_ms = timeout_ms;
                    spf = Duration::from_millis(timeout_ms as _);
                }
                // A desktop of the same name can return after a lock or RDP reconnect.
                if c.is_none() || last_desktop_check.elapsed() >= CAPTURE_DESKTOP_CHECK_INTERVAL {
                    last_desktop_check = Instant::now();
                    let session_changed = session_state.observe(
                        crate::platform::windows::current_capture_session_state(),
                    );
                    let desktop_changed = crate::platform::windows::desktop_changed();
                    if session_changed || desktop_changed {
                        if c.is_some() {
                            // The reader may not have consumed the previous desktop's frame yet.
                            para.capture_generation.fetch_add(1, Ordering::Release);
                            c = None;
                        }
                        dxgi_failed_times = 0;
                        fallback_to_gdi = false;
                        utils::capture_would_block(&shmem).store(TRUE, Ordering::Relaxed);
                    }
                    if desktop_changed && !crate::platform::try_change_desktop() {
                        std::thread::sleep(CAPTURE_DESKTOP_CHECK_INTERVAL);
                        continue;
                    }
                }
                if c.is_none() {
                    utils::capture_would_block(&shmem).store(TRUE, Ordering::Relaxed);
                    let displays = match display_service::try_get_displays() {
                        Ok(displays) => displays,
                        Err(err) => {
                            log::warn!("Waiting for capture displays: {}", err);
                            std::thread::sleep(Duration::from_secs(1));
                            continue;
                        }
                    };
                    let Some(display) = displays.into_iter().find(|display| {
                        display.name().eq_ignore_ascii_case(&requested_display)
                    }) else {
                        // Hotplug can reorder the list before the host sends a new request.
                        std::thread::sleep(Duration::from_secs(1));
                        continue;
                    };
                    display_width = display.width();
                    display_height = display.height();
                    match Capturer::new_with_gdi(display, force_gdi || fallback_to_gdi) {
                        Ok(v) => {
                            first_frame_captured = false;
                            first_frame_started = Instant::now();
                            c = Some(v);
                        }
                        Err(e) => {
                            log::error!("Failed to create portable service capturer: {:?}", e);
                            std::thread::sleep(std::time::Duration::from_secs(1));
                            continue;
                        }
                    }
                }
                if !first_frame_captured
                    && first_frame_started.elapsed() >= CAPTURE_FIRST_FRAME_TIMEOUT
                {
                    if let Some(capturer) = c.as_mut().filter(|c| !c.is_gdi()) {
                        log::warn!(
                            "Portable service DXGI first frame timed out after {:?}, falling back to GDI, display: {}",
                            CAPTURE_FIRST_FRAME_TIMEOUT,
                            requested_display,
                        );
                        // A GDI context can become invalid during display loss. Reopen
                        // it without waiting on the same stalled DXGI backend again.
                        fallback_to_gdi = true;
                        if !capturer.set_gdi() {
                            log::warn!("Waiting for portable service GDI capturer");
                            c = None;
                            std::thread::sleep(Duration::from_secs(1));
                            continue;
                        }
                        dxgi_failed_times = 0;
                    }
                }
                if !utils::counter_equal(shmem.as_ptr().add(ADDR_CAPTURE_FRAME_COUNTER)) {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                match c.as_mut().map(|f| f.frame(spf)) {
                    Some(Ok(f)) => match f {
                        Frame::PixelBuffer(f) => {
                            let frame_capacity = shmem.len().saturating_sub(ADDR_CAPTURE_FRAME);
                            if f.data().len() > frame_capacity {
                                log::error!(
                                    "Portable service capture frame exceeds shared memory capacity: frame_len={}, capacity={}, shmem_len={}",
                                    f.data().len(),
                                    frame_capacity,
                                    shmem.len()
                                );
                                *EXIT.lock().unwrap() = true;
                                return;
                            }
                            if let Err(error) =
                                shmem.commit_prefix(ADDR_CAPTURE_FRAME + f.data().len())
                            {
                                log::warn!("Could not allocate shared capture frame: {error}");
                                utils::capture_would_block(&shmem).store(TRUE, Ordering::Relaxed);
                                std::thread::sleep(Duration::from_secs(1));
                                continue;
                            }
                            utils::set_frame_info(
                                &shmem,
                                FrameInfo {
                                    request,
                                    capture_generation: para
                                        .capture_generation
                                        .load(Ordering::Relaxed),
                                    length: f.data().len(),
                                    width: display_width,
                                    height: display_height,
                                },
                            );
                            shmem.write(ADDR_CAPTURE_FRAME, f.data());
                            utils::capture_would_block(&shmem).store(TRUE, Ordering::Relaxed);
                            utils::increase_counter(shmem.as_ptr().add(ADDR_CAPTURE_FRAME_COUNTER));
                            first_frame_captured = true;
                            dxgi_failed_times = 0;
                        }
                        Frame::Texture(_) => {
                            // should not happen
                        }
                    },
                    Some(Err(e)) => {
                        if crate::platform::windows::desktop_changed() {
                            c = None;
                            dxgi_failed_times = 0;
                            fallback_to_gdi = false;
                            utils::capture_would_block(&shmem).store(TRUE, Ordering::Relaxed);
                            std::thread::sleep(spf);
                            continue;
                        }
                        if e.kind() != std::io::ErrorKind::WouldBlock {
                            // DXGI_ERROR_INVALID_CALL after each success on Microsoft GPU driver
                            // log::error!("capture frame failed: {:?}", e);
                            if c.as_ref().map(|c| c.is_gdi()) == Some(false) {
                                // nog gdi
                                dxgi_failed_times += 1;
                            } else {
                                // A GDI DC from the disconnected desktop is no
                                // longer usable. Reopen it once the session returns.
                                log::warn!("Recreating portable service GDI capturer: {}", e);
                                c = None;
                                utils::capture_would_block(&shmem).store(TRUE, Ordering::Relaxed);
                                std::thread::sleep(Duration::from_secs(1));
                                continue;
                            }
                            if dxgi_failed_times > MAX_DXGI_FAIL_TIME {
                                log::warn!("Portable service DXGI capture failed, falling back to GDI: {e}");
                                fallback_to_gdi = true;
                                c = None;
                                // A hard error makes the video service send a new request,
                                // which would reset this fallback before GDI can open.
                                utils::capture_would_block(&shmem).store(TRUE, Ordering::Relaxed);
                                std::thread::sleep(spf);
                            }
                        } else {
                            utils::capture_would_block(&shmem).store(TRUE, Ordering::Relaxed);
                        }
                    }
                    _ => {
                        println!("unreachable!");
                    }
                }
            }
        }
    }

    #[tokio::main(flavor = "current_thread")]
    async fn run_ipc_client(ipc_token: String) {
        use DataPortableService::*;

        let postfix = IPC_SUFFIX;

        match ipc::connect(1000, postfix).await {
            Ok(mut stream) => {
                if let Err(err) =
                    ipc::portable_service_ipc_handshake_as_client(&mut stream, &ipc_token).await
                {
                    log::error!("portable service ipc handshake failed: {}", err);
                    *EXIT.lock().unwrap() = true;
                    return;
                }
                let mut timer =
                    crate::rustdesk_interval(tokio::time::interval(Duration::from_secs(1)));
                let mut nack = 0;
                loop {
                    if *EXIT.lock().unwrap() {
                        log::info!("Portable service EXIT signaled, closing ipc client loop");
                        stream
                            .send(&Data::DataPortableService(WillClose))
                            .await
                            .ok();
                        break;
                    }

                    tokio::select! {
                        res = stream.next() => {
                            match res {
                                Err(err) => {
                                    log::error!(
                                        "ipc{} connection closed: {}",
                                        postfix,
                                        err
                                    );
                                    break;
                                }
                                Ok(Some(Data::DataPortableService(data))) => match data {
                                    Ping => {
                                        allow_err!(
                                            stream
                                                .send(&Data::DataPortableService(Pong))
                                                .await
                                        );
                                    }
                                    Pong => {
                                        nack = 0;
                                    }
                                    Mouse((v, conn, username, argb, simulate, show_cursor)) => {
                                        if let Ok(evt) = MouseEvent::parse_from_bytes(&v) {
                                            crate::input_service::handle_mouse_(&evt, conn, username, argb, simulate, show_cursor);
                                        }
                                    }
                                    Pointer((v, conn)) => {
                                        if let Ok(evt) = PointerDeviceEvent::parse_from_bytes(&v) {
                                            crate::input_service::handle_pointer_(&evt, conn);
                                        }
                                    }
                                    Key(v) => {
                                        if let Ok(evt) = KeyEvent::parse_from_bytes(&v) {
                                            crate::input_service::handle_key_(&evt);
                                        }
                                    }
                                    _ => {}
                                },
                                _ => {}
                            }
                        }
                        _ = timer.tick() => {
                            nack+=1;
                            if nack > MAX_NACK {
                                log::info!("max ping nack, exit");
                                break;
                            }
                            stream.send(&Data::DataPortableService(Ping)).await.ok();
                        }
                    }
                }
            }
            Err(e) => {
                log::error!("Failed to connect portable service ipc: {:?}", e);
            }
        }

        *EXIT.lock().unwrap() = true;
    }
}

// functions called in main process.
pub mod client {
    use super::*;
    use crate::display_service;
    use base::message_proto::PointerDeviceEvent;
    use hbb_common::anyhow::Context;
    use scrap::PixelBuffer;
    use std::ffi::OsString;

    lazy_static::lazy_static! {
        static ref RUNNING: Arc<Mutex<bool>> = Default::default();
        static ref STARTING: Arc<Mutex<bool>> = Default::default();
        static ref STARTING_TOKEN: AtomicU64 = AtomicU64::new(0);
        static ref SHMEM: Arc<Mutex<Option<SharedMemory>>> = Default::default();
        static ref SHMEM_RUNTIME_NAME: Arc<Mutex<Option<String>>> = Default::default();
        static ref IPC_RUNTIME_TOKEN: Arc<Mutex<Option<String>>> = Default::default();
        static ref SENDER : Mutex<mpsc::UnboundedSender<ipc::Data>> = Mutex::new(client::start_ipc_server());
        static ref QUICK_SUPPORT: Arc<Mutex<bool>> = Default::default();
    }

    pub enum StartPara {
        Direct,
        Logon(String, String),
    }

    fn has_running_portable_service_process() -> bool {
        let app_exe = format!("{}.exe", crate::get_app_name().to_lowercase());
        !crate::platform::get_pids_of_process_with_first_arg(&app_exe, "--portable-service")
            .is_empty()
    }

    #[inline]
    fn next_portable_service_shmem_name() -> String {
        format!(
            "{}_{}_{:08x}",
            crate::portable_service::SHMEM_NAME,
            std::process::id(),
            hbb_common::rand::random::<u32>()
        )
    }

    #[inline]
    fn set_runtime_ipc_token(token: String) {
        *IPC_RUNTIME_TOKEN.lock().unwrap() = Some(token);
    }

    #[inline]
    fn clear_runtime_shmem_state() {
        let mut runtime_token = IPC_RUNTIME_TOKEN.lock().unwrap();
        let mut shmem_lock = SHMEM.lock().unwrap();
        if let Some(shmem) = shmem_lock.as_mut() {
            clear_ipc_token_in_shmem(shmem);
        }
        *shmem_lock = None;
        *SHMEM_RUNTIME_NAME.lock().unwrap() = None;
        *runtime_token = None;
    }

    #[inline]
    fn consume_runtime_ipc_token_if_match(candidate: &str) -> (bool, Option<String>) {
        let mut token = IPC_RUNTIME_TOKEN.lock().unwrap();
        if !token
            .as_deref()
            .is_some_and(|expected| ipc::constant_time_ipc_token_eq(expected, candidate))
        {
            return (false, None);
        }
        let mut shmem_lock = SHMEM.lock().unwrap();
        let matched_shmem_name = SHMEM_RUNTIME_NAME.lock().unwrap().clone();
        *token = None;
        if let Some(shmem) = shmem_lock.as_mut() {
            clear_ipc_token_in_shmem(shmem);
        }
        (true, matched_shmem_name)
    }

    #[inline]
    fn restore_runtime_ipc_token_after_failed_handshake(
        token: &str,
        expected_shmem_name: Option<&str>,
    ) {
        let mut runtime_token = IPC_RUNTIME_TOKEN.lock().unwrap();
        if let Some(current) = runtime_token.as_deref() {
            if current != token {
                log::debug!(
                    "Skip restoring portable service ipc token after handshake failure: runtime token has changed to a newer value"
                );
                return;
            }
        }
        let mut shmem_lock = SHMEM.lock().unwrap();
        let current_shmem_name = SHMEM_RUNTIME_NAME.lock().unwrap().clone();
        if current_shmem_name.as_deref() != expected_shmem_name {
            if runtime_token.as_deref() == Some(token) {
                *runtime_token = None;
            }
            log::debug!(
                "Skip restoring portable service ipc token after handshake failure: shared-memory instance has changed"
            );
            return;
        }
        let shmem_write_error = if let Some(shmem) = shmem_lock.as_mut() {
            write_ipc_token_to_shmem(shmem, token)
                .err()
                .map(|err| err.to_string())
        } else {
            Some("shared memory unavailable".to_owned())
        };
        if let Some(err) = shmem_write_error {
            if runtime_token.as_deref() == Some(token) {
                *runtime_token = None;
            }
            log::warn!(
                "Failed to restore portable service ipc token after handshake failure: {}",
                err
            );
            return;
        }
        *runtime_token = Some(token.to_owned());
    }

    #[inline]
    fn schedule_starting_timeout_reset(launch_token: u64) {
        std::thread::spawn(move || {
            std::thread::sleep(PORTABLE_SERVICE_STARTUP_TIMEOUT);
            let should_reset = {
                // Guard against stale watchdogs from previous launches:
                // only the watchdog that matches the latest STARTING_TOKEN may reset STARTING.
                let current_token = STARTING_TOKEN.load(Ordering::SeqCst);
                // Keep lock guards in explicit short scopes to make it obvious
                // there is no nested lock ordering (and to avoid Copilot false positives).
                let starting = { *STARTING.lock().unwrap() };
                let running = { *RUNNING.lock().unwrap() };
                current_token == launch_token && starting && !running
            };
            if should_reset {
                log::warn!(
                    "Portable service startup timeout before IPC ready, reset STARTING state"
                );
                *STARTING.lock().unwrap() = false;
            }
        });
    }

    // Launch flow summary:
    // 1) Prepare/reset runtime shared memory + IPC token.
    // 2) Start helper process (direct or logon) with shmem argument.
    // 3) Keep STARTING=true until IPC ping/pong marks RUNNING, or timeout watchdog resets it.
    pub(crate) fn start_portable_service(para: StartPara) -> ResultType<()> {
        log::info!("start portable service");
        let launch_token = {
            // Keep lock guards in explicit short scopes to make it obvious
            // there is no nested lock ordering (and to avoid Copilot false positives).
            let running = { *RUNNING.lock().unwrap() };
            let mut starting = STARTING.lock().unwrap();
            if *starting && !running && !has_running_portable_service_process() {
                log::warn!(
                    "Detected stale portable service STARTING state without running process, reset it"
                );
                *starting = false;
            }
            if *starting || running {
                bail!("already running");
            }
            *starting = true;
            STARTING_TOKEN.fetch_add(1, Ordering::SeqCst) + 1
        };
        let start_result = (|| -> ResultType<()> {
            clear_runtime_shmem_state();
            let displays = scrap::Display::all()?;
            // Virtual displays may be created after the agent starts. Reserve
            // their maximum size without committing memory until a frame needs it.
            let mut max_pixel = if crate::virtual_display_manager::is_virtual_display_supported() {
                let side = crate::virtual_display_manager::MAX_VIRTUAL_DISPLAY_SIDE as usize;
                side * side
            } else {
                3840 * 2160
            };
            let align = 64;
            for d in displays {
                max_pixel = max_pixel.max(
                    utils::align(d.width(), align) * utils::align(d.height(), align),
                );
                let resolutions = crate::platform::resolutions(&d.name());
                for r in resolutions {
                    let pixel =
                        utils::align(r.width as _, align) * utils::align(r.height as _, align);
                    if max_pixel < pixel {
                        max_pixel = pixel;
                    }
                }
            }
            let shmem_size =
                utils::align(ADDR_CAPTURE_FRAME + max_pixel * 4, align).max(MIN_RUNTIME_SHMEM_LEN);
            let shmem_name = next_portable_service_shmem_name();
            if !is_valid_portable_service_shmem_name(&shmem_name) {
                bail!("Generated invalid portable service shared memory name");
            }
            let ipc_token = ipc::generate_one_time_ipc_token()?;
            let mut shmem_lock = SHMEM.lock().unwrap();
            // os error 112, no enough space
            *shmem_lock = Some(crate::portable_service::SharedMemory::create(
                &shmem_name,
                shmem_size,
            )?);
            *SHMEM_RUNTIME_NAME.lock().unwrap() = Some(shmem_name);
            shutdown_hooks::add_shutdown_hook(drop_portable_service_shared_memory);
            let shmem_name = SHMEM_RUNTIME_NAME
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| anyhow!("portable service shared memory name is unavailable"))?;
            let init_token_result = if let Some(shmem) = shmem_lock.as_ref() {
                // Windows zero-initializes new pagefile-backed mappings.
                write_ipc_token_to_shmem(shmem, &ipc_token)
            } else {
                Ok(())
            };
            if let Err(e) = init_token_result {
                drop(shmem_lock);
                clear_runtime_shmem_state();
                bail!(
                    "Failed to initialize portable service ipc token in shared memory: {}",
                    e
                );
            };
            drop(shmem_lock);
            set_runtime_ipc_token(ipc_token.clone());
            let shmem_arg = crate::portable_service::portable_service_shmem_arg(&shmem_name);
            let paths = hbb_common::app_paths::get();
            {
                let _sender = SENDER.lock().unwrap();
            }
            match para {
                StartPara::Direct => {
                    let mut args = vec![OsString::from("--portable-service"), shmem_arg.into()];
                    if let Some(paths) = paths {
                        let mut data_arg = OsString::from("--data-dir=");
                        data_arg.push(&paths.root);
                        args.push(data_arg);
                    }
                    if let Err(err) = crate::platform::run_current_exe_in_background(&args) {
                        clear_runtime_shmem_state();
                        bail!("Failed to run portable service process: {err}");
                    }
                }
                StartPara::Logon(username, password) => {
                    let mut portable_service_arg = format!("--portable-service {shmem_arg}");
                    if let Some(paths) = paths {
                        portable_service_arg
                            .push_str(&format!(" \"--data-dir={}\"", paths.root.display()));
                    }
                    #[allow(unused_mut)]
                    let mut exe = std::env::current_exe()?.to_string_lossy().to_string();
                    #[cfg(feature = "flutter")]
                    {
                        if let Some(dir) = Path::new(&exe).parent() {
                            if let Err(err) = set_path_permission(
                                Path::new(dir),
                                FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0,
                            ) {
                                clear_runtime_shmem_state();
                                bail!("Failed to set permission of {:?}: {}", dir, err);
                            }
                        }
                    }
                    #[cfg(not(feature = "flutter"))]
                    if let Some((dir, dst)) =
                        crate::platform::windows::portable_service_logon_helper_paths()
                    {
                        let cleanup_helper_artifacts = || {
                            if Path::new(&exe) != dst {
                                std::fs::remove_file(&dst).ok();
                            }
                            std::fs::remove_dir(&dir).ok();
                        };
                        let mut use_logon_helper_exe = false;
                        if let Err(err) = std::fs::create_dir_all(&dir) {
                            log::warn!(
                                "Failed to create portable service logon helper dir {:?}: {}",
                                dir,
                                err
                            );
                        } else if let Err(err) = std::fs::copy(&exe, &dst) {
                            log::warn!(
                                "Failed to copy portable service logon helper binary from '{}' to {:?}: {}",
                                exe,
                                dst,
                                err
                            );
                            cleanup_helper_artifacts();
                        } else if !dst.exists() {
                            log::warn!(
                                "Portable service logon helper binary missing after copy: {:?}",
                                dst
                            );
                            cleanup_helper_artifacts();
                        } else if let Err(err) =
                            set_path_permission(&dir, FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0)
                        {
                            log::warn!(
                                "Failed to set portable service logon helper path permission for {:?}: {}",
                                dir,
                                err
                            );
                            cleanup_helper_artifacts();
                        } else {
                            use_logon_helper_exe = true;
                        }
                        if use_logon_helper_exe {
                            exe = dst.to_string_lossy().to_string();
                        }
                    }
                    if let Err(e) = crate::platform::windows::create_process_with_logon(
                        username.as_str(),
                        password.as_str(),
                        &exe,
                        &portable_service_arg,
                    ) {
                        clear_runtime_shmem_state();
                        bail!("Failed to run portable service process: {}", e);
                    }
                }
            }
            schedule_starting_timeout_reset(launch_token);
            Ok(())
        })();
        if start_result.is_err() {
            *STARTING.lock().unwrap() = false;
        }
        start_result
    }

    pub extern "C" fn drop_portable_service_shared_memory() {
        // https://stackoverflow.com/questions/35980148/why-does-an-atexit-handler-panic-when-it-accesses-stdout
        // Please make sure there is no print in the call stack
        clear_runtime_shmem_state();
    }

    pub fn set_quick_support(v: bool) {
        *QUICK_SUPPORT.lock().unwrap() = v;
    }

    pub struct CapturerPortable {
        request: usize,
        width: usize,
        height: usize,
        pixels: Vec<u8>,
    }

    impl CapturerPortable {
        pub fn new(display_name: &str, (width, height): (usize, usize), force_gdi: bool) -> Self
        where
            Self: Sized,
        {
            let option = SHMEM.lock().unwrap();
            let request = if let Some(shmem) = option.as_ref() {
                let para = utils::capture_params(shmem);
                let request = para.request.load(Ordering::Relaxed).wrapping_add(1).max(1);
                para.force_gdi.store(force_gdi, Ordering::Relaxed);
                para.set_display_name(display_name);
                para.timeout_ms.store(33, Ordering::Relaxed);
                utils::capture_would_block(shmem).store(TRUE, Ordering::Relaxed);
                para.request.store(request, Ordering::Release);
                request
            } else {
                0
            };
            CapturerPortable {
                request,
                width,
                height,
                pixels: Vec::new(),
            }
        }
    }

    impl TraitCapturer for CapturerPortable {
        fn frame<'a>(&'a mut self, timeout: Duration) -> std::io::Result<Frame<'a>> {
            let lock = SHMEM.lock().unwrap();
            let shmem = lock.as_ref().ok_or(std::io::Error::new(
                std::io::ErrorKind::Other,
                "shmem dropped".to_string(),
            ))?;
            unsafe {
                let para = utils::capture_params(shmem);
                if para.request.load(Ordering::Acquire) != self.request {
                    return Err(std::io::ErrorKind::WouldBlock.into());
                }
                para.timeout_ms.store(timeout.as_millis() as i32, Ordering::Relaxed);
                let base = shmem.as_ptr();
                let counter = base.add(ADDR_CAPTURE_FRAME_COUNTER);
                if let Some(written) = utils::unread_counter(counter) {
                    let info = &*base.add(ADDR_CAPTURE_FRAME_INFO).cast::<FrameInfo>();
                    let generation = info.capture_generation;
                    if info.request != self.request
                        || generation != para.capture_generation.load(Ordering::Acquire)
                    {
                        utils::acknowledge_counter(counter, written);
                        return Err(std::io::ErrorKind::WouldBlock.into());
                    }
                    let frame_len = info.length;
                    if !is_valid_capture_frame_length(shmem.len(), frame_len) {
                        utils::acknowledge_counter(counter, written);
                        log::error!(
                            "Portable service frame length exceeds shared memory capacity: frame_len={}, shmem_len={}, frame_addr={}",
                            frame_len,
                            shmem.len(),
                            ADDR_CAPTURE_FRAME
                        );
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "invalid portable service frame length".to_string(),
                        ));
                    }
                    if info.width != self.width || info.height != self.height {
                        let (width, height) = (info.width, info.height);
                        utils::acknowledge_counter(counter, written);
                        // Force the video service to refresh its display and encoder state.
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "Portable capture changed from {}x{} to {width}x{height}",
                                self.width, self.height,
                            ),
                        ));
                    }
                    // Keep the slot reserved until the snapshot is local, then let
                    // the producer capture again while the encoder uses these pixels.
                    self.pixels.clear();
                    self.pixels.extend_from_slice(slice::from_raw_parts(
                        base.add(ADDR_CAPTURE_FRAME),
                        frame_len,
                    ));
                    utils::acknowledge_counter(counter, written);
                    if generation != para.capture_generation.load(Ordering::Acquire) {
                        return Err(std::io::ErrorKind::WouldBlock.into());
                    }
                    Ok(Frame::PixelBuffer(PixelBuffer::with_BGRA(
                        &self.pixels,
                        self.width,
                        self.height,
                    )))
                } else {
                    let wouldblock = utils::capture_would_block(shmem).load(Ordering::Relaxed);
                    if wouldblock == TRUE {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "wouldblock error".to_string(),
                        ))
                    } else {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::Other,
                            "other error".to_string(),
                        ))
                    }
                }
            }
        }

        // control by itself
        fn is_gdi(&self) -> bool {
            true
        }

        fn set_gdi(&mut self) -> bool {
            true
        }

        #[cfg(feature = "vram")]
        fn device(&self) -> AdapterDevice {
            AdapterDevice::default()
        }

        #[cfg(feature = "vram")]
        fn set_output_texture(&mut self, _texture: bool) {}
    }

    pub(super) fn start_ipc_server() -> mpsc::UnboundedSender<Data> {
        let (tx, rx) = mpsc::unbounded_channel::<Data>();
        std::thread::spawn(move || start_ipc_server_async(rx));
        tx
    }

    #[tokio::main(flavor = "current_thread")]
    async fn start_ipc_server_async(rx: mpsc::UnboundedReceiver<Data>) {
        use DataPortableService::*;
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        let postfix = IPC_SUFFIX;
        let quick_support = QUICK_SUPPORT.lock().unwrap().clone();

        match new_listener(postfix).await {
            Ok(mut incoming) => loop {
                {
                    tokio::select! {
                        Some(result) = incoming.next() => {
                            match result {
                                Ok(stream) => {
                                    let mut stream = Connection::new(stream);
                                    if !ipc::authorize_windows_portable_service_ipc_connection(
                                        &stream, postfix,
                                    ) {
                                        continue;
                                    }
                                    let mut consumed_token: Option<String> = None;
                                    let mut consumed_token_shmem_name: Option<String> = None;
                                    let handshake_result =
                                        ipc::portable_service_ipc_handshake_as_server(
                                            &mut stream,
                                            |token| {
                                                let (matched, matched_shmem_name) =
                                                    consume_runtime_ipc_token_if_match(token);
                                                if matched {
                                                    consumed_token = Some(token.to_owned());
                                                    consumed_token_shmem_name = matched_shmem_name;
                                                    true
                                                } else {
                                                    false
                                                }
                                            },
                                        )
                                        .await;
                                    if let Err(err) = handshake_result {
                                        if let Some(token) = consumed_token.as_deref() {
                                            restore_runtime_ipc_token_after_failed_handshake(
                                                token,
                                                consumed_token_shmem_name.as_deref(),
                                            );
                                            *STARTING.lock().unwrap() = false;
                                        }
                                        log::warn!(
                                            "Rejected portable service ipc connection due to token handshake failure: postfix={}, err={}",
                                            postfix,
                                            err
                                        );
                                        continue;
                                    }
                                    log::info!("Got portable service ipc connection");
                                    let rx_clone = rx.clone();
                                    tokio::spawn(async move {
                                        let mut stream = stream;
                                        let postfix = postfix.to_owned();
                                        let mut timer = crate::rustdesk_interval(tokio::time::interval(Duration::from_secs(1)));
                                        let mut nack = 0;
                                        let mut rx = rx_clone.lock().await;
                                        loop {
                                            tokio::select! {
                                                res = stream.next() => {
                                                    match res {
                                                        Err(err) => {
                                                            log::info!(
                                                                "ipc{} connection closed: {}",
                                                                postfix,
                                                                err
                                                            );
                                                            break;
                                                        }
                                                        Ok(Some(Data::DataPortableService(data))) => match data {
                                                            Ping => {
                                                                stream.send(&Data::DataPortableService(Pong)).await.ok();
                                                            }
                                                            Pong => {
                                                                nack = 0;
                                                                *RUNNING.lock().unwrap() = true;
                                                                *STARTING.lock().unwrap() = false;
                                                            },
                                                            ConnCount(None) => {
                                                                if !quick_support {
                                                                    let remote_count = crate::server::AUTHED_CONNS
                                                                        .lock()
                                                                        .unwrap()
                                                                        .iter()
                                                                        .filter(|c| c.conn_type == crate::server::AuthConnType::Remote)
                                                                        .count();
                                                                    stream.send(&Data::DataPortableService(ConnCount(Some(remote_count)))).await.ok();
                                                                }
                                                            },
                                                            WillClose => {
                                                                log::info!("portable service will close");
                                                                break;
                                                            }
                                                            _=>{}
                                                        }
                                                        _=>{}
                                                    }
                                                }
                                                _ = timer.tick() => {
                                                    nack+=1;
                                                    if nack > MAX_NACK {
                                                        // In fact, this will not happen, ipc will be closed before max nack.
                                                        log::error!("max ipc nack");
                                                        break;
                                                    }
                                                    stream.send(&Data::DataPortableService(Ping)).await.ok();
                                                }
                                                Some(data) = rx.recv() => {
                                                    allow_err!(stream.send(&data).await);
                                                }
                                            }
                                        }
                                        *RUNNING.lock().unwrap() = false;
                                        *STARTING.lock().unwrap() = false;
                                    });
                                }
                                Err(err) => {
                                    log::error!("Couldn't get portable client: {:?}", err);
                                }
                            }
                        }
                    }
                }
            },
            Err(err) => {
                log::error!("Failed to start portable service ipc server: {}", err);
            }
        }
    }

    fn ipc_send(data: Data) -> ResultType<()> {
        let sender = SENDER.lock().unwrap();
        sender
            .send(data)
            .map_err(|e| anyhow!("ipc send error:{:?}", e))
    }

    fn get_cursor_info_(shmem: &mut SharedMemory, pci: PCURSORINFO) -> BOOL {
        unsafe {
            let shmem_addr_para = shmem.as_ptr().add(ADDR_CURSOR_PARA);
            if utils::counter_ready(shmem.as_ptr().add(ADDR_CURSOR_COUNTER)) {
                std::ptr::copy_nonoverlapping(shmem_addr_para, pci as _, size_of::<CURSORINFO>());
                return TRUE;
            }
            FALSE
        }
    }

    fn handle_mouse_(
        evt: &MouseEvent,
        conn: i32,
        username: String,
        argb: u32,
        simulate: bool,
        show_cursor: bool,
    ) -> ResultType<()> {
        let mut v = vec![];
        evt.write_to_vec(&mut v)?;
        ipc_send(Data::DataPortableService(DataPortableService::Mouse((
            v,
            conn,
            username,
            argb,
            simulate,
            show_cursor,
        ))))
    }

    fn handle_pointer_(evt: &PointerDeviceEvent, conn: i32) -> ResultType<()> {
        let mut v = vec![];
        evt.write_to_vec(&mut v)?;
        ipc_send(Data::DataPortableService(DataPortableService::Pointer((
            v, conn,
        ))))
    }

    fn handle_key_(evt: &KeyEvent) -> ResultType<()> {
        let mut v = vec![];
        evt.write_to_vec(&mut v)?;
        ipc_send(Data::DataPortableService(DataPortableService::Key(v)))
    }

    pub fn create_capturer(
        display: scrap::Display,
        portable_service_running: bool,
    ) -> ResultType<Box<dyn TraitCapturer>> {
        if portable_service_running != RUNNING.lock().unwrap().clone() {
            log::info!("portable service status mismatch");
        }
        let force_gdi = !scrap::codec::enable_directx_capture();
        if portable_service_running && display.is_primary() {
            log::info!("Create shared memory capturer");
            // Reuse the dimensions already selected by the video service for its encoder.
            return Ok(Box::new(CapturerPortable::new(
                &display.name(),
                (display.width(), display.height()),
                force_gdi,
            )));
        } else {
            log::debug!("Create capturer dxgi|gdi");
            return Ok(Box::new(
                Capturer::new_with_gdi(display, force_gdi)
                    .with_context(|| "Failed to create capturer")?,
            ));
        }
    }

    pub fn get_cursor_info(pci: PCURSORINFO) -> BOOL {
        if RUNNING.lock().unwrap().clone() {
            let mut option = SHMEM.lock().unwrap();
            option
                .as_mut()
                .map_or(FALSE, |sheme| get_cursor_info_(sheme, pci))
        } else {
            unsafe { winuser::GetCursorInfo(pci) }
        }
    }

    pub fn handle_mouse(
        evt: &MouseEvent,
        conn: i32,
        username: String,
        argb: u32,
        simulate: bool,
        show_cursor: bool,
    ) {
        if RUNNING.lock().unwrap().clone() {
            crate::input_service::update_latest_input_cursor_time(conn);
            handle_mouse_(evt, conn, username, argb, simulate, show_cursor).ok();
        } else {
            crate::input_service::handle_mouse_(evt, conn, username, argb, simulate, show_cursor);
        }
    }

    pub fn handle_pointer(evt: &PointerDeviceEvent, conn: i32) {
        if RUNNING.lock().unwrap().clone() {
            crate::input_service::update_latest_input_cursor_time(conn);
            handle_pointer_(evt, conn).ok();
        } else {
            crate::input_service::handle_pointer_(evt, conn);
        }
    }

    pub fn handle_key(evt: &KeyEvent) {
        if RUNNING.lock().unwrap().clone() {
            handle_key_(evt).ok();
        } else {
            crate::input_service::handle_key_(evt);
        }
    }

    pub fn running() -> bool {
        RUNNING.lock().unwrap().clone()
    }
}

#[repr(C)]
pub struct CapturerPara {
    request: AtomicUsize,
    capture_generation: AtomicUsize,
    display_name: [AtomicU16; CCHDEVICENAME],
    timeout_ms: AtomicI32,
    force_gdi: AtomicBool,
}

impl CapturerPara {
    fn display_name(&self) -> String {
        let name = self
            .display_name
            .each_ref()
            .map(|unit| unit.load(Ordering::Relaxed));
        let end = name
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(name.len());
        String::from_utf16_lossy(&name[..end])
    }

    fn set_display_name(&self, name: &str) {
        let units = name.encode_utf16().chain(std::iter::repeat(0));
        for (slot, unit) in self.display_name.iter().zip(units) {
            slot.store(unit, Ordering::Relaxed);
        }
    }
}

#[repr(C)]
pub struct FrameInfo {
    request: usize,
    capture_generation: usize,
    length: usize,
    width: usize,
    height: usize,
}

#[cfg(test)]
mod tests {
    use super::{is_valid_capture_frame_length, ADDR_CAPTURE_FRAME};

    #[test]
    fn test_is_valid_capture_frame_length_rejects_zero_length() {
        assert!(!is_valid_capture_frame_length(ADDR_CAPTURE_FRAME + 1024, 0));
    }

    #[test]
    fn test_is_valid_capture_frame_length_rejects_out_of_bounds_length() {
        assert!(!is_valid_capture_frame_length(ADDR_CAPTURE_FRAME + 16, 17));
    }

    #[test]
    fn test_is_valid_capture_frame_length_accepts_in_bounds_length() {
        assert!(is_valid_capture_frame_length(ADDR_CAPTURE_FRAME + 16, 16));
    }
}
