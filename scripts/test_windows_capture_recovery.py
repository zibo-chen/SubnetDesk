"""Run the Windows display enumeration and capture loop against simulated failures.

The OS, capturer, and producer-side test consumption are simulated. This can run on macOS
or Linux; it does not prove that a disconnected Windows RDP desktop is capturable.
"""
from pathlib import Path
import os
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]


class CaptureRecoveryTests(unittest.TestCase):
    def test_capture_loop_survives_display_and_gdi_transitions(self):
        rustc = shutil.which("rustc")
        if rustc is None:
            self.skipTest("rustc is required")
        source = (ROOT / "src/server/portable_service.rs").read_text()
        start = source.index("    fn run_capture(shmem: Arc<SharedMemory>) {")
        end = source.index('\n    #[tokio::main', start)
        capture_loop = source[start:end].replace("std::thread::sleep", "test_sleep")
        capture_loop = capture_loop.replace(
            "last_desktop_check.elapsed()", "Duration::from_secs(1)"
        )
        capture_loop = capture_loop.replace(
            "first_frame_started.elapsed()", "test_first_frame_elapsed(first_frame_started)"
        )
        capture_loop = capture_loop.replace(
            "utils::increase_counter(shmem.as_ptr().add(ADDR_CAPTURE_FRAME_COUNTER));",
            "publish_and_consume(&shmem);",
        )
        utils = source[source.index("mod utils {"):source.index("// functions called in separate SYSTEM")]
        params_start = source.index("#[repr(C)]\npub struct CapturerPara")
        params = source[params_start:source.index("#[cfg(test)]", params_start)]
        client_start = source.index("    pub struct CapturerPortable {")
        client = source[client_start:source.index("    pub(super) fn start_ipc_server", client_start)]
        display_source = (ROOT / "libs/scrap/src/common/dxgi.rs").read_text()
        display_start = display_source.index("    pub fn all() -> io::Result<Vec<Display>>")
        display_end = display_source.index("    fn all_()", display_start)
        enumerate_displays = display_source[display_start:display_end]
        service_source = (ROOT / "src/server/display_service.rs").read_text()
        dummy_start = service_source.index("const DUMMY_DISPLAY_SIDE_MAX_SIZE:")
        dummy_end = service_source.index(";", dummy_start) + 1
        missing_start = service_source.index("fn no_displays(")
        missing_end = service_source.index("\n#[inline]", missing_start)
        classify_displays = service_source[dummy_start:dummy_end] + "\n"
        classify_displays += service_source[missing_start:missing_end]
        platform_source = (ROOT / "src/platform/mod.rs").read_text()
        state_start = platform_source.index("#[derive(Default)]\npub(crate) struct CaptureSessionState")
        state_end = platform_source.index("#[cfg(any(windows, test))]\n#[derive(Debug", state_start)
        session_state = platform_source[state_start:state_end]
        windows_source = (ROOT / "src/platform/windows.rs").read_text()
        switch_start = windows_source.index("pub fn try_change_desktop() -> bool")
        switch_end = windows_source.index("\nfn share_rdp()", switch_start)
        try_change_desktop = windows_source[switch_start:switch_end]
        policy = ROOT / "src/server/display_service/headless_recovery.rs"
        harness = f'#[path = "{policy.as_posix()}"] mod headless_recovery;\n'
        harness += session_state
        harness += r'''
extern crate self as log;
#[macro_export] macro_rules! error { ($($arg:tt)*) => { () }; }
#[macro_export] macro_rules! warn { ($($arg:tt)*) => { () }; }
#[macro_export] macro_rules! info { ($($arg:tt)*) => { () }; }
use std::{
    cell::UnsafeCell,
    io::ErrorKind,
    sync::{atomic::{AtomicBool, AtomicI32, AtomicU16, AtomicUsize, Ordering}, Arc, Mutex},
    time::{Duration, Instant},
};
use std::slice;
static SHMEM: Mutex<Option<SharedMemory>> = Mutex::new(None);
static EXIT: Mutex<bool> = Mutex::new(false);
static TEST_LOCK: Mutex<()> = Mutex::new(());
#[derive(Default)]
struct State {
    missing: usize, enumeration_errors: usize, capture_errors: usize,
    gdi: bool, creations: usize, frames: usize, sleeps: usize,
    fail_gdi_once: bool, interrupt_after_first: bool, stop_after: usize,
    force_gdi: bool, dxgi_creations: usize, gdi_creations: usize, timeout_ms: u128,
    change_desktop_after_first: bool, desktop_switch_failures: usize, inactive_switches: usize,
    desktop_switches: usize, frames_on_previous_desktop: usize,
    stall_dxgi: bool, stalled_frames: usize,
    reconnect_after_first: bool, session_state_initially_unavailable: bool,
    frames_on_previous_connection: usize,
    defer_frame_consumption: bool, first_frame_accepted: Option<bool>,
    probe_gdi_fallback: bool, gdi_fallback_error: Option<ErrorKind>,
    other_display_first: bool, opened_display: Option<&'static str>,
}
static STATE: Mutex<State> = Mutex::new(State {
    missing: 0, enumeration_errors: 0, capture_errors: 0, gdi: false,
    creations: 0, frames: 0, sleeps: 0, fail_gdi_once: false,
    interrupt_after_first: false, stop_after: 0,
    force_gdi: false, dxgi_creations: 0, gdi_creations: 0, timeout_ms: 0,
    change_desktop_after_first: false, desktop_switch_failures: 0, inactive_switches: 0,
    desktop_switches: 0, frames_on_previous_desktop: 0,
    stall_dxgi: false, stalled_frames: 0,
    reconnect_after_first: false, session_state_initially_unavailable: false,
    frames_on_previous_connection: 0,
    defer_frame_consumption: false, first_frame_accepted: None,
    probe_gdi_fallback: false, gdi_fallback_error: None,
    other_display_first: false, opened_display: None,
});
const ADDR_CAPTURER_PARA: usize = 0;
const CCHDEVICENAME: usize = 32;
const ADDR_CAPTURE_FRAME_INFO: usize = std::mem::size_of::<CapturerPara>();
const ADDR_CAPTURE_WOULDBLOCK: usize = ADDR_CAPTURE_FRAME_INFO + std::mem::size_of::<FrameInfo>();
const ADDR_CAPTURE_FRAME_COUNTER: usize = ADDR_CAPTURE_WOULDBLOCK + std::mem::size_of::<i32>();
const ADDR_CAPTURE_FRAME: usize = (ADDR_CAPTURE_FRAME_COUNTER + 8).next_multiple_of(64);
const MAX_DXGI_FAIL_TIME: usize = 5;
const CAPTURE_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
const CAPTURE_DESKTOP_CHECK_INTERVAL: Duration = Duration::from_millis(250);
mod video_qos { pub const MAX_FPS: u32 = 120; pub const MIN_FPS: u32 = 1; }
const TRUE: i32 = 1;
const FALSE: i32 = 0;
#[derive(Clone)]
struct SharedMemory { words: Arc<Vec<UnsafeCell<usize>>> }
// Access to the test mapping is serialized by TEST_LOCK.
unsafe impl Send for SharedMemory {}
impl SharedMemory {
    fn new() -> Self { Self { words: Arc::new((0..128).map(|_| UnsafeCell::new(0)).collect()) } }
    fn as_ptr(&self) -> *mut u8 { self.words[0].get().cast() }
    fn len(&self) -> usize { self.words.len() * std::mem::size_of::<usize>() }
    fn commit_prefix(&self, length: usize) -> std::io::Result<()> {
        if length > self.len() { return Err(ErrorKind::InvalidInput.into()); }
        Ok(())
    }
    fn write(&self, addr: usize, data: &[u8]) {
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.as_ptr().add(addr), data.len()); }
        if addr == ADDR_CAPTURE_FRAME {
            let mut state = STATE.lock().unwrap();
            state.frames += 1;
            if state.interrupt_after_first && state.frames == 1 {
                state.missing = 2;
                state.capture_errors = 1;
            }
            if state.frames >= state.stop_after.max(1) { *EXIT.lock().unwrap() = true; }
        }
    }
}
fn test_sleep(_: Duration) {
    let mut state = STATE.lock().unwrap();
    state.sleeps += 1;
    // Bound an accidentally busy retry and simulate application shutdown.
    if state.sleeps >= 32 { *EXIT.lock().unwrap() = true; }
    let consume_pending = state.defer_frame_consumption && state.frames == 1
        && state.first_frame_accepted.is_none();
    let probe_gdi_fallback = state.probe_gdi_fallback && state.gdi_fallback_error.is_none();
    drop(state);
    if consume_pending {
        let mut capture = CapturerPortable {
            request: 1, width: 1, height: 1, pixels: Vec::new(),
        };
        let accepted = match capture.frame(Duration::from_millis(8)) {
            Ok(_) => true,
            Err(error) if error.kind() == ErrorKind::WouldBlock => false,
            Err(error) => panic!("unexpected capture error: {error}"),
        };
        STATE.lock().unwrap().first_frame_accepted = Some(accepted);
    }
    if probe_gdi_fallback {
        let mut capture = CapturerPortable {
            request: 1, width: 1, height: 1, pixels: Vec::new(),
        };
        let Err(error) = capture.frame(Duration::from_millis(8)) else {
            panic!("expected no frame while falling back to GDI");
        };
        STATE.lock().unwrap().gdi_fallback_error = Some(error.kind());
    }
}
fn test_first_frame_elapsed(started: Instant) -> Duration {
    let state = STATE.lock().unwrap();
    if state.stalled_frames > 0 && state.desktop_switches == 0 {
        CAPTURE_FIRST_FRAME_TIMEOUT
    } else {
        started.elapsed()
    }
}
fn publish_and_consume(memory: &SharedMemory) {
    let counter = unsafe { memory.as_ptr().add(ADDR_CAPTURE_FRAME_COUNTER) };
    utils::increase_counter(counter);
    if !STATE.lock().unwrap().defer_frame_consumption {
        utils::counter_ready(counter);
    }
}
fn is_valid_capture_frame_length(shmem_len: usize, frame_len: usize) -> bool {
    frame_len != 0 && frame_len <= shmem_len - ADDR_CAPTURE_FRAME
}
mod crate_platform {
    use super::{State, STATE};
    pub(crate) use super::CaptureSessionState;
    pub use windows::try_change_desktop;

    pub fn desktop_mismatch(state: &State) -> bool {
        state.change_desktop_after_first && state.frames > 0 && state.desktop_switches == 0
    }

    pub fn reconnected(state: &State) -> bool {
        state.reconnect_after_first && state.frames > 0
    }

    pub struct Resolution { pub width: i32, pub height: i32 }

    pub fn resolutions(name: &str) -> Vec<Resolution> {
        match name {
            "low-mode-monitor" => vec![Resolution { width: 1920, height: 1080 }],
            _ => vec![Resolution { width: 800, height: 600 }],
        }
    }

    pub mod windows {
        use std::{io, sync::{LazyLock, Mutex}, time::Instant};
        use super::super::{FALSE, TRUE};

        static SUPPRESS: LazyLock<Mutex<Instant>> = LazyLock::new(|| Mutex::new(Instant::now()));

        #[allow(non_snake_case)]
        unsafe fn inputDesktopSelected() -> i32 {
            if desktop_changed() { FALSE } else { TRUE }
        }

        #[allow(non_snake_case)]
        unsafe fn selectInputDesktop() -> i32 {
            let mut state = super::STATE.lock().unwrap();
            if state.desktop_switch_failures > 0 {
                state.desktop_switch_failures -= 1;
                return FALSE;
            }
            if state.inactive_switches > 0 {
                state.inactive_switches -= 1;
                return TRUE;
            }
            state.desktop_switches += 1;
            TRUE
        }

'''
        harness += try_change_desktop
        harness += r'''
        pub fn desktop_changed() -> bool {
            super::desktop_mismatch(&super::STATE.lock().unwrap())
        }

        pub fn current_capture_session_state() -> super::CaptureSessionState {
            let state = super::STATE.lock().unwrap();
            if state.session_state_initially_unavailable && state.frames == 0 {
                return super::CaptureSessionState::default();
            }
            super::CaptureSessionState {
                disconnected: Some(false),
                lock_flag: Some(1),
                connection_times: Some(if super::reconnected(&state) { (3, 2) } else { (1, 0) }),
            }
        }
    }
}
use crate_platform as platform;
const REQUESTED_DISPLAY: &str = r"\\.\DISPLAY1";
const OTHER_DISPLAY: &str = r"\\.\DISPLAY2";
struct Display(&'static str);
impl Display {
    fn width(&self) -> usize { if self.0 == "wide-monitor" { 1920 } else { 1 } }
    fn height(&self) -> usize { 1 }
    fn name(&self) -> String { self.0.to_owned() }
}
mod display_service {
    use super::*;
    pub fn try_get_displays() -> std::io::Result<Vec<Display>> {
        let mut state = STATE.lock().unwrap();
        if state.enumeration_errors > 0 {
            state.enumeration_errors -= 1;
            return Err(std::io::ErrorKind::Other.into());
        }
        if state.missing > 0 { state.missing -= 1; return Ok(vec![]); }
        if state.other_display_first {
            let mut displays = vec![Display(OTHER_DISPLAY)];
            if state.sleeps > 0 { displays.push(Display(REQUESTED_DISPLAY)); }
            return Ok(displays);
        }
        Ok(vec![Display(REQUESTED_DISPLAY)])
    }
}
struct Capturer { gdi: bool, opened_after_reconnect: bool }
impl Capturer {
    fn new_with_gdi(display: Display, force_gdi: bool) -> std::io::Result<Self> {
        let mut state = STATE.lock().unwrap();
        state.creations += 1;
        state.opened_display = Some(display.0);
        if force_gdi {
            state.gdi_creations += 1;
            if state.fail_gdi_once {
                state.fail_gdi_once = false;
                return Err(std::io::ErrorKind::Other.into());
            }
        } else {
            state.dxgi_creations += 1;
        }
        Ok(Self { gdi: force_gdi || state.gdi, opened_after_reconnect: platform::reconnected(&state) })
    }
    fn is_gdi(&self) -> bool { self.gdi }
    fn set_gdi(&mut self) -> bool {
        let mut state = STATE.lock().unwrap();
        if state.fail_gdi_once { state.fail_gdi_once = false; return false; }
        self.gdi = true; true
    }
    fn frame(&mut self, timeout: Duration) -> std::io::Result<Frame<'_>> {
        let mut state = STATE.lock().unwrap();
        state.timeout_ms = timeout.as_millis();
        if platform::desktop_mismatch(&state) {
            state.frames_on_previous_desktop += 1;
        }
        if platform::reconnected(&state) && !self.opened_after_reconnect {
            state.frames_on_previous_connection += 1;
        }
        if !self.gdi && state.stall_dxgi && state.desktop_switches == 0 {
            state.stalled_frames += 1;
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        if state.capture_errors > 0 {
            state.capture_errors -= 1;
            return Err(std::io::ErrorKind::Other.into());
        }
        Ok(Frame::PixelBuffer(PixelBuffer::with_BGRA(&[0, 0, 0, 255], 1, 1)))
    }
}
struct PixelBuffer<'a>(&'a [u8]);
impl<'a> PixelBuffer<'a> {
    fn with_BGRA(data: &'a [u8], _: usize, _: usize) -> Self { Self(data) }
    fn data(&self) -> &[u8] { self.0 }
}
enum Frame<'a> { PixelBuffer(PixelBuffer<'a>), Texture(()) }
trait TraitCapturer {
    fn frame(&mut self, timeout: Duration) -> std::io::Result<Frame<'_>>;
    fn is_gdi(&self) -> bool;
    fn set_gdi(&mut self) -> bool;
}
'''
        harness += classify_displays + params + utils + client + capture_loop
        harness += r'''
#[test] fn several_placeholder_outputs_do_not_prevent_headless_recovery() {
    assert!(no_displays(&[]));
    assert!(no_displays(&[Display(REQUESTED_DISPLAY), Display(OTHER_DISPLAY)]));
}
#[test] fn any_usable_output_avoids_adding_a_virtual_display() {
    for usable in [Display("wide-monitor"), Display("low-mode-monitor")] {
        assert!(!no_displays(&[Display(REQUESTED_DISPLAY), usable]));
    }
}
fn exercise(state: State) {
    let mem = Arc::new(SharedMemory::new());
    let params = utils::capture_params(&mem);
    params.set_display_name(REQUESTED_DISPLAY);
    params.force_gdi.store(state.force_gdi, Ordering::Relaxed);
    params.timeout_ms.store(8, Ordering::Relaxed);
    params.request.store(1, Ordering::Release);
    *STATE.lock().unwrap() = state;
    *EXIT.lock().unwrap() = false;
    run_capture(mem);
}
#[test] fn empty_and_failed_enumeration_then_display_returns() {
    let _guard = TEST_LOCK.lock().unwrap();
    exercise(State { missing: 2, enumeration_errors: 1, ..State::default() });
    let state = STATE.lock().unwrap();
    assert_eq!(state.frames, 1);
    assert_eq!(state.sleeps, 3);
    assert_eq!(state.timeout_ms, 8);
}
#[test] fn invalid_gdi_dc_is_recreated() {
    let _guard = TEST_LOCK.lock().unwrap();
    exercise(State { gdi: true, capture_errors: 1, ..State::default() });
    let state = STATE.lock().unwrap();
    assert_eq!(state.frames, 1);
    assert_eq!(state.creations, 2);
}
#[test] fn a_reordered_output_is_never_captured_in_place_of_the_requested_display() {
    let observed = {
        let _guard = TEST_LOCK.lock().unwrap();
        exercise(State { other_display_first: true, ..State::default() });
        let state = STATE.lock().unwrap();
        (state.opened_display, state.sleeps, state.frames)
    };
    assert_eq!(observed, (Some(REQUESTED_DISPLAY), 1, 1));
}
#[test] fn live_capture_survives_display_loss_and_return() {
    let _guard = TEST_LOCK.lock().unwrap();
    exercise(State { gdi: true, interrupt_after_first: true, stop_after: 2,
        ..State::default() });
    let state = STATE.lock().unwrap();
    assert_eq!(state.frames, 2);
    assert_eq!(state.creations, 2);
    assert_eq!(state.missing, 0);
}
#[test] fn desktop_switch_recovers_even_when_the_old_capture_still_returns_frames() {
    let guard = TEST_LOCK.lock().unwrap();
    exercise(State {
        gdi: true,
        change_desktop_after_first: true,
        desktop_switch_failures: 2,
        stop_after: 2,
        ..State::default()
    });
    let state = std::mem::take(&mut *STATE.lock().unwrap());
    drop(guard);
    assert_eq!(state.frames, 2);
    assert_eq!(state.frames_on_previous_desktop, 0);
    assert_eq!(state.desktop_switch_failures, 0);
    assert_eq!(state.desktop_switches, 1);
    assert_eq!(state.creations, 2);
}
#[test] fn attaching_to_an_inactive_desktop_does_not_resume_capture() {
    let guard = TEST_LOCK.lock().unwrap();
    exercise(State {
        change_desktop_after_first: true,
        inactive_switches: 1,
        stop_after: 2,
        ..State::default()
    });
    let state = std::mem::take(&mut *STATE.lock().unwrap());
    drop(guard);
    assert_eq!(state.frames, 2);
    assert_eq!(state.frames_on_previous_desktop, 0);
    assert_eq!(state.inactive_switches, 0);
    assert_eq!(state.desktop_switches, 1);
    assert_eq!(state.creations, 2);
}
#[test] fn rdp_reconnect_reopens_capture_on_the_same_named_desktop() {
    let guard = TEST_LOCK.lock().unwrap();
    let captures = [false, true].map(|session_state_initially_unavailable| {
        exercise(State {
            reconnect_after_first: true,
            session_state_initially_unavailable,
            stop_after: 2,
            ..State::default()
        });
        std::mem::take(&mut *STATE.lock().unwrap())
    });
    drop(guard);
    for state in captures {
        assert_eq!(state.frames, 2);
        assert_eq!(state.desktop_switches, 0);
        assert_eq!(state.frames_on_previous_connection, 0);
        assert_eq!(state.creations, 2);
    }
}
#[test] fn rdp_reconnect_discards_a_pending_frame_from_the_old_capture() {
    let guard = TEST_LOCK.lock().unwrap();
    let memory = SharedMemory::new();
    *SHMEM.lock().unwrap() = Some(memory.clone());
    let params = utils::capture_params(&memory);
    params.set_display_name(REQUESTED_DISPLAY);
    params.request.store(1, Ordering::Release);
    *STATE.lock().unwrap() = State {
        reconnect_after_first: true,
        defer_frame_consumption: true,
        stop_after: 2,
        ..State::default()
    };
    *EXIT.lock().unwrap() = false;
    run_capture(Arc::new(memory));
    let mut capture = CapturerPortable {
        request: 1, width: 1, height: 1, pixels: Vec::new(),
    };
    let recovered = capture.frame(Duration::from_millis(8)).is_ok();
    *SHMEM.lock().unwrap() = None;
    let state = std::mem::take(&mut *STATE.lock().unwrap());
    drop(guard);
    assert_eq!(state.first_frame_accepted, Some(false));
    assert!(recovered);
    assert_eq!(state.frames, 2);
    assert_eq!(state.creations, 2);
}
#[test] fn failed_gdi_fallback_does_not_kill_agent() {
    let _guard = TEST_LOCK.lock().unwrap();
    exercise(State { capture_errors: 6, fail_gdi_once: true, ..State::default() });
    let state = STATE.lock().unwrap();
    assert_eq!(state.frames, 1);
    assert_eq!(state.dxgi_creations, 1);
    assert_eq!(state.gdi_creations, 2);
}
#[test] fn dxgi_errors_keep_the_same_request_while_the_agent_falls_back_to_gdi() {
    let guard = TEST_LOCK.lock().unwrap();
    let memory = SharedMemory::new();
    *SHMEM.lock().unwrap() = Some(memory.clone());
    let mut capture = CapturerPortable::new(REQUESTED_DISPLAY, (1, 1), false);
    *STATE.lock().unwrap() = State {
        capture_errors: MAX_DXGI_FAIL_TIME + 1,
        probe_gdi_fallback: true,
        defer_frame_consumption: true,
        ..State::default()
    };
    *EXIT.lock().unwrap() = false;
    run_capture(Arc::new(memory));
    let recovered = capture.frame(Duration::from_millis(8)).is_ok();
    *SHMEM.lock().unwrap() = None;
    let state = std::mem::take(&mut *STATE.lock().unwrap());
    drop(guard);
    assert_eq!(state.gdi_fallback_error, Some(ErrorKind::WouldBlock));
    assert!(recovered);
    assert_eq!(state.dxgi_creations, 1);
    assert_eq!(state.gdi_creations, 1);
}
#[test] fn transient_gdi_failure_does_not_restart_stalled_dxgi() {
    let guard = TEST_LOCK.lock().unwrap();
    exercise(State {
        stall_dxgi: true, interrupt_after_first: true, stop_after: 2,
        ..State::default()
    });
    let state = std::mem::take(&mut *STATE.lock().unwrap());
    drop(guard);
    assert_eq!(state.frames, 2);
    assert_eq!(state.stalled_frames, 1);
    assert_eq!(state.dxgi_creations, 1);
    assert_eq!(state.gdi_creations, 1);
}
#[test] fn new_input_desktop_can_use_dxgi_after_a_gdi_fallback() {
    let guard = TEST_LOCK.lock().unwrap();
    exercise(State {
        stall_dxgi: true, change_desktop_after_first: true, stop_after: 2,
        ..State::default()
    });
    let state = std::mem::take(&mut *STATE.lock().unwrap());
    drop(guard);
    assert_eq!(state.frames, 2);
    assert_eq!(state.dxgi_creations, 2);
    assert_eq!(state.gdi_creations, 0);
    assert_eq!(state.desktop_switches, 1);
}
#[test] fn disabling_directx_survives_display_loss_and_gdi_failure() {
    let _guard = TEST_LOCK.lock().unwrap();
    exercise(State {
        force_gdi: true, fail_gdi_once: true, interrupt_after_first: true,
        stop_after: 2, ..State::default()
    });
    let state = STATE.lock().unwrap();
    assert_eq!(state.frames, 2);
    assert_eq!(state.dxgi_creations, 0);
    assert_eq!(state.gdi_creations, 3);
}
fn publish(request: usize, pixels: &[u8]) {
    let guard = SHMEM.lock().unwrap();
    let memory = guard.as_ref().unwrap();
    let counter = unsafe { memory.as_ptr().add(ADDR_CAPTURE_FRAME_COUNTER) };
    assert!(utils::counter_equal(counter));
    utils::set_frame_info(memory, FrameInfo {
        request,
        capture_generation: utils::capture_params(memory).capture_generation.load(Ordering::Relaxed),
        length: pixels.len(), width: 1, height: 1,
    });
    memory.write(ADDR_CAPTURE_FRAME, pixels);
    utils::increase_counter(counter);
}

#[test] fn published_frame_is_stable_when_the_slot_is_reused() {
    let _guard = TEST_LOCK.lock().unwrap();
    *STATE.lock().unwrap() = State::default();
    *SHMEM.lock().unwrap() = Some(SharedMemory::new());
    let mut capture = CapturerPortable::new(REQUESTED_DISPLAY, (1, 1), false);
    publish(1, &[1, 2, 3, 4]);
    let Frame::PixelBuffer(frame) = capture.frame(Duration::from_millis(8)).unwrap() else { panic!() };
    publish(1, &[5, 6, 7, 8]);
    assert_eq!(frame.data(), &[1, 2, 3, 4]);
    *SHMEM.lock().unwrap() = None;
    assert_eq!(frame.data(), &[1, 2, 3, 4]);
}

#[test] fn transient_display_loss_during_setup_does_not_reject_returning_frames() {
    let _guard = TEST_LOCK.lock().unwrap();
    *STATE.lock().unwrap() = State::default();
    let displays = display_service::try_get_displays().unwrap();
    let display = &displays[0];
    *STATE.lock().unwrap() = State { missing: 1, ..State::default() };
    *SHMEM.lock().unwrap() = Some(SharedMemory::new());
    let mut capture = CapturerPortable::new(&display.name(), (display.width(), display.height()), false);
    publish(1, &[1, 2, 3, 4]);
    let Frame::PixelBuffer(frame) = capture.frame(Duration::from_millis(8)).unwrap() else { panic!() };
    assert_eq!(frame.data(), &[1, 2, 3, 4]);
}

#[test] fn frame_from_a_resized_display_requests_capture_rebuild() {
    let _guard = TEST_LOCK.lock().unwrap();
    *SHMEM.lock().unwrap() = Some(SharedMemory::new());
    let mut old = CapturerPortable::new(REQUESTED_DISPLAY, (2, 2), false);
    publish(1, &[1, 2, 3, 4]);
    assert!(matches!(old.frame(Duration::from_millis(8)), Err(err) if err.kind() == ErrorKind::InvalidData));
    let mut capture = CapturerPortable::new(REQUESTED_DISPLAY, (1, 1), false);
    publish(2, &[5, 6, 7, 8]);
    let Frame::PixelBuffer(frame) = capture.frame(Duration::from_millis(8)).unwrap() else { panic!() };
    assert_eq!(frame.data(), &[5, 6, 7, 8]);
}

#[test] fn capture_restart_discards_a_pending_frame_from_the_previous_request() {
    let _guard = TEST_LOCK.lock().unwrap();
    *STATE.lock().unwrap() = State::default();
    *SHMEM.lock().unwrap() = Some(SharedMemory::new());
    let mut old = CapturerPortable::new(REQUESTED_DISPLAY, (1, 1), false);
    publish(1, &[1, 2, 3, 4]);
    let mut capture = CapturerPortable::new(REQUESTED_DISPLAY, (1, 1), false);
    assert!(matches!(
        capture.frame(Duration::from_millis(8)), Err(err) if err.kind() == ErrorKind::WouldBlock
    ));
    publish(2, &[5, 6, 7, 8]);
    assert!(matches!(old.frame(Duration::from_millis(8)), Err(err) if err.kind() == ErrorKind::WouldBlock));
    let Frame::PixelBuffer(frame) = capture.frame(Duration::from_millis(8)).unwrap() else { panic!() };
    assert_eq!(frame.data(), &[5, 6, 7, 8]);
}

#[test] fn disconnected_session_keeps_retrying_until_shutdown() {
    let _guard = TEST_LOCK.lock().unwrap();
    exercise(State { missing: 100, ..State::default() });
    let state = STATE.lock().unwrap();
    assert_eq!(state.frames, 0);
    assert_eq!(state.sleeps, 32);
}

mod display_enumeration {
    use std::{cell::RefCell, io};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Output {
        id: u16,
        origin: (i32, i32),
        width: usize,
        height: usize,
    }

    thread_local! {
        static GDI: RefCell<Vec<Output>> = const { RefCell::new(Vec::new()) };
        static DETACHED: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
        static DXGI: RefCell<Option<Vec<Output>>> = const { RefCell::new(None) };
    }

    mod dxgi {
        pub(super) struct Display {
            pub(super) output: super::Output,
            pub(super) gdi: bool,
        }
        impl Display {
            pub fn name(&self) -> &[u16] { std::slice::from_ref(&self.output.id) }
        }
        pub struct Displays;
        impl Displays {
            pub(super) fn get_from_gdi() -> (Vec<Display>, Vec<Vec<u16>>) {
                let active = super::GDI.with(|outputs| outputs.borrow().iter().copied()
                    .map(|output| Display { output, gdi: true }).collect());
                let detached = super::DETACHED.with(|outputs| outputs.borrow().iter()
                    .map(|id| vec![*id]).collect());
                (active, detached)
            }
        }
    }

    struct Display(dxgi::Display);
    impl Display {
        fn origin(&self) -> (i32, i32) { self.0.output.origin }
        fn width(&self) -> usize { self.0.output.width }
        fn height(&self) -> usize { self.0.output.height }

        fn all_() -> io::Result<Vec<Self>> {
            DXGI.with(|ids| {
                Ok(ids.borrow().as_ref().ok_or(io::ErrorKind::NotFound)?
                   .iter().copied().map(|output| Display(dxgi::Display { output, gdi: false })).collect())
            })
        }
'''
        harness += enumerate_displays
        harness += r'''
    }

    fn snapshots(gdi: Vec<Output>, dxgi: Option<Vec<Output>>) -> Vec<(Output, bool)> {
        GDI.with(|outputs| outputs.replace(gdi));
        DXGI.with(|outputs| outputs.replace(dxgi));
        Display::all().unwrap().into_iter().map(|d| (d.0.output, d.0.gdi)).collect()
    }

    fn enumerate(gdi: Vec<u16>, dxgi: Option<Vec<u16>>) -> Vec<(u16, bool)> {
        let outputs = |ids: Vec<u16>| ids.into_iter()
            .map(|id| Output { id, origin: (0, 0), width: 1920, height: 1080 }).collect();
        snapshots(outputs(gdi), dxgi.map(outputs))
            .into_iter()
            .map(|(output, gdi)| (output.id, gdi))
            .collect()
    }

    #[test] fn virtual_output_reported_only_by_gdi_remains_available() {
        assert_eq!(enumerate(vec![1, 2], Some(vec![1])), vec![(1, false), (2, true)]);
        assert_eq!(enumerate(vec![1, 2], Some(vec![1, 3])), vec![(1, false), (2, true), (3, false)]);
    }

    #[test] fn shared_outputs_use_dxgi_in_desktop_order() {
        assert_eq!(enumerate(vec![2, 1], Some(vec![1, 2])), vec![(2, false), (1, false)]);
        assert_eq!(enumerate(vec![2, 1], None), vec![(2, true), (1, true)]);
        assert_eq!(enumerate(vec![], Some(vec![1])), vec![(1, false)]);
    }

    #[test] fn stale_dxgi_geometry_does_not_replace_the_current_desktop() {
        let current = Output { id: 1, origin: (0, 0), width: 1920, height: 1080 };
        let stale_size = Output { width: 1280, height: 720, ..current };
        let stale_origin = Output { origin: (1920, 0), ..current };
        let other = Output { id: 2, origin: (1920, 0), width: 1280, height: 720 };
        assert_eq!(
            snapshots(vec![current], Some(vec![stale_size, stale_origin, other])),
            vec![(current, true), (other, false)],
        );
        assert_eq!(snapshots(vec![current], Some(vec![current])), vec![(current, false)]);
    }

    #[test] fn detached_output_is_not_restored_by_stale_dxgi() {
        DETACHED.with(|outputs| outputs.replace(vec![1]));
        assert_eq!(enumerate(vec![2], Some(vec![1, 2, 3])), vec![(2, false), (3, false)]);
        assert_eq!(enumerate(vec![], Some(vec![1])), vec![]);

        DETACHED.with(|outputs| outputs.replace(vec![]));
        assert_eq!(enumerate(vec![1, 2], Some(vec![1, 2])), vec![(1, false), (2, false)]);
    }
}
'''
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            test_file = directory / "capture_recovery.rs"
            executable = directory / ("capture_recovery.exe" if os.name == "nt" else "capture_recovery")
            test_file.write_text(harness)
            result = subprocess.run(
                [rustc, "--edition=2021", "--test", str(test_file), "-o", str(executable)],
                capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            subprocess.run([str(executable)], check=True)


if __name__ == "__main__":
    unittest.main()
