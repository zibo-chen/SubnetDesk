// 24FPS (actually 23.976FPS) is what video professionals ages ago determined to be the
// slowest playback rate that still looks smooth enough to feel real.
// Our eyes can see a slight difference and even though 30FPS actually shows
// more information and is more realistic.
// 60FPS is commonly used in game, teamviewer 12 support this for video editing user.

// how to capture with mouse cursor:
// https://docs.microsoft.com/zh-cn/windows/win32/direct3ddxgi/desktop-dup-api?redirectedfrom=MSDN

// RECORD: The following Project has implemented audio capture, hardware codec and mouse cursor drawn.
// https://github.com/PHZ76/DesktopSharing

// dxgi memory leak issue
// https://stackoverflow.com/questions/47801238/memory-leak-in-creating-direct2d-device
// but per my test, it is more related to AcquireNextFrame,
// https://forums.developer.nvidia.com/t/dxgi-outputduplication-memory-leak-when-using-nv-but-not-amd-drivers/108582

// to-do:
// https://slhck.info/video/2017/03/01/rate-control.html

use super::{display_service::check_display_changed, service::ServiceTmpl, video_qos::VideoQoS, *};
#[cfg(target_os = "linux")]
use crate::common::SimpleCallOnReturn;
#[cfg(target_os = "linux")]
use crate::platform::linux::is_x11;
use crate::privacy_mode::{get_privacy_mode_conn_id, INVALID_PRIVACY_MODE_CONN_ID};
#[cfg(windows)]
use crate::{
    platform::windows::is_process_consent_running,
    privacy_mode::{is_current_privacy_mode_impl, PRIVACY_MODE_IMPL_WIN_MAG},
    ui_interface::is_installed,
};
use hbb_common::{anyhow::anyhow, config};
#[cfg(feature = "hwcodec")]
use scrap::hwcodec::{HwRamEncoder, HwRamEncoderConfig};
#[cfg(feature = "vram")]
use scrap::vram::{VRamEncoder, VRamEncoderConfig};
#[cfg(not(windows))]
use scrap::Capturer;
use scrap::{
    aom::AomEncoderConfig,
    codec::{Encoder, EncoderCfg},
    record::{Recorder, RecorderContext},
    vpxcodec::{VpxEncoderConfig, VpxVideoCodecId},
    CodecFormat, Display, EncodeInput, TraitCapturer, TraitPixelBuffer,
};
#[cfg(windows)]
use std::sync::Once;
use std::{
    collections::HashSet,
    io::ErrorKind::WouldBlock,
    ops::{Deref, DerefMut},
    sync::mpsc,
    time::{self, Duration, Instant},
};

#[cfg(any(windows, test))]
pub(super) const CAPTURE_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);

#[cfg(any(windows, test))]
fn dxgi_first_frame_timed_out(started: Option<Instant>, now: Instant) -> bool {
    started.is_some_and(|started| now.duration_since(started) >= CAPTURE_FIRST_FRAME_TIMEOUT)
}

#[cfg(test)]
#[test]
fn dxgi_first_frame_timeout_is_independent_of_capture_rate() {
    let start = Instant::now();
    for fps in [30, 60, 120] {
        for frame in 0..(3 * fps) {
            let now = start + Duration::from_nanos(frame * 1_000_000_000 / fps);
            assert!(!dxgi_first_frame_timed_out(Some(start), now));
        }
    }
    let deadline = start + CAPTURE_FIRST_FRAME_TIMEOUT;
    assert!(dxgi_first_frame_timed_out(Some(start), deadline));
    assert!(!dxgi_first_frame_timed_out(None, deadline));
}

fn next_capture_deadline(previous: Instant, period: Duration, finished: Instant) -> Instant {
    let deadline = previous + period;
    // Keep the cadence through short overruns. After missing a whole slot,
    // start a new cadence so the loop does not send a burst to catch up.
    if finished >= deadline + period {
        finished
    } else {
        deadline
    }
}

#[cfg(test)]
#[test]
fn capture_pacing_absorbs_jitter_but_resets_after_a_missed_frame() {
    let start = Instant::now();
    let period = Duration::from_nanos(1_000_000_000 / 120);
    let mut deadline = start;
    let mut now = start;
    for frame in 0..120 {
        let processing = Duration::from_millis(if frame % 2 == 0 { 9 } else { 7 });
        let finished = now + processing;
        deadline = next_capture_deadline(deadline, period, finished);
        now = deadline.max(finished);
    }
    assert_eq!(now, start + period * 120);

    let stalled = now + Duration::from_millis(40);
    let deadline = next_capture_deadline(deadline, period, stalled);
    assert_eq!(deadline, stalled);
    assert_eq!(
        next_capture_deadline(deadline, period, stalled + Duration::from_millis(7)),
        stalled + period,
    );
}

pub const OPTION_REFRESH: &'static str = "refresh";

pub(super) fn frame_timing_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("SUBNETDESK_VIDEO_TIMING").is_some())
}

#[derive(Default)]
pub(super) struct FrameStageSamples(Vec<u64>);

impl FrameStageSamples {
    pub(super) fn push(&mut self, duration: Duration) {
        self.0.push(duration.as_micros() as u64);
    }

    pub(super) fn report_and_clear(&mut self) -> String {
        let n = self.0.len();
        if n == 0 {
            return "0:-:-:-".to_string();
        }
        self.0.sort_unstable();
        let average = self.0.iter().sum::<u64>() / n as u64;
        let p95 = self.0[(n * 95).div_ceil(100) - 1];
        let max = self.0[n - 1];
        self.0.clear();
        format!("{n}:{average}:{p95}:{max}")
    }
}

#[derive(Default)]
struct CaptureTimings {
    captured: FrameStageSamples,
    no_frame: FrameStageSamples,
    prepare: FrameStageSamples,
    encode: FrameStageSamples,
    handoff: FrameStageSamples,
    cadence: FrameStageSamples,
}


type VideoSourceKey = (VideoSource, usize);
type FrameFetched = (i32, Option<Instant>);

lazy_static::lazy_static! {
    static ref FRAME_FETCHED_NOTIFIERS: Mutex<HashMap<VideoSourceKey, mpsc::Sender<FrameFetched>>> = Default::default();

    // Video source and display index -> connections awaiting the current frame.
    // Used to record which connections need to be notified when
    // 1. A new frame is received from a web client.
    //   Because web client does not send the display index in message `VideoReceived`.
    // 2. The client is closing.
    static ref DISPLAY_CONN_IDS: Mutex<HashMap<VideoSourceKey, HashSet<i32>>> = Default::default();
    static ref MONITOR_QOS: Mutex<VideoQoS> = Default::default();
    static ref CAMERA_QOS: Mutex<VideoQoS> = Default::default();
    pub static ref IS_UAC_RUNNING: Arc<Mutex<bool>> = Default::default();
    pub static ref IS_FOREGROUND_WINDOW_ELEVATED: Arc<Mutex<bool>> = Default::default();
    static ref SCREENSHOTS: Mutex<HashMap<(VideoSource, usize), Screenshot>> = Default::default();
}

struct Screenshot {
    sid: String,
    tx: Sender,
    restore_vram: bool,
}

#[inline]
pub fn notify_video_frame_fetched(
    source: VideoSource,
    display_idx: usize,
    conn_id: i32,
    frame_tm: Option<Instant>,
) {
    if let Some(notifier) = FRAME_FETCHED_NOTIFIERS
        .lock()
        .unwrap()
        .get(&(source, display_idx))
    {
        notifier.send((conn_id, frame_tm)).ok();
    }
}

#[inline]
pub fn notify_video_frame_fetched_by_conn_id(conn_id: i32, frame_tm: Option<Instant>) {
    let sources: Vec<VideoSourceKey> = {
        let display_conn_ids = DISPLAY_CONN_IDS.lock().unwrap();
        display_conn_ids
            .iter()
            .filter_map(|(source, conn_ids)| {
                if conn_ids.contains(&conn_id) {
                    Some(*source)
                } else {
                    None
                }
            })
            .collect()
    };
    let notifiers = FRAME_FETCHED_NOTIFIERS.lock().unwrap();
    for source in sources {
        if let Some(notifier) = notifiers.get(&source) {
            notifier.send((conn_id, frame_tm)).ok();
        }
    }
}

struct VideoFrameController {
    source: VideoSourceKey,
    receiver: mpsc::Receiver<FrameFetched>,
    cur: Instant,
    send_conn_ids: HashSet<i32>,
}

impl VideoFrameController {
    fn new(source: VideoSource, display_idx: usize) -> Self {
        let source = (source, display_idx);
        let (sender, receiver) = mpsc::channel();
        FRAME_FETCHED_NOTIFIERS
            .lock()
            .unwrap()
            .insert(source, sender);
        Self {
            source,
            receiver,
            cur: Instant::now(),
            send_conn_ids: HashSet::new(),
        }
    }

    fn reset(&mut self, captured_at: Instant) {
        self.cur = captured_at;
        self.send_conn_ids.clear();
    }

    fn send_frame(&mut self, enqueue: impl FnOnce() -> HashSet<i32>) {
        // A web client can acknowledge the frame as soon as it is enqueued.
        // Publish the recipients before acknowledgements can read the routing table.
        let mut awaiting = DISPLAY_CONN_IDS.lock().unwrap();
        self.send_conn_ids = enqueue();
        if !self.send_conn_ids.is_empty() {
            awaiting.insert(self.source, self.send_conn_ids.clone());
        }
    }

    fn try_wait_next(&self, fetched_conn_ids: &mut HashSet<i32>, timeout: Duration) {
        if fetched_conn_ids.len() >= self.send_conn_ids.len() {
            return;
        }
        let started = Instant::now();
        while started.elapsed() < timeout {
            let Ok((id, stamp)) = self
                .receiver
                .recv_timeout(timeout.saturating_sub(started.elapsed()))
            else {
                break;
            };
            if self.send_conn_ids.contains(&id) && stamp.map_or(true, |stamp| stamp >= self.cur) {
                fetched_conn_ids.insert(id);
                if fetched_conn_ids.len() == self.send_conn_ids.len() {
                    break;
                }
            }
        }
    }
}

impl Drop for VideoFrameController {
    fn drop(&mut self) {
        FRAME_FETCHED_NOTIFIERS.lock().unwrap().remove(&self.source);
        DISPLAY_CONN_IDS.lock().unwrap().remove(&self.source);
    }
}

#[cfg(test)]
#[test]
fn frame_fetches_are_matched_to_the_source_connection_and_current_frame() {
    let display = usize::MAX;
    let mut monitor = VideoFrameController::new(VideoSource::Monitor, display);
    let mut camera = VideoFrameController::new(VideoSource::Camera, display);
    let start = Instant::now();
    monitor.reset(start);
    camera.reset(start);
    monitor.send_frame(|| HashSet::from([1, 2]));
    camera.send_frame(|| HashSet::from([3]));

    notify_video_frame_fetched(
        VideoSource::Monitor,
        display,
        1,
        Some(start - Duration::from_millis(1)),
    );
    notify_video_frame_fetched(VideoSource::Monitor, display, 3, Some(start));
    notify_video_frame_fetched(VideoSource::Monitor, display, 2, Some(start));
    notify_video_frame_fetched(VideoSource::Camera, display, 3, Some(start));

    let mut fetched = HashSet::new();
    monitor.try_wait_next(&mut fetched, Duration::from_millis(20));
    assert_eq!(fetched, HashSet::from([2]));

    notify_video_frame_fetched_by_conn_id(1, None);
    monitor.try_wait_next(&mut fetched, Duration::from_millis(20));
    assert_eq!(fetched, HashSet::from([1, 2]));

    fetched.clear();
    camera.try_wait_next(&mut fetched, Duration::from_millis(20));
    assert_eq!(fetched, HashSet::from([3]));
}

#[cfg(test)]
#[test]
fn immediate_video_ack_waits_for_recipient_registration() {
    let conn_id = i32::MAX;
    let mut controller = VideoFrameController::new(VideoSource::Monitor, usize::MAX - 1);
    let service = GenericService::new("frame acknowledgement test".to_owned(), false);
    let (video_tx, mut video_rx) = hbb_common::tokio::sync::mpsc::unbounded_channel();
    service.on_subscribe(ConnInner::new(conn_id, None, Some(video_tx)));
    let (ack_ready_tx, ack_ready_rx) = mpsc::channel();

    let ack = std::thread::spawn(move || {
        let (_, msg) = video_rx.blocking_recv().unwrap();
        assert!(msg.has_video_frame());
        let locked = matches!(
            DISPLAY_CONN_IDS.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        );
        ack_ready_tx.send(locked).unwrap();
        notify_video_frame_fetched_by_conn_id(conn_id, Some(Instant::now()));
    });
    controller.reset(Instant::now());
    let mut msg = Message::new();
    msg.set_video_frame(VideoFrame::new());
    let mut registration_locked = false;
    // Keep the enqueue operation open until the acknowledgement is ready.
    // The worker acknowledges outside the enqueue operation to mirror the client.
    controller.send_frame(|| {
        let recipients = service.send_video_frame(msg);
        registration_locked = ack_ready_rx.recv_timeout(Duration::from_secs(1)) == Ok(true);
        recipients
    });

    let mut fetched = HashSet::new();
    controller.try_wait_next(&mut fetched, Duration::from_secs(1));
    ack.join().unwrap();
    assert!(registration_locked);
    assert_eq!(fetched, HashSet::from([conn_id]));
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum VideoSource {
    Monitor,
    Camera,
}

impl VideoSource {
    pub(super) fn qos(self) -> &'static Mutex<VideoQoS> {
        match self {
            Self::Monitor => &MONITOR_QOS,
            Self::Camera => &CAMERA_QOS,
        }
    }

    pub fn service_name_prefix(&self) -> &'static str {
        match self {
            VideoSource::Monitor => "monitor",
            VideoSource::Camera => "camera",
        }
    }

    pub fn is_monitor(&self) -> bool {
        matches!(self, VideoSource::Monitor)
    }

    pub fn is_camera(&self) -> bool {
        matches!(self, VideoSource::Camera)
    }
}

#[cfg(test)]
#[test]
fn an_independent_camera_session_does_not_throttle_the_desktop() {
    const ISOLATED: &str = "SUBNETDESK_TEST_SEPARATE_CAMERA_FPS";
    if std::env::var_os(ISOLATED).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "server::video_service::an_independent_camera_session_does_not_throttle_the_desktop",
            ])
            .env(ISOLATED, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let desktop = VideoSource::Monitor.qos();
    let camera = VideoSource::Camera.qos();
    desktop.lock().unwrap().on_connection_open(1);
    desktop.lock().unwrap().user_custom_fps(1, 120);
    camera.lock().unwrap().on_connection_open(2);
    camera.lock().unwrap().user_custom_fps(2, 30);
    camera.lock().unwrap().user_auto_adjust_fps(2, 15);

    assert_eq!(desktop.lock().unwrap().frame_rates([1].into_iter()).0, 120);
    assert_eq!(camera.lock().unwrap().frame_rates([2].into_iter()), (30, 15));

    camera.lock().unwrap().on_connection_close(2);
    assert_eq!(desktop.lock().unwrap().frame_rates([1].into_iter()).0, 120);

    desktop.lock().unwrap().on_connection_open(3);
    desktop.lock().unwrap().user_custom_fps(3, 60);
    assert_eq!(desktop.lock().unwrap().frame_rates([1, 3].into_iter()).0, 60);
}

fn display_frame_rates(service: &GenericService, qos: &VideoQoS) -> (u32, u32) {
    service.with_subscriber_ids(|ids| qos.frame_rates(ids))
}

#[test]
fn only_viewers_of_the_same_monitor_share_the_frame_rate_limit() {
    let first = GenericService::new("first monitor".to_owned(), true);
    let second = GenericService::new("second monitor".to_owned(), true);
    let fast = ConnInner::new(1, None, None);
    let slow = ConnInner::new(2, None, None);
    let mut qos = VideoQoS::default();
    qos.on_connection_open(fast.id());
    qos.on_connection_open(slow.id());
    qos.user_custom_fps(fast.id(), 120);
    qos.user_custom_fps(slow.id(), 30);
    qos.user_auto_adjust_fps(slow.id(), 15);
    first.on_subscribe(fast.clone());
    second.on_subscribe(slow.clone());
    assert_eq!(display_frame_rates(&first, &qos).0, 120);
    assert_eq!(display_frame_rates(&second, &qos), (30, 15));
    first.snapshot(|_| Ok(())).unwrap();
    second.snapshot(|_| Ok(())).unwrap();

    second.on_subscribe(fast.clone());
    first.on_unsubscribe(fast.id());
    assert_eq!(display_frame_rates(&second, &qos), (30, 15));

    first.on_subscribe(slow.clone());
    second.on_unsubscribe(slow.id());
    assert_eq!(display_frame_rates(&first, &qos), (30, 15));
    assert_eq!(display_frame_rates(&second, &qos).0, 120);
}

#[derive(Clone)]
pub struct VideoService {
    sp: GenericService,
    idx: usize,
    source: VideoSource,
}

impl Deref for VideoService {
    type Target = ServiceTmpl<ConnInner>;

    fn deref(&self) -> &Self::Target {
        &self.sp
    }
}

impl DerefMut for VideoService {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.sp
    }
}

pub fn get_service_name(source: VideoSource, idx: usize) -> String {
    format!("{}{}", source.service_name_prefix(), idx)
}

pub fn new(source: VideoSource, idx: usize) -> GenericService {
    let vs = VideoService {
        sp: GenericService::new(get_service_name(source, idx), true),
        idx,
        source,
    };
    GenericService::run(&vs, run);
    vs.sp
}

// Capturer object is expensive, avoiding to create it frequently.
fn create_capturer(
    privacy_mode_id: i32,
    display: Display,
    _portable_service_running: bool,
) -> ResultType<Box<dyn TraitCapturer>> {
    #[cfg(not(windows))]
    let c: Option<Box<dyn TraitCapturer>> = None;
    #[cfg(windows)]
    let mut c: Option<Box<dyn TraitCapturer>> = None;
    if privacy_mode_id > 0 {
        #[cfg(windows)]
        {
            // Windows Mode 1 can cover every local monitor with overlay windows,
            // but the legacy magnifier capture backend is still single-monitor
            // constrained. Keep display-switch gating aligned with that backend
            // limit, not just the overlay coverage.
            if let Some(c1) = crate::privacy_mode::win_mag::create_capturer(
                privacy_mode_id,
                display.origin(),
                display.width(),
                display.height(),
            )? {
                c = Some(Box::new(c1));
            }
        }
    }

    match c {
        Some(c1) => return Ok(c1),
        None => {
            #[cfg(windows)]
            {
                log::debug!("Create capturer dxgi|gdi");
                return crate::portable_service::client::create_capturer(
                    display,
                    _portable_service_running,
                );
            }
            #[cfg(not(windows))]
            {
                log::debug!("Create capturer from scrap");
                return Ok(Box::new(
                    Capturer::new(display).with_context(|| "Failed to create capturer")?,
                ));
            }
        }
    };
}

// This function works on privacy mode. Windows only for now.
pub fn test_create_capturer(
    privacy_mode_id: i32,
    display_idx: usize,
    timeout_millis: u64,
) -> String {
    let test_begin = Instant::now();
    loop {
        let err = match Display::all() {
            Ok(mut displays) => {
                if displays.len() <= display_idx {
                    anyhow!(
                        "Failed to get display {}, the displays' count is {}",
                        display_idx,
                        displays.len()
                    )
                } else {
                    let display = displays.remove(display_idx);
                    match create_capturer(privacy_mode_id, display, false) {
                        Ok(_) => return "".to_owned(),
                        Err(e) => e,
                    }
                }
            }
            Err(e) => e.into(),
        };
        if test_begin.elapsed().as_millis() >= timeout_millis as _ {
            return err.to_string();
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

// Note: This function is extremely expensive, do not call it frequently.
#[cfg(windows)]
fn check_uac_switch(privacy_mode_id: i32, capturer_privacy_mode_id: i32) -> ResultType<()> {
    if capturer_privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID
        && is_current_privacy_mode_impl(PRIVACY_MODE_IMPL_WIN_MAG)
    {
        if !is_installed() {
            if privacy_mode_id != capturer_privacy_mode_id {
                if !is_process_consent_running()? {
                    bail!("consent.exe is not running");
                }
            }
            if is_process_consent_running()? {
                bail!("consent.exe is running");
            }
        }
    }
    Ok(())
}

pub(super) struct CapturerInfo {
    pub origin: (i32, i32),
    pub width: usize,
    pub height: usize,
    pub ndisplay: usize,
    pub current: usize,
    #[cfg(windows)]
    pub display_generation: u64,
    pub privacy_mode_id: i32,
    pub _capturer_privacy_mode_id: i32,
    pub capturer: Box<dyn TraitCapturer>,
}

impl Deref for CapturerInfo {
    type Target = Box<dyn TraitCapturer>;

    fn deref(&self) -> &Self::Target {
        &self.capturer
    }
}

impl DerefMut for CapturerInfo {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.capturer
    }
}

fn get_capturer_monitor(
    current: usize,
    portable_service_running: bool,
) -> ResultType<CapturerInfo> {
    #[cfg(target_os = "linux")]
    {
        if !is_x11() {
            return super::wayland::get_capturer_for_display(current);
        }
    }

    // Sample before enumeration to detect a topology change during capture setup.
    #[cfg(windows)]
    let display_generation = display_service::capture_generation();
    let mut displays = Display::all()?;
    let ndisplay = displays.len();
    if ndisplay <= current {
        bail!(
            "Failed to get display {}, displays len: {}",
            current,
            ndisplay
        );
    }

    let display = displays.remove(current);

    #[cfg(target_os = "linux")]
    if let Display::X11(inner) = &display {
        if let Err(err) = inner.get_shm_status() {
            log::warn!(
                "MIT-SHM extension not working properly on select X11 server: {:?}",
                err
            );
        }
    }

    let (origin, width, height) = (display.origin(), display.width(), display.height());
    let name = display.name();
    log::debug!(
        "#displays={}, current={}, origin: {:?}, width={}, height={}, cpus={}/{}, name:{}",
        ndisplay,
        current,
        &origin,
        width,
        height,
        num_cpus::get_physical(),
        num_cpus::get(),
        &name,
    );

    let privacy_mode_id = get_privacy_mode_conn_id().unwrap_or(INVALID_PRIVACY_MODE_CONN_ID);
    #[cfg(not(windows))]
    let capturer_privacy_mode_id = privacy_mode_id;
    #[cfg(windows)]
    let mut capturer_privacy_mode_id = privacy_mode_id;
    #[cfg(windows)]
    {
        if capturer_privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID
            && is_current_privacy_mode_impl(PRIVACY_MODE_IMPL_WIN_MAG)
        {
            if !is_installed() {
                if is_process_consent_running()? {
                    capturer_privacy_mode_id = INVALID_PRIVACY_MODE_CONN_ID;
                }
            }
        }
    }
    log::debug!(
        "Try create capturer with capturer privacy mode id {}",
        capturer_privacy_mode_id,
    );

    if privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID {
        if privacy_mode_id != capturer_privacy_mode_id {
            log::info!("In privacy mode, but show UAC prompt window for now");
        } else {
            log::info!("In privacy mode, the peer side cannot watch the screen");
        }
    }
    let capturer = create_capturer(capturer_privacy_mode_id, display, portable_service_running)?;
    Ok(CapturerInfo {
        origin,
        width,
        height,
        ndisplay,
        current,
        #[cfg(windows)]
        display_generation,
        privacy_mode_id,
        _capturer_privacy_mode_id: capturer_privacy_mode_id,
        capturer,
    })
}

fn get_capturer_camera(current: usize) -> ResultType<CapturerInfo> {
    let cameras = camera::Cameras::get_sync_cameras();
    let ncamera = cameras.len();
    if ncamera <= current {
        bail!("Failed to get camera {}, cameras len: {}", current, ncamera,);
    }
    let Some(camera) = cameras.get(current) else {
        bail!(
            "Camera of index {} doesn't exist or platform not supported",
            current
        );
    };
    let capturer = camera::Cameras::get_capturer(current)?;
    let (width, height) = (camera.width as usize, camera.height as usize);
    let origin = (camera.x as i32, camera.y as i32);
    let name = &camera.name;
    let privacy_mode_id = get_privacy_mode_conn_id().unwrap_or(INVALID_PRIVACY_MODE_CONN_ID);
    let _capturer_privacy_mode_id = privacy_mode_id;
    log::debug!(
        "#cameras={}, current={}, origin: {:?}, width={}, height={}, cpus={}/{}, name:{}",
        ncamera,
        current,
        &origin,
        width,
        height,
        num_cpus::get_physical(),
        num_cpus::get(),
        name,
    );
    return Ok(CapturerInfo {
        origin,
        width,
        height,
        ndisplay: ncamera,
        current,
        #[cfg(windows)]
        display_generation: 0,
        privacy_mode_id,
        _capturer_privacy_mode_id: privacy_mode_id,
        capturer,
    });
}
fn get_capturer(
    source: VideoSource,
    current: usize,
    portable_service_running: bool,
) -> ResultType<CapturerInfo> {
    match source {
        VideoSource::Monitor => get_capturer_monitor(current, portable_service_running),
        VideoSource::Camera => get_capturer_camera(current),
    }
}

fn run(vs: VideoService) -> ResultType<()> {
    let mut _raii = Raii::new(vs.source, vs.sp.name());
    // Wayland only support one video capturer for now. It is ok to call ensure_inited() here.
    //
    // ensure_inited() is needed because clear() may be called.
    // to-do: wayland ensure_inited should pass current display index.
    // But for now, we do not support multi-screen capture on wayland.
    #[cfg(target_os = "linux")]
    super::wayland::ensure_inited()?;
    #[cfg(target_os = "linux")]
    let _wayland_call_on_ret = {
        // Increment active display count when starting
        let _display_count = super::wayland::increment_active_display_count();

        SimpleCallOnReturn {
            b: true,
            f: Box::new(|| {
                // Decrement active display count and only clear if this was the last display
                let remaining_count = super::wayland::decrement_active_display_count();
                if remaining_count == 0 {
                    super::wayland::clear();
                }
            }),
        }
    };

    #[cfg(windows)]
    let last_portable_service_running = crate::portable_service::client::running();
    #[cfg(not(windows))]
    let last_portable_service_running = false;

    let display_idx = vs.idx;
    let sp = vs.sp;
    let mut c = get_capturer(vs.source, display_idx, last_portable_service_running)?;
    let mut video_qos = vs.source.qos().lock().unwrap();
    let (requested_fps, effective_fps) = display_frame_rates(&sp, &video_qos);
    let mut spf = Duration::from_secs_f32(1. / effective_fps as f32);
    let mut quality = video_qos.ratio();
    let record_incoming = config::option2bool(
        "allow-auto-record-incoming",
        &Config::get_option("allow-auto-record-incoming"),
    );
    let client_record = video_qos.record();
    drop(video_qos);
    let (mut encoder, encoder_cfg, codec_format, use_i444, recorder) = match setup_encoder(
        &c,
        sp.name(),
        quality,
        requested_fps,
        client_record,
        record_incoming,
        last_portable_service_running,
        vs.source,
        display_idx,
    ) {
        Ok(result) => result,
        Err(err) => {
            log::error!("Failed to create encoder: {err:?}, fallback to VP9");
            Encoder::set_fallback(&EncoderCfg::VPX(VpxEncoderConfig {
                width: c.width as _,
                height: c.height as _,
                quality,
                codec: VpxVideoCodecId::VP9,
                keyframe_interval: None,
            }));
            setup_encoder(
                &c,
                sp.name(),
                quality,
                requested_fps,
                client_record,
                record_incoming,
                last_portable_service_running,
                vs.source,
                display_idx,
            )?
        }
    };
    #[cfg(feature = "vram")]
    c.set_output_texture(encoder.input_texture());
    #[cfg(target_os = "android")]
    if vs.source.is_monitor() {
        if let Err(e) = check_change_scale(encoder.is_hardware()) {
            try_broadcast_display_changed(&sp, display_idx, &c, true).ok();
            bail!(e);
        }
    }
    {
        let mut qos = vs.source.qos().lock().unwrap();
        allow_err!(encoder.set_frame_rate(effective_fps));
        qos.store_bitrate(encoder.bitrate());
        qos.set_support_changing_quality(&sp.name(), encoder.support_changing_quality());
    }
    log::info!("initial quality: {quality:?}");

    if sp.is_option_true(OPTION_REFRESH) {
        sp.set_option_bool(OPTION_REFRESH, false);
    }

    let mut frame_controller = VideoFrameController::new(vs.source, display_idx);

    let start = time::Instant::now();
    let mut last_check_displays = time::Instant::now();
    #[cfg(windows)]
    let mut waiting_for_dxgi = (!c.is_gdi()).then_some(start);
    #[cfg(windows)]
    log::info!("gdi: {}", c.is_gdi());
    #[cfg(windows)]
    start_uac_elevation_check();

    #[cfg(target_os = "linux")]
    let mut would_block_count = 0u32;
    let mut yuv = Vec::new();
    let mut mid_data = Vec::new();
    let mut repeat_encode_counter = 0;
    let repeat_encode_max = 10;
    let mut encode_fail_counter = 0;
    let mut first_frame = true;
    let capture_width = c.width;
    let capture_height = c.height;
    let (mut second_instant, mut send_counter) = (Instant::now(), 0);
    let mut next_frame_at = Instant::now();
    let mut frame_period = spf;
    let mut timings = frame_timing_enabled().then(CaptureTimings::default);
    let mut timing_window = Instant::now();

    while sp.ok() {
        #[cfg(windows)]
        check_uac_switch(c.privacy_mode_id, c._capturer_privacy_mode_id)?;
        check_qos(
            &mut encoder,
            &mut quality,
            &mut spf,
            requested_fps,
            client_record,
            &mut send_counter,
            &mut second_instant,
            &sp,
            vs.source,
        )?;
        if sp.is_option_true(OPTION_REFRESH) {
            if vs.source.is_monitor() {
                let _ = try_broadcast_display_changed(&sp, display_idx, &c, true);
            }
            log::info!("switch to refresh");
            bail!("SWITCH");
        }
        if codec_format != Encoder::negotiated_codec() {
            log::info!(
                "switch due to codec changed, {:?} -> {:?}",
                codec_format,
                Encoder::negotiated_codec()
            );
            bail!("SWITCH");
        }
        #[cfg(windows)]
        if last_portable_service_running != crate::portable_service::client::running() {
            log::info!("switch due to portable service running changed");
            bail!("SWITCH");
        }
        if Encoder::use_i444(&encoder_cfg) != use_i444 {
            log::info!("switch due to i444 changed");
            bail!("SWITCH");
        }
        #[cfg(all(windows, feature = "vram"))]
        if c.is_gdi() && encoder.input_texture() {
            log::info!("changed to gdi when using vram");
            VRamEncoder::set_fallback_gdi(sp.name(), true);
            bail!("SWITCH");
        }
        if vs.source.is_monitor() {
            check_privacy_mode_changed(&sp, display_idx, &c)?;
        }
        #[cfg(windows)]
        {
            if crate::platform::windows::desktop_changed()
                && !crate::portable_service::client::running()
            {
                bail!("Desktop changed");
            }
        }
        let now = time::Instant::now();
        #[cfg(windows)]
        if dxgi_first_frame_timed_out(waiting_for_dxgi, now) {
            // A high capture rate issues more polls in the same startup window.
            if c.set_gdi() {
                waiting_for_dxgi = None;
                log::info!("DXGI first frame timed out, falling back to GDI");
            } else {
                waiting_for_dxgi = Some(now);
                log::warn!("GDI fallback is unavailable, waiting for DXGI");
            }
        }
        if frame_period != spf {
            frame_period = spf;
            next_frame_at = now;
        }
        if vs.source.is_monitor() && last_check_displays.elapsed().as_millis() > 1000 {
            last_check_displays = now;
            // This check may be redundant, but it is better to be safe.
            // The previous check in `sp.is_option_true(OPTION_REFRESH)` block may be enough.
            try_broadcast_display_changed(&sp, display_idx, &c, false)?;
        }

        frame_controller.reset(now);

        let time = now - start;
        let ms = (time.as_secs() * 1000 + time.subsec_millis() as u64) as i64;
        let capture_start = Instant::now();
        let captured = c.frame(spf);
        if let Some(timing) = timings.as_mut() {
            let samples = match &captured {
                Ok(frame) if frame.valid() => &mut timing.captured,
                _ => &mut timing.no_frame,
            };
            samples.push(capture_start.elapsed());
        }
        let res = match captured {
            Ok(frame) => {
                repeat_encode_counter = 0;
                let valid = frame.valid();
                if valid {
                    let screenshot_key = (vs.source, display_idx);
                    let screenshot = SCREENSHOTS.lock().unwrap().remove(&screenshot_key);
                    if let Some(mut screenshot) = screenshot {
                        let restore_vram = screenshot.restore_vram;
                        let (msg, w, h, data) = match &frame {
                            scrap::Frame::PixelBuffer(f) => match get_rgba_from_pixelbuf(f) {
                                Ok(rgba) => ("".to_owned(), f.width(), f.height(), rgba),
                                Err(e) => {
                                    let serr = e.to_string();
                                    log::error!(
                                        "Failed to convert the pix format into rgba, {}",
                                        &serr
                                    );
                                    (format!("Convert pixfmt: {}", serr), 0, 0, vec![])
                                }
                            },
                            scrap::Frame::Texture(_) => {
                                if restore_vram {
                                    // Already set one time, just ignore to break infinite loop.
                                    // Though it's unreachable, this branch is kept to avoid infinite loop.
                                    (
                                        "Please change codec and try again.".to_owned(),
                                        0,
                                        0,
                                        vec![],
                                    )
                                } else {
                                    #[cfg(all(windows, feature = "vram"))]
                                    VRamEncoder::set_not_use(sp.name(), true);
                                    screenshot.restore_vram = true;
                                    SCREENSHOTS
                                        .lock()
                                        .unwrap()
                                        .insert(screenshot_key, screenshot);
                                    _raii.try_vram = false;
                                    bail!("SWITCH");
                                }
                            }
                        };
                        std::thread::spawn(move || {
                            handle_screenshot(screenshot, msg, w, h, data);
                        });
                        if restore_vram {
                            bail!("SWITCH");
                        }
                    }

                    let prepare_start = Instant::now();
                    let frame = frame.to(encoder.yuvfmt(), &mut yuv, &mut mid_data)?;
                    if let Some(timing) = timings.as_mut() {
                        timing.prepare.push(prepare_start.elapsed());
                    }
                    handle_one_frame(
                        &mut frame_controller,
                        &sp,
                        frame,
                        ms,
                        &mut encoder,
                        recorder.clone(),
                        &mut encode_fail_counter,
                        &mut first_frame,
                        capture_width,
                        capture_height,
                        timings.as_mut().map(|timing| &mut timing.encode),
                    )?;
                    send_counter += 1;
                }
                #[cfg(windows)]
                if valid && waiting_for_dxgi.take().is_some() {
                    #[cfg(feature = "vram")]
                    if !c.is_gdi() {
                        VRamEncoder::set_fallback_gdi(sp.name(), false);
                    }
                }
                Ok(())
            }
            Err(err) => Err(err),
        };

        match res {
            Err(ref e) if e.kind() == WouldBlock => {
                #[cfg(target_os = "linux")]
                {
                    would_block_count += 1;
                    if !is_x11() {
                        if would_block_count >= 100 {
                            // to-do: Unknown reason for WouldBlock 100 times (seconds = 100 * 1 / fps)
                            // https://github.com/rustdesk/rustdesk/blob/63e6b2f8ab51743e77a151e2b7ff18816f5fa2fb/libs/scrap/src/common/wayland.rs#L81
                            //
                            // Do not reset the capturer for now, as it will cause the prompt to show every few minutes.
                            // https://github.com/rustdesk/rustdesk/issues/4276
                            //
                            // super::wayland::clear();
                            // bail!("Wayland capturer none 100 times, try restart capture");
                        }
                    }
                }
                if !encoder.latency_free() && yuv.len() > 0 {
                    // yun.len() > 0 means the frame is not texture.
                    if repeat_encode_counter < repeat_encode_max {
                        repeat_encode_counter += 1;
                        handle_one_frame(
                            &mut frame_controller,
                            &sp,
                            EncodeInput::YUV(&yuv),
                            ms,
                            &mut encoder,
                            recorder.clone(),
                            &mut encode_fail_counter,
                            &mut first_frame,
                            capture_width,
                            capture_height,
                            timings.as_mut().map(|timing| &mut timing.encode),
                        )?;
                        send_counter += 1;
                    }
                }
            }
            Err(err) => {
                // This check may be redundant, but it is better to be safe.
                // The previous check in `sp.is_option_true(OPTION_REFRESH)` block may be enough.
                if vs.source.is_monitor() {
                    try_broadcast_display_changed(&sp, display_idx, &c, true)?;
                }

                #[cfg(windows)]
                if !c.is_gdi() && c.set_gdi() {
                    waiting_for_dxgi = None;
                    log::info!("dxgi error, fall back to gdi: {:?}", err);
                    continue;
                }
                return Err(err.into());
            }
            _ => {
                #[cfg(target_os = "linux")]
                {
                    would_block_count = 0;
                }
            }
        }

        let mut fetched_conn_ids = HashSet::new();
        let timeout_millis = 3_000u64;
        let wait_begin = Instant::now();
        while wait_begin.elapsed().as_millis() < timeout_millis as _ {
            if vs.source.is_monitor() {
                check_privacy_mode_changed(&sp, display_idx, &c)?;
            }
            frame_controller.try_wait_next(&mut fetched_conn_ids, Duration::from_millis(300));
            // break if all connections have received current frame
            if fetched_conn_ids.len() >= frame_controller.send_conn_ids.len() {
                break;
            }
        }
        DISPLAY_CONN_IDS.lock().unwrap().remove(&(vs.source, display_idx));

        let finished = Instant::now();
        log::trace!("{:?} {:?}", finished, finished - now);
        next_frame_at = next_capture_deadline(next_frame_at, frame_period, finished);
        if let Some(wait) = next_frame_at.checked_duration_since(finished) {
            std::thread::sleep(wait);
        }
        if let Some(timing) = timings.as_mut() {
            if !fetched_conn_ids.is_empty() {
                timing.handoff.push(finished - wait_begin);
            }
            timing.cadence.push(finished.elapsed());
            let elapsed = timing_window.elapsed();
            if elapsed >= Duration::from_secs(2) {
                log::info!(
                    "video timing {} window_ms={} period_us={} texture={} capture={} no_frame={} prepare={} encode={} handoff={} cadence={}",
                    sp.name(),
                    elapsed.as_millis(),
                    spf.as_micros(),
                    encoder.input_texture(),
                    timing.captured.report_and_clear(),
                    timing.no_frame.report_and_clear(),
                    timing.prepare.report_and_clear(),
                    timing.encode.report_and_clear(),
                    timing.handoff.report_and_clear(),
                    timing.cadence.report_and_clear(),
                );
                timing_window = Instant::now();
            }
        }
    }

    Ok(())
}

struct Raii {
    name: String,
    source: VideoSource,
    try_vram: bool,
}

impl Raii {
    fn new(source: VideoSource, name: String) -> Self {
        log::info!("new video service: {}", name);
        source.qos().lock().unwrap().new_display(name.clone());
        Raii {
            name,
            source,
            try_vram: true,
        }
    }
}

impl Drop for Raii {
    fn drop(&mut self) {
        log::info!("stop video service: {}", self.name);
        #[cfg(feature = "vram")]
        if self.try_vram {
            VRamEncoder::set_not_use(self.name.clone(), false);
        }
        #[cfg(feature = "vram")]
        Encoder::update(scrap::codec::EncodingUpdate::Check);
        self.source.qos().lock().unwrap().remove_display(&self.name);
    }
}

fn setup_encoder(
    c: &CapturerInfo,
    name: String,
    quality: f32,
    fps: u32,
    client_record: bool,
    record_incoming: bool,
    last_portable_service_running: bool,
    source: VideoSource,
    display_idx: usize,
) -> ResultType<(
    Encoder,
    EncoderCfg,
    CodecFormat,
    bool,
    Arc<Mutex<Option<Recorder>>>,
)> {
    let encoder_cfg = get_encoder_config(
        &c,
        name.to_string(),
        quality,
        fps,
        client_record || record_incoming,
        last_portable_service_running,
        source,
    );
    Encoder::set_fallback(&encoder_cfg);
    let codec_format = Encoder::negotiated_codec();
    let recorder = get_recorder(record_incoming, display_idx, source == VideoSource::Camera);
    let use_i444 = Encoder::use_i444(&encoder_cfg);
    let encoder = Encoder::new(encoder_cfg.clone(), use_i444)?;
    Ok((encoder, encoder_cfg, codec_format, use_i444, recorder))
}

fn get_encoder_config(
    c: &CapturerInfo,
    _name: String,
    quality: f32,
    _fps: u32,
    record: bool,
    _portable_service: bool,
    _source: VideoSource,
) -> EncoderCfg {
    #[cfg(all(windows, feature = "vram"))]
    if _portable_service || c.is_gdi() || _source == VideoSource::Camera {
        log::info!("gdi:{}, portable:{}", c.is_gdi(), _portable_service);
        VRamEncoder::set_not_use(_name, true);
    }
    #[cfg(feature = "vram")]
    Encoder::update(scrap::codec::EncodingUpdate::Check);
    // https://www.wowza.com/community/t/the-correct-keyframe-interval-in-obs-studio/95162
    let keyframe_interval = if record { Some(240) } else { None };
    let negotiated_codec = Encoder::negotiated_codec();
    match negotiated_codec {
        CodecFormat::H264 | CodecFormat::H265 => {
            #[cfg(feature = "vram")]
            if let Some(feature) = VRamEncoder::try_get(&c.device(), negotiated_codec) {
                return EncoderCfg::VRAM(VRamEncoderConfig {
                    device: c.device(),
                    width: c.width,
                    height: c.height,
                    quality,
                    fps: _fps,
                    feature,
                    keyframe_interval,
                });
            }
            #[cfg(feature = "hwcodec")]
            if let Some(hw) = HwRamEncoder::try_get(negotiated_codec) {
                return EncoderCfg::HWRAM(HwRamEncoderConfig {
                    name: hw.name,
                    mc_name: hw.mc_name,
                    width: c.width,
                    height: c.height,
                    quality,
                    fps: _fps,
                    keyframe_interval,
                });
            }
            EncoderCfg::VPX(VpxEncoderConfig {
                width: c.width as _,
                height: c.height as _,
                quality,
                codec: VpxVideoCodecId::VP9,
                keyframe_interval,
            })
        }
        format @ (CodecFormat::VP8 | CodecFormat::VP9) => EncoderCfg::VPX(VpxEncoderConfig {
            width: c.width as _,
            height: c.height as _,
            quality,
            codec: if format == CodecFormat::VP8 {
                VpxVideoCodecId::VP8
            } else {
                VpxVideoCodecId::VP9
            },
            keyframe_interval,
        }),
        CodecFormat::AV1 => EncoderCfg::AOM(AomEncoderConfig {
            width: c.width as _,
            height: c.height as _,
            quality,
            keyframe_interval,
        }),
        _ => EncoderCfg::VPX(VpxEncoderConfig {
            width: c.width as _,
            height: c.height as _,
            quality,
            codec: VpxVideoCodecId::VP9,
            keyframe_interval,
        }),
    }
}

fn get_recorder(
    record_incoming: bool,
    display_idx: usize,
    camera: bool,
) -> Arc<Mutex<Option<Recorder>>> {
    #[cfg(windows)]
    let root = crate::platform::is_root();
    #[cfg(not(windows))]
    let root = false;
    let recorder = if record_incoming {
        Recorder::new(RecorderContext {
            server: true,
            id: hbb_common::whoami::hostname(),
            dir: crate::ui_interface::video_save_directory(root),
            display_idx,
            camera,
            tx: None,
        })
        .map_or(Default::default(), |r| Arc::new(Mutex::new(Some(r))))
    } else {
        Default::default()
    };

    recorder
}

#[cfg(target_os = "android")]
fn check_change_scale(hardware: bool) -> ResultType<()> {
    use base::config::keys::OPTION_ENABLE_ANDROID_SOFTWARE_ENCODING_HALF_SCALE as SCALE_SOFT;

    // isStart flag is set at the end of startCapture() in Android, wait it to be set.
    let n = 60; // 3s
    for i in 0..n {
        if scrap::is_start() == Some(true) {
            log::info!("start flag is set");
            break;
        }
        log::info!("wait for start, {i}");
        std::thread::sleep(Duration::from_millis(50));
        if i == n - 1 {
            log::error!("wait for start timeout");
        }
    }
    let screen_size = scrap::screen_size();
    let scale_soft = hbb_common::config::option2bool(SCALE_SOFT, &Config::get_option(SCALE_SOFT));
    let half_scale = !hardware && scale_soft;
    log::info!("hardware: {hardware}, scale_soft: {scale_soft}, screen_size: {screen_size:?}",);
    scrap::android::call_main_service_set_by_name(
        "half_scale",
        Some(half_scale.to_string().as_str()),
        None,
    )
    .ok();
    let old_scale = screen_size.2;
    let new_scale = scrap::screen_size().2;
    log::info!("old_scale: {old_scale}, new_scale: {new_scale}");
    if old_scale != new_scale {
        log::info!("switch due to scale changed, {old_scale} -> {new_scale}");
        // switch is not a must, but it is better to do so.
        bail!("SWITCH");
    }
    Ok(())
}

fn check_privacy_mode_changed(
    sp: &GenericService,
    display_idx: usize,
    ci: &CapturerInfo,
) -> ResultType<()> {
    let privacy_mode_id_2 = get_privacy_mode_conn_id().unwrap_or(INVALID_PRIVACY_MODE_CONN_ID);
    if ci.privacy_mode_id != privacy_mode_id_2 {
        if privacy_mode_id_2 != INVALID_PRIVACY_MODE_CONN_ID {
            let msg_out = crate::common::make_privacy_mode_msg(
                back_notification::PrivacyModeState::PrvOnByOther,
                "".to_owned(),
            );
            sp.send_to_others(msg_out, privacy_mode_id_2);
        }
        log::info!("switch due to privacy mode changed");
        try_broadcast_display_changed(&sp, display_idx, ci, true).ok();
        bail!("SWITCH");
    }
    Ok(())
}

#[inline]
fn handle_one_frame(
    frame_controller: &mut VideoFrameController,
    sp: &GenericService,
    frame: EncodeInput,
    ms: i64,
    encoder: &mut Encoder,
    recorder: Arc<Mutex<Option<Recorder>>>,
    encode_fail_counter: &mut usize,
    first_frame: &mut bool,
    width: usize,
    height: usize,
    encode_samples: Option<&mut FrameStageSamples>,
) -> ResultType<()> {
    sp.snapshot(|sps| {
        // so that new sub and old sub share the same encoder after switch
        if sps.has_subscribes() {
            log::info!("switch due to new subscriber");
            bail!("SWITCH");
        }
        Ok(())
    })?;

    let first = *first_frame;
    *first_frame = false;
    let started = Instant::now();
    let encoded = encoder.encode_to_message(frame, ms);
    if let Some(samples) = encode_samples {
        samples.push(started.elapsed());
    }
    match encoded {
        Ok(mut vf) => {
            *encode_fail_counter = 0;
            vf.display = frame_controller.source.1 as _;
            let mut msg = Message::new();
            msg.set_video_frame(vf);
            recorder
                .lock()
                .unwrap()
                .as_mut()
                .map(|r| r.write_message(&msg, width, height));
            frame_controller.send_frame(|| sp.send_video_frame(msg));
        }
        Err(e) => {
            *encode_fail_counter += 1;
            // Encoding errors are not frequent except on Android
            if !cfg!(target_os = "android") {
                log::error!("encode fail: {e:?}, times: {}", *encode_fail_counter,);
            }
            let max_fail_times = if cfg!(target_os = "android") && encoder.is_hardware() {
                9
            } else {
                3
            };
            let repeat = !encoder.latency_free();
            // repeat encoders can reach max_fail_times on the first frame
            if (first && !repeat) || *encode_fail_counter >= max_fail_times {
                *encode_fail_counter = 0;
                if encoder.is_hardware() {
                    encoder.disable();
                    log::error!("switch due to encoding fails, first frame: {first}, error: {e:?}");
                    bail!("SWITCH");
                }
            }
            match e.to_string().as_str() {
                scrap::codec::ENCODE_NEED_SWITCH => {
                    encoder.disable();
                    log::error!("switch due to encoder need switch");
                    bail!("SWITCH");
                }
                _ => {}
            }
        }
    }
    Ok(())
}

#[inline]
pub fn refresh() {
    #[cfg(target_os = "android")]
    Display::refresh_size();
}

#[cfg(windows)]
fn start_uac_elevation_check() {
    static START: Once = Once::new();
    START.call_once(|| {
        if !crate::platform::is_installed() && !crate::platform::is_root() {
            std::thread::spawn(|| loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                if let Ok(uac) = is_process_consent_running() {
                    *IS_UAC_RUNNING.lock().unwrap() = uac;
                }
                if !crate::platform::is_elevated(None).unwrap_or(false) {
                    if let Ok(elevated) = crate::platform::is_foreground_window_elevated() {
                        *IS_FOREGROUND_WINDOW_ELEVATED.lock().unwrap() = elevated;
                    }
                }
            });
        }
    });
}

#[inline]
fn try_broadcast_display_changed(
    sp: &GenericService,
    display_idx: usize,
    cap: &CapturerInfo,
    refresh: bool,
) -> ResultType<()> {
    if refresh {
        // Get display information immediately.
        crate::display_service::check_displays_changed().ok();
    }
    if let Some(display) = check_display_changed(
        cap.ndisplay,
        cap.current,
        (cap.origin.0, cap.origin.1, cap.width, cap.height),
    ) {
        log::info!("Display {} changed", display);
        if let Some(msg_out) =
            make_display_changed_msg(display_idx, Some(display), VideoSource::Monitor)
        {
            let msg_out = Arc::new(msg_out);
            sp.send_shared(msg_out.clone());
            // switch display may occur before the first video frame, add snapshot to send to new subscribers
            sp.snapshot(move |sps| {
                sps.send_shared(msg_out.clone());
                Ok(())
            })?;
            bail!("SWITCH");
        }
    }
    #[cfg(windows)]
    if cap.display_generation != display_service::capture_generation() {
        log::info!("Recreating capture after a display or Windows session change: {display_idx}");
        bail!("SWITCH");
    }
    Ok(())
}

pub fn make_display_changed_msg(
    display_idx: usize,
    opt_display: Option<DisplayInfo>,
    source: VideoSource,
) -> Option<Message> {
    let display = match opt_display {
        Some(d) => d,
        None => match source {
            VideoSource::Monitor => display_service::get_display_info(display_idx)?,
            VideoSource::Camera => camera::Cameras::get_sync_cameras()
                .get(display_idx)?
                .clone(),
        },
    };
    let mut misc = Misc::new();
    misc.set_switch_display(SwitchDisplay {
        display: display_idx as _,
        x: display.x,
        y: display.y,
        width: display.width,
        height: display.height,
        cursor_embedded: match source {
            VideoSource::Monitor => display_service::capture_cursor_embedded(),
            VideoSource::Camera => false,
        },
        #[cfg(not(target_os = "android"))]
        resolutions: Some(SupportedResolutions {
            resolutions: match source {
                VideoSource::Monitor => {
                    if display.name.is_empty() {
                        vec![]
                    } else {
                        crate::platform::resolutions(&display.name)
                    }
                }
                VideoSource::Camera => camera::Cameras::get_camera_resolution(display_idx)
                    .ok()
                    .into_iter()
                    .collect(),
            },
            ..SupportedResolutions::default()
        })
        .into(),
        original_resolution: display.original_resolution,
        ..Default::default()
    });
    let mut msg_out = Message::new();
    msg_out.set_misc(misc);
    Some(msg_out)
}

fn check_qos(
    encoder: &mut Encoder,
    ratio: &mut f32,
    spf: &mut Duration,
    requested_fps: u32,
    client_record: bool,
    send_counter: &mut usize,
    second_instant: &mut Instant,
    service: &GenericService,
    source: VideoSource,
) -> ResultType<()> {
    let mut video_qos = source.qos().lock().unwrap();
    let (fps, effective_fps) = display_frame_rates(service, &video_qos);
    let new_period = Duration::from_secs_f32(1. / effective_fps as f32);
    if encoder.is_hardware() && requested_fps != fps {
        log::info!("switch to set hardware encoder to {fps} FPS");
        bail!("SWITCH");
    }
    if *spf != new_period {
        match encoder.set_frame_rate(effective_fps) {
            Ok(true) => video_qos.store_bitrate(encoder.bitrate()),
            Ok(false) => {}
            Err(err) => log::error!("Failed to update encoder frame rate: {err}"),
        }
        *spf = new_period;
    }
    if *ratio != video_qos.ratio() {
        *ratio = video_qos.ratio();
        if encoder.support_changing_quality() {
            allow_err!(encoder.set_quality(*ratio));
            video_qos.store_bitrate(encoder.bitrate());
        } else {
            // Now only vaapi doesn't support changing quality
            if !video_qos.in_vbr_state() && !video_qos.latest_quality().is_custom() {
                log::info!("switch to change quality");
                bail!("SWITCH");
            }
        }
    }
    if client_record != video_qos.record() {
        log::info!("switch due to record changed");
        bail!("SWITCH");
    }
    if second_instant.elapsed() > Duration::from_secs(1) {
        *second_instant = Instant::now();
        video_qos.update_display_data(&service.name(), *send_counter);
        *send_counter = 0;
    }
    drop(video_qos);
    Ok(())
}

pub fn set_take_screenshot(source: VideoSource, display_idx: usize, sid: String, tx: Sender) {
    SCREENSHOTS.lock().unwrap().insert(
        (source, display_idx),
        Screenshot {
            sid,
            tx,
            restore_vram: false,
        },
    );
}

// We need to this function, because the `stride` may be larger than `width * 4`.
fn get_rgba_from_pixelbuf<'a>(pixbuf: &scrap::PixelBuffer<'a>) -> ResultType<Vec<u8>> {
    let w = pixbuf.width();
    let h = pixbuf.height();
    let stride = pixbuf.stride();
    let Some(s) = stride.get(0) else {
        bail!("Invalid pixel buf stride.")
    };

    if *s == w * 4 {
        let mut rgba = vec![];
        scrap::convert(pixbuf, scrap::Pixfmt::RGBA, &mut rgba)?;
        Ok(rgba)
    } else {
        let bgra = pixbuf.data();
        let mut bit_flipped = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let i = s * y + 4 * x;
                bit_flipped.extend_from_slice(&[bgra[i + 2], bgra[i + 1], bgra[i], bgra[i + 3]]);
            }
        }
        Ok(bit_flipped)
    }
}

fn handle_screenshot(screenshot: Screenshot, msg: String, w: usize, h: usize, data: Vec<u8>) {
    let mut response = ScreenshotResponse::new();
    response.sid = screenshot.sid;
    if msg.is_empty() {
        if data.is_empty() {
            response.msg = "Failed to take screenshot, please try again later.".to_owned();
        } else {
            fn encode_png(width: usize, height: usize, rgba: Vec<u8>) -> ResultType<Vec<u8>> {
                let mut png = Vec::new();
                let mut encoder =
                    repng::Options::smallest(width as _, height as _).build(&mut png)?;
                encoder.write(&rgba)?;
                encoder.finish()?;
                Ok(png)
            }
            match encode_png(w as _, h as _, data) {
                Ok(png) => {
                    response.data = png.into();
                }
                Err(e) => {
                    response.msg = format!("Error encoding png: {}", e);
                }
            }
        }
    } else {
        response.msg = msg;
    }
    let mut msg_out = Message::new();
    msg_out.set_screenshot_response(response);
    if let Err(e) = screenshot
        .tx
        .send((hbb_common::tokio::time::Instant::now(), Arc::new(msg_out)))
    {
        log::error!("Failed to send screenshot, {}", e);
    }
}
