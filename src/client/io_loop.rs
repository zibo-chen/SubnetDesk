#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::clipboard::{update_clipboard, ClipboardSide};
#[cfg(not(any(target_os = "ios")))]
use crate::{audio_service, clipboard::CLIPBOARD_INTERVAL, ConnInner, CLIENT_SERVER};
use crate::{
    client::{
        self, new_voice_call_request, Client, Data, Interface, MediaData, MediaSender,
        QualityStatus, QueuedVideoFrame, MILLI1, SEC30,
    },
    common::get_default_sound_input,
    ui_session_interface::{InvokeUiSession, Session},
};

// Empirical no-data window before exposing the restart reconnect state to the UI.
// Restart msgbox text is kept as a legacy UI fallback; Flutter handles the type as a control event.
const RESTART_REMOTE_DEVICE_NO_DATA_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(feature = "unix-file-copy-paste")]
use crate::{clipboard::try_empty_clipboard_files, clipboard_file::unix_file_clip};
use base::{
    config::keys,
    fs::{
        self, can_enable_overwrite_detection, get_job, get_string, new_send_confirm,
        DigestCheckResult, RemoveJobMeta,
    },
    message_proto::{permission_info::Permission, *},
};
#[cfg(any(
    target_os = "windows",
    all(target_os = "macos", feature = "unix-file-copy-paste")
))]
use clipboard::ContextSend;
use crossbeam_queue::ArrayQueue;
#[cfg(not(target_os = "ios"))]
use hbb_common::tokio::sync::mpsc::error::TryRecvError;
use hbb_common::{
    allow_err,
    config::{self, LocalConfig, PeerConfig, TransferSerde},
    get_time, log,
    protobuf::Message as _,
    rendezvous_proto::ConnType,
    timeout,
    tokio::{
        self,
        sync::mpsc,
        time::{self, Duration, Instant},
    },
    Stream,
};
#[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
use hbb_common::{tokio::sync::Mutex as TokioMutex, ResultType};
use scrap::CodecFormat;
use std::{
    collections::{HashMap, VecDeque},
    ffi::c_void,
    future::Future,
    num::NonZeroI64,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, RwLock,
    },
};

#[derive(Debug, PartialEq)]
enum LanLoginOutcome {
    Ready,
    Cancelled,
    TimedOut,
}

// A credential-store call may block on OS authorization. Keep cancellation
// responsive and bound the wait without dropping other queued UI messages.
async fn wait_for_lan_login(
    login: impl Future<Output = ()>,
    receiver: &mut mpsc::UnboundedReceiver<Data>,
    pending: &mut VecDeque<Data>,
    limit: Duration,
) -> LanLoginOutcome {
    tokio::pin!(login);
    let deadline = time::sleep(limit);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            biased;
            _ = &mut deadline => return LanLoginOutcome::TimedOut,
            message = receiver.recv() => match message {
                None | Some(Data::Close) => return LanLoginOutcome::Cancelled,
                Some(message) => pending.push_back(message),
            },
            _ = &mut login => return LanLoginOutcome::Ready,
        }
    }
}

pub struct Remote<T: InvokeUiSession> {
    handler: Session<T>,
    audio_sender: MediaSender,
    receiver: mpsc::UnboundedReceiver<Data>,
    pending_ui_messages: VecDeque<Data>,
    sender: mpsc::UnboundedSender<Data>,
    // Stop sending local audio to remote client.
    stop_voice_call_sender: Option<std::sync::mpsc::Sender<()>>,
    voice_call_request_timestamp: Option<NonZeroI64>,
    read_jobs: Vec<fs::TransferJob>,
    write_jobs: Vec<fs::TransferJob>,
    remove_jobs: HashMap<i32, RemoveJob>,
    timer: crate::RustDeskInterval,
    last_update_jobs_status: (Instant, HashMap<i32, u64>),
    is_connected: bool,
    first_frame: bool,
    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    client_conn_id: i32, // used for file clipboard
    data_count: Arc<AtomicUsize>,
    video_format: CodecFormat,
    elevation_requested: bool,
    peer_info: ParsedPeerInfo,
    video_threads: HashMap<usize, VideoThread>,
    chroma: Arc<RwLock<Option<Chroma>>>,
    last_record_state: bool,
    sent_close_reason: bool,
}

#[derive(Default)]
struct ParsedPeerInfo {
    platform: String,
    is_installed: bool,
    idd_impl: String,
    support_view_camera: bool,
    support_terminal: bool,
}

impl ParsedPeerInfo {
    fn is_support_virtual_display(&self) -> bool {
        self.is_installed
            && self.platform == "Windows"
            && (self.idd_impl == "rustdesk_idd" || self.idd_impl == "amyuni_idd")
    }
}

impl<T: InvokeUiSession> Remote<T> {
    pub fn new(
        handler: Session<T>,
        receiver: mpsc::UnboundedReceiver<Data>,
        sender: mpsc::UnboundedSender<Data>,
    ) -> Self {
        Self {
            handler,
            audio_sender: crate::client::start_audio_thread(),
            receiver,
            pending_ui_messages: VecDeque::new(),
            sender,
            read_jobs: Vec::new(),
            write_jobs: Vec::new(),
            remove_jobs: Default::default(),
            timer: crate::rustdesk_interval(time::interval(SEC30)),
            last_update_jobs_status: (Instant::now(), Default::default()),
            is_connected: false,
            first_frame: false,
            #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
            client_conn_id: 0,
            data_count: Arc::new(AtomicUsize::new(0)),
            video_format: CodecFormat::Unknown,
            stop_voice_call_sender: None,
            voice_call_request_timestamp: None,
            elevation_requested: false,
            peer_info: Default::default(),
            video_threads: Default::default(),
            chroma: Default::default(),
            last_record_state: false,
            sent_close_reason: false,
        }
    }

    pub async fn io_loop(&mut self, round: u32) {
        #[cfg(target_os = "windows")]
        let _file_clip_context_holder = {
            // `is_port_forward()` will not reach here, but we still check it for clarity.
            if self.handler.is_default() {
                // It is ok to call this function multiple times.
                ContextSend::enable(true);
                Some(crate::SimpleCallOnReturn {
                    b: true,
                    f: Box::new(|| {
                        // No need to call `enable(false)` for sciter version, because each client of sciter version is a new process.
                        // It's better to check if the peers are windows(support file copy&paste), but it's not necessary.
                        #[cfg(feature = "flutter")]
                        if !crate::flutter::sessions::has_sessions_running(ConnType::DEFAULT_CONN) {
                            ContextSend::enable(false);
                        };
                    }),
                })
            } else {
                None
            }
        };

        let mut received = false;
        let conn_type = if self.handler.is_file_transfer() {
            ConnType::FILE_TRANSFER
        } else if self.handler.is_view_camera() {
            ConnType::VIEW_CAMERA
        } else if self.handler.is_terminal() {
            ConnType::TERMINAL
        } else {
            ConnType::default()
        };

        match Client::start(&self.handler.get_id(), conn_type, self.handler.clone()).await {
            Ok((mut peer, device_public_key, connected_endpoint, proxy, previous_fingerprint)) => {
                if device_public_key.is_empty()
                    || !client::confirm_lan_device(
                        &self.handler,
                        &mut self.receiver,
                        &connected_endpoint,
                        &device_public_key,
                        previous_fingerprint,
                    )
                    .await
                {
                    self.send_close_reason(&mut peer, "Device identity was not trusted")
                        .await;
                    self.handle_disconnected(round);
                    return;
                }
                let fingerprint = crate::lan_protocol::fingerprint(&device_public_key);
                {
                    let lch = self.handler.get_lch();
                    let mut config = lch.write().unwrap();
                    config.lan_fingerprint = fingerprint.clone();
                    config.last_auto_fps = None;
                }
                if !self.send_initial_lan_login(&mut peer).await {
                    self.handle_disconnected(round);
                    return;
                }
                self.handler
                    .connection_round_state
                    .lock()
                    .unwrap()
                    .set_connected();
                let is_secured = peer.is_secured();
                let transport = proxy.as_ref().map_or("TCP", |proxy| proxy.transport());
                self.handler.set_connection_type(is_secured, proxy.is_none(), transport);
                if conn_type == ConnType::DEFAULT_CONN || conn_type == ConnType::VIEW_CAMERA {
                    self.handler.set_fingerprint(fingerprint);
                }

                // just build for now
                #[cfg(not(any(target_os = "windows", feature = "unix-file-copy-paste")))]
                let (_tx_holder, mut rx_clip_client) = mpsc::unbounded_channel::<i32>();

                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                let (_tx_holder, rx) = mpsc::unbounded_channel();
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                let mut rx_clip_client_holder = (Arc::new(TokioMutex::new(rx)), None);
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                {
                    if self.handler.is_default() {
                        (self.client_conn_id, rx_clip_client_holder.0) =
                            clipboard::get_rx_cliprdr_client(&self.handler.get_id());
                        log::debug!("get cliprdr client for conn_id {}", self.client_conn_id);
                        let client_conn_id = self.client_conn_id;
                        rx_clip_client_holder.1 = Some(crate::SimpleCallOnReturn {
                            b: true,
                            f: Box::new(move || {
                                clipboard::remove_channel_by_conn_id(client_conn_id);
                            }),
                        });
                    };
                }
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                let mut rx_clip_client = rx_clip_client_holder.0.lock().await;

                let mut status_timer =
                    crate::rustdesk_interval(time::interval(Duration::new(1, 0)));
                let mut fps_instant = Instant::now();

                let mut last_recv_time = Instant::now();

                loop {
                    let mut cancelled = false;
                    while let Some(data) = self.pending_ui_messages.pop_front() {
                        if !self.handle_msg_from_ui(data, &mut peer).await {
                            cancelled = true;
                            break;
                        }
                    }
                    if cancelled {
                        break;
                    }
                    tokio::select! {
                        res = peer.next() => {
                            if let Some(res) = res {
                                match res {
                                    Err(err) => {
                                        self.handler.on_establish_connection_error(err.to_string());
                                        break;
                                    }
                                    Ok(ref bytes) => {
                                        last_recv_time = Instant::now();
                                        if !received {
                                            received = true;
                                            self.handler.update_received(true);
                                        }
                                        self.data_count.fetch_add(bytes.len(), Ordering::Relaxed);
                                        if !self.handle_msg_from_peer(bytes, &mut peer).await {
                                            break
                                        }
                                    }
                                }
                            } else {
                                if self.handler.is_restarting_remote_device() {
                                    log::info!("Restart remote device");
                                    self.handler.msgbox("restarting", "Restarting remote device", "Connection in progress. Please wait.", "");
                                } else {
                                    log::info!("Reset by the peer");
                                    self.handler.msgbox("error", "Connection Error", "Reset by the peer", "");
                                }
                                break;
                            }
                        }
                        d = self.receiver.recv() => {
                            if let Some(d) = d {
                                if !self.handle_msg_from_ui(d, &mut peer).await {
                                    break;
                                }
                            }
                        }
                        _msg = rx_clip_client.recv() => {
                            #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                            self.handle_local_clipboard_msg(&mut peer, _msg).await;
                        }
                        _ = self.timer.tick() => {
                            if last_recv_time.elapsed() >= SEC30 {
                                self.handler.msgbox("error", "Connection Error", "Timeout", "");
                                break;
                            }
                            if self.read_jobs.iter().any(fs::TransferJob::needs_send_processing) {
                                if let Err(err) = fs::handle_read_jobs(&mut self.read_jobs, &mut peer).await {
                                    self.handler.msgbox("error", "Connection Error", &err.to_string(), "");
                                    break;
                                }
                                self.update_jobs_status();
                            } else {
                                self.timer = crate::rustdesk_interval(time::interval_at(Instant::now() + SEC30, SEC30));
                            }
                        }
                        _ = status_timer.tick() => {
                            if self.handler.is_restarting_remote_device()
                                && last_recv_time.elapsed() >= RESTART_REMOTE_DEVICE_NO_DATA_TIMEOUT
                            {
                                self.handler.msgbox("restarting-show", "Restarting remote device", "Connection in progress. Please wait.", "");
                                break;
                            }
                            let elapsed = fps_instant.elapsed().as_millis();
                            if elapsed < 1000 {
                                continue;
                            }
                            fps_instant = Instant::now();
                            let mut speed = self.data_count.swap(0, Ordering::Relaxed);
                            speed = speed * 1000 / elapsed as usize;
                            let speed = format!("{:.2}kB/s", speed as f32 / 1024 as f32);

                            let fps = self.video_threads.iter().map(|(k, v)| {
                                // Correcting the inaccuracy of status_timer
                                (k.clone(), (*v.frame_count.read().unwrap() as i32) * 1000 / elapsed as i32)
                            }).collect::<HashMap<usize, i32>>();
                            self.video_threads.iter().for_each(|(_, v)| {
                                *v.frame_count.write().unwrap() = 0;
                            });
                            self.fps_control(true);
                            let chroma = self.chroma.read().unwrap().clone();
                            let chroma = match chroma {
                                Some(Chroma::I444) => "4:4:4",
                                Some(Chroma::I420) => "4:2:0",
                                None => "-",
                            };
                            let chroma = Some(chroma.to_string());
                            let codec_format = if self.video_format == CodecFormat::Unknown {
                                None
                            } else {
                                Some(self.video_format.clone())
                            };
                            self.handler.update_quality_status(QualityStatus {
                                speed: Some(speed),
                                fps,
                                chroma,
                                codec_format,
                                ..Default::default()
                            });
                        }
                    }
                }
                log::debug!("Exit io_loop of id={}", self.handler.get_id());
                // Stop client audio server.
                if let Some(s) = self.stop_voice_call_sender.take() {
                    s.send(()).ok();
                }
            }
            Err(err) => {
                self.handler.on_establish_connection_error(err.to_string());
            }
        }
        self.handle_disconnected(round);
    }

    fn handle_disconnected(&self, round: u32) {
        // set_disconnected_ok is used to check if new connection round is started.
        let _set_disconnected_ok = self
            .handler
            .connection_round_state
            .lock()
            .unwrap()
            .set_disconnected(round);

        #[cfg(not(target_os = "ios"))]
        if self.handler.is_default() && _set_disconnected_ok {
            Client::try_stop_clipboard();
        }

        #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
        if self.handler.is_default() && _set_disconnected_ok {
            // Linux client cleanup runs synchronously in try_stop_clipboard() before FUSE is
            // unmounted. Keep this async path for other file-clipboard platforms.
            crate::clipboard::try_empty_clipboard_files(ClipboardSide::Client, self.client_conn_id);
        }
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    async fn handle_local_clipboard_msg(
        &self,
        peer: &mut Stream,
        msg: Option<clipboard::ClipboardFile>,
    ) {
        match msg {
            Some(clip) => match clip {
                clipboard::ClipboardFile::NotifyCallback {
                    r#type,
                    title,
                    text,
                } => {
                    self.handler.msgbox(&r#type, &title, &text, "");
                }
                _ => {
                    let is_stopping_allowed = clip.is_stopping_allowed();
                    let server_file_transfer_enabled =
                        *self.handler.server_file_transfer_enabled.read().unwrap();
                    let file_transfer_enabled =
                        self.handler.lc.read().unwrap().enable_file_copy_paste.v;
                    let view_only = self.handler.lc.read().unwrap().view_only.v;
                    let stop = is_stopping_allowed
                        && (view_only
                            || !self.is_connected
                            || !(server_file_transfer_enabled && file_transfer_enabled));
                    log::debug!(
                        "Process clipboard message from system, stop: {}, is_stopping_allowed: {}, view_only: {}, server_file_transfer_enabled: {}, file_transfer_enabled: {}",
                        view_only, stop, is_stopping_allowed, server_file_transfer_enabled, file_transfer_enabled
                    );
                    if stop {
                        #[cfg(target_os = "windows")]
                        {
                            ContextSend::set_is_stopped();
                        }
                    } else {
                        #[cfg(target_os = "windows")]
                        if let Err(e) = ContextSend::make_sure_enabled() {
                            log::error!("failed to restart clipboard context: {}", e);
                            // to-do: Show msgbox with "Don't show again" option
                        };
                        log::debug!("Send system clipboard message to remote");
                        let msg = crate::clipboard_file::clip_2_msg(clip);
                        allow_err!(peer.send(&msg).await);
                    }
                }
            },
            None => {
                // unreachable!()
            }
        }
    }

    fn handle_job_status(&mut self, id: i32, file_num: i32, err: Option<String>) {
        if let Some(job) = self.remove_jobs.get_mut(&id) {
            if job.no_confirm {
                let file_num = (file_num + 1) as usize;
                if file_num < job.files.len() {
                    let path = format!("{}{}{}", job.path, job.sep, job.files[file_num].name);
                    self.sender
                        .send(Data::RemoveFile((id, path, file_num as i32, job.is_remote)))
                        .ok();
                    let elapsed = job.last_update_job_status.elapsed().as_millis() as i32;
                    if elapsed >= 1000 {
                        job.last_update_job_status = Instant::now();
                    } else {
                        return;
                    }
                } else {
                    self.remove_jobs.remove(&id);
                }
            }
        }
        if let Some(err) = err {
            self.handler.job_error(id, err, file_num);
        } else {
            self.handler.job_done(id, file_num);
        }
    }

    fn stop_voice_call(&mut self) {
        let voice_call_sender = std::mem::replace(&mut self.stop_voice_call_sender, None);
        if let Some(stopper) = voice_call_sender {
            let _ = stopper.send(());
        }
    }

    // Start a voice call recorder, records audio and send to remote
    fn start_voice_call(&mut self) -> Option<std::sync::mpsc::Sender<()>> {
        if self.handler.is_file_transfer()
            || self.handler.is_port_forward()
            || self.handler.is_terminal()
        {
            return None;
        }
        // iOS does not have this server.
        #[cfg(not(any(target_os = "ios")))]
        {
            // NOTE:
            // The client server and --server both use the same sound input device.
            // It's better to distinguish the server side and client side.
            // But it' not necessary for now, because it's not a common case.
            // And it is immediately known when the input device is changed.
            crate::audio_service::set_voice_call_input_device(get_default_sound_input(), false);
            // Create a channel to receive error or closed message
            let (tx, rx) = std::sync::mpsc::channel();
            let (tx_audio_data, mut rx_audio_data) =
                hbb_common::tokio::sync::mpsc::unbounded_channel();
            // Create a stand-alone inner, add subscribe to audio service
            let conn_id = CLIENT_SERVER.write().unwrap().get_new_id();
            let client_conn_inner = ConnInner::new(conn_id.clone(), Some(tx_audio_data), None);
            // now we subscribe
            CLIENT_SERVER.write().unwrap().subscribe(
                audio_service::NAME,
                client_conn_inner.clone(),
                true,
            );
            let tx_audio = self.sender.clone();
            std::thread::spawn(move || {
                loop {
                    // check if client is closed
                    match rx.try_recv() {
                        Ok(_) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            log::debug!("Exit voice call audio service of client");
                            // unsubscribe
                            CLIENT_SERVER.write().unwrap().subscribe(
                                audio_service::NAME,
                                client_conn_inner,
                                false,
                            );
                            crate::audio_service::set_voice_call_input_device(None, true);
                            break;
                        }
                        _ => {}
                    }
                    match rx_audio_data.try_recv() {
                        Ok((_instant, msg)) => match &msg.union {
                            Some(message::Union::AudioFrame(frame)) => {
                                let mut msg = Message::new();
                                msg.set_audio_frame(frame.clone());
                                tx_audio.send(Data::Message(msg)).ok();
                            }
                            Some(message::Union::Misc(misc)) => {
                                let mut msg = Message::new();
                                msg.set_misc(misc.clone());
                                tx_audio.send(Data::Message(msg)).ok();
                            }
                            _ => {}
                        },
                        Err(err) => {
                            if err == TryRecvError::Empty {
                                // ignore
                            } else {
                                log::debug!("Failed to record local audio channel: {}", err);
                            }
                        }
                    }
                }
            });
            return Some(tx);
        }
        #[cfg(target_os = "ios")]
        {
            None
        }
    }

    async fn send_close_reason(&mut self, peer: &mut Stream, reason: &str) {
        if self.sent_close_reason {
            return;
        }
        let mut misc = Misc::new();
        misc.set_close_reason(reason.to_owned());
        let mut msg = Message::new();
        msg.set_misc(misc);
        allow_err!(peer.send(&msg).await);
        self.sent_close_reason = true;
    }

    async fn send_initial_lan_login(&mut self, peer: &mut Stream) -> bool {
        match wait_for_lan_login(
            self.handler.send_initial_lan_login(peer),
            &mut self.receiver,
            &mut self.pending_ui_messages,
            Duration::from_secs(10),
        )
        .await
        {
            LanLoginOutcome::Ready => true,
            LanLoginOutcome::Cancelled => false,
            LanLoginOutcome::TimedOut => {
                log::warn!("LAN login timed out while waiting for the system credential store");
                self.handler.msgbox(
                    "error",
                    "Login Error",
                    "Timed out reading saved credentials. Check access to your system credential store, then reconnect.",
                    "",
                );
                false
            }
        }
    }

    async fn handle_msg_from_ui(&mut self, data: Data, peer: &mut Stream) -> bool {
        match data {
            Data::Close => {
                self.send_close_reason(peer, "").await;
                return false;
            }
            Data::Login((os_username, os_password, password, remember)) => {
                self.handler
                    .handle_login_from_ui(os_username, os_password, password, remember, peer)
                    .await;
            }
            Data::SubmitLanCredentials => {
                return self.send_initial_lan_login(peer).await;
            }
            #[cfg(all(target_os = "windows", not(feature = "flutter")))]
            Data::ToggleClipboardFile => {
                self.check_clipboard_file_context();
            }
            Data::Message(msg) => {
                match &msg.union {
                    Some(message::Union::Misc(misc)) => match misc.union {
                        Some(misc::Union::RefreshVideo(_)) => {
                            self.video_threads.iter().for_each(|(_, v)| {
                                *v.discard_queue.write().unwrap() = true;
                            });
                        }
                        Some(misc::Union::RefreshVideoDisplay(display)) => {
                            if let Some(v) = self.video_threads.get_mut(&(display as usize)) {
                                *v.discard_queue.write().unwrap() = true;
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
                allow_err!(peer.send(&msg).await);
            }
            Data::SendFiles((id, r#type, path, to, file_num, include_hidden, is_remote)) => {
                log::info!("send files, is remote {}", is_remote);
                let od = can_enable_overwrite_detection(self.handler.lc.read().unwrap().version);
                if is_remote {
                    log::debug!("New job {}, write to {} from remote {}", id, to, path);
                    let to = fs::DataSource::FilePath(PathBuf::from(&to));
                    self.write_jobs.push(fs::TransferJob::new_write(
                        id,
                        r#type,
                        path.clone(),
                        to,
                        file_num,
                        include_hidden,
                        is_remote,
                        od,
                    ));
                    allow_err!(
                        peer.send(&fs::new_send(id, r#type, path, file_num, include_hidden))
                            .await
                    );
                } else {
                    match fs::TransferJob::new_read(
                        id,
                        r#type,
                        to.clone(),
                        fs::DataSource::FilePath(PathBuf::from(&path)),
                        file_num,
                        include_hidden,
                        is_remote,
                        od,
                    ) {
                        Err(err) => {
                            self.handle_job_status(id, -1, Some(err.to_string()));
                        }
                        Ok(mut job) => {
                            log::debug!(
                                "New job {}, read {} to remote {}, {} files",
                                id,
                                path,
                                to,
                                job.files().len()
                            );
                            self.handler.update_folder_files(
                                job.id(),
                                job.files(),
                                path,
                                !is_remote,
                                true,
                            );
                            #[cfg(not(windows))]
                            let files = job.files().clone();
                            #[cfg(windows)]
                            let mut files = job.files().clone();
                            #[cfg(windows)]
                            if self.handler.peer_platform() != "Windows" {
                                // peer is not windows, need transform \ to /
                                fs::transform_windows_path(&mut files);
                            }
                            let total_size = job.total_size();
                            job.track_upload();
                            self.read_jobs.push(job);
                            self.timer = crate::rustdesk_interval(time::interval(MILLI1));
                            allow_err!(
                                peer.send(&fs::new_receive(id, to, file_num, files, total_size))
                                    .await
                            );
                        }
                    }
                }
            }
            Data::AddJob((id, r#type, path, to, file_num, include_hidden, is_remote)) => {
                let od = can_enable_overwrite_detection(self.handler.lc.read().unwrap().version);
                if is_remote {
                    log::debug!(
                        "new write waiting job {}, write to {} from remote {}",
                        id,
                        to,
                        path
                    );
                    let mut job = fs::TransferJob::new_write(
                        id,
                        r#type,
                        path.clone(),
                        fs::DataSource::FilePath(PathBuf::from(&to)),
                        file_num,
                        include_hidden,
                        is_remote,
                        od,
                    );
                    job.is_last_job = true;
                    self.write_jobs.push(job);
                } else {
                    match fs::TransferJob::new_read(
                        id,
                        r#type,
                        to.clone(),
                        fs::DataSource::FilePath(PathBuf::from(&path)),
                        file_num,
                        include_hidden,
                        is_remote,
                        od,
                    ) {
                        Err(err) => {
                            self.handle_job_status(id, -1, Some(err.to_string()));
                        }
                        Ok(mut job) => {
                            if job.file_num > 0 {
                                let manifest = job.upload_manifest();
                                let verified = self
                                    .handler
                                    .load_config()
                                    .transfer
                                    .read_jobs
                                    .iter()
                                    .filter_map(|saved| {
                                        serde_json::from_str::<fs::TransferJobMeta>(saved).ok()
                                    })
                                    .any(|saved| {
                                        !saved.is_remote
                                            && saved.to == path
                                            && saved.remote == to
                                            && saved.show_hidden == include_hidden
                                            && saved.file_num == job.file_num
                                            && saved.upload_manifest.as_deref()
                                                == Some(manifest.as_str())
                                    });
                                if !verified || job.file_num as usize > job.files().len() {
                                    job.file_num = 0;
                                }
                            }
                            job.track_upload();
                            log::debug!(
                                "new read waiting job {}, read {} to remote {}, {} files",
                                id,
                                path,
                                to,
                                job.files().len()
                            );
                            self.handler.update_folder_files(
                                job.id(),
                                job.files(),
                                path,
                                !is_remote,
                                true,
                            );
                            job.is_last_job = true;
                            self.read_jobs.push(job);
                            self.timer = crate::rustdesk_interval(time::interval(MILLI1));
                        }
                    }
                }
            }
            Data::ResumeJob((id, is_remote)) => {
                let jobs = if is_remote {
                    &mut self.write_jobs
                } else {
                    &mut self.read_jobs
                };
                let Some(job) = get_job(id, jobs) else {
                    self.handle_job_status(
                        id,
                        -1,
                        Some("File transfer job is no longer available".into()),
                    );
                    return true;
                };
                if is_remote {
                    job.is_last_job = false;
                    job.is_resume = true;
                    allow_err!(
                        peer.send(&fs::new_send(
                            id,
                            fs::JobType::Generic,
                            job.remote.clone(),
                            job.file_num,
                            job.show_hidden
                        ))
                        .await
                    );
                } else if matches!(&job.data_source, fs::DataSource::FilePath(_)) {
                    job.is_last_job = false;
                    job.is_resume = true;
                    job.set_finished_size_on_resume();
                    self.timer = crate::rustdesk_interval(time::interval(MILLI1));
                    #[cfg(not(windows))]
                    let files = job.files().clone();
                    #[cfg(windows)]
                    let mut files = job.files().clone();
                    #[cfg(windows)]
                    if self.handler.peer_platform() != "Windows" {
                        fs::transform_windows_path(&mut files);
                    }
                    allow_err!(
                        peer.send(&fs::new_receive(
                            id,
                            job.remote.clone(),
                            job.file_num,
                            files,
                            job.total_size(),
                        ))
                        .await
                    );
                }
            }
            Data::SetNoConfirm(id) => {
                if let Some(job) = self.remove_jobs.get_mut(&id) {
                    job.no_confirm = true;
                }
            }
            Data::ConfirmDeleteFiles((id, file_num)) => {
                if let Some(job) = self.remove_jobs.get_mut(&id) {
                    let i = file_num as usize;
                    if i < job.files.len() {
                        self.handler.ui_handler.confirm_delete_files(
                            id,
                            file_num,
                            job.files[i].name.clone(),
                        );
                    }
                }
            }
            Data::SetConfirmOverrideFile((id, file_num, need_override, remember, is_upload)) => {
                if is_upload {
                    if let Some(job) = fs::get_job(id, &mut self.read_jobs) {
                        if remember {
                            job.set_overwrite_strategy(Some(need_override));
                        }
                        job.confirm(&FileTransferSendConfirmRequest {
                            id,
                            file_num,
                            union: if need_override {
                                Some(file_transfer_send_confirm_request::Union::OffsetBlk(0))
                            } else {
                                Some(file_transfer_send_confirm_request::Union::Skip(true))
                            },
                            ..Default::default()
                        })
                        .await;
                    }
                } else {
                    if let Some(job) = fs::get_job(id, &mut self.write_jobs) {
                        if remember {
                            job.set_overwrite_strategy(Some(need_override));
                        }
                        let mut msg = Message::new();
                        let mut file_action = FileAction::new();
                        let req = FileTransferSendConfirmRequest {
                            id,
                            file_num,
                            union: if need_override {
                                Some(file_transfer_send_confirm_request::Union::OffsetBlk(0))
                            } else {
                                Some(file_transfer_send_confirm_request::Union::Skip(true))
                            },
                            ..Default::default()
                        };
                        job.confirm(&req).await;
                        file_action.set_send_confirm(req);
                        msg.set_file_action(file_action);
                        allow_err!(peer.send(&msg).await);
                    }
                }
            }
            Data::RemoveDirAll((id, path, is_remote, include_hidden)) => {
                let sep = self.handler.get_path_sep(is_remote);
                if is_remote {
                    let mut msg_out = Message::new();
                    let mut file_action = FileAction::new();
                    file_action.set_all_files(ReadAllFiles {
                        id,
                        path: path.clone(),
                        include_hidden,
                        ..Default::default()
                    });
                    msg_out.set_file_action(file_action);
                    allow_err!(peer.send(&msg_out).await);
                    self.remove_jobs
                        .insert(id, RemoveJob::new(Vec::new(), path, sep, is_remote));
                } else {
                    match fs::get_recursive_files(&path, include_hidden) {
                        Ok(entries) => {
                            self.handler.update_folder_files(
                                id,
                                &entries,
                                path.clone(),
                                !is_remote,
                                false,
                            );
                            self.remove_jobs
                                .insert(id, RemoveJob::new(entries, path, sep, is_remote));
                        }
                        Err(err) => {
                            self.handle_job_status(id, -1, Some(err.to_string()));
                        }
                    }
                }
            }
            Data::CancelJob(id) => {
                self.cancel_transfer_job(id, peer).await;
            }
            Data::RemoveDir((id, path)) => {
                let mut msg_out = Message::new();
                let mut file_action = FileAction::new();
                file_action.set_remove_dir(FileRemoveDir {
                    id,
                    path,
                    recursive: true,
                    ..Default::default()
                });
                msg_out.set_file_action(file_action);
                allow_err!(peer.send(&msg_out).await);
            }
            Data::RemoveFile((id, path, file_num, is_remote)) => {
                if is_remote {
                    let mut msg_out = Message::new();
                    let mut file_action = FileAction::new();
                    file_action.set_remove_file(FileRemoveFile {
                        id,
                        path,
                        file_num,
                        ..Default::default()
                    });
                    msg_out.set_file_action(file_action);
                    allow_err!(peer.send(&msg_out).await);
                } else {
                    match fs::remove_file(&path) {
                        Err(err) => {
                            self.handle_job_status(id, file_num, Some(err.to_string()));
                        }
                        Ok(()) => {
                            self.handle_job_status(id, file_num, None);
                        }
                    }
                }
            }
            Data::CreateDir((id, path, is_remote)) => {
                if is_remote {
                    let mut msg_out = Message::new();
                    let mut file_action = FileAction::new();
                    file_action.set_create(FileDirCreate {
                        id,
                        path,
                        ..Default::default()
                    });
                    msg_out.set_file_action(file_action);
                    if let Err(err) = peer.send(&msg_out).await {
                        self.handle_job_status(id, -1, Some(err.to_string()));
                    }
                } else {
                    match fs::create_dir(&path) {
                        Err(err) => {
                            self.handle_job_status(id, -1, Some(err.to_string()));
                        }
                        Ok(()) => {
                            self.handle_job_status(id, -1, None);
                        }
                    }
                }
            }
            Data::RenameFile((id, path, new_name, is_remote)) => {
                if is_remote {
                    let mut msg_out = Message::new();
                    let mut file_action = FileAction::new();
                    file_action.set_rename(FileRename {
                        id,
                        path,
                        new_name,
                        ..Default::default()
                    });
                    msg_out.set_file_action(file_action);
                    allow_err!(peer.send(&msg_out).await);
                } else {
                    let err = fs::rename_file(&path, &new_name)
                        .err()
                        .map(|e| e.to_string());
                    self.handle_job_status(id, -1, err);
                }
            }
            Data::RecordScreen(start) => {
                self.handler.lc.write().unwrap().record_state = start;
                self.update_record_state();
            }
            Data::ElevateDirect => {
                let mut request = ElevationRequest::new();
                request.set_direct(true);
                let mut misc = Misc::new();
                misc.set_elevation_request(request);
                let mut msg = Message::new();
                msg.set_misc(misc);
                allow_err!(peer.send(&msg).await);
                self.elevation_requested = true;
            }
            Data::ElevateWithLogon(username, password) => {
                let mut request = ElevationRequest::new();
                request.set_logon(ElevationRequestWithLogon {
                    username,
                    password,
                    ..Default::default()
                });
                let mut misc = Misc::new();
                misc.set_elevation_request(request);
                let mut msg = Message::new();
                msg.set_misc(misc);
                allow_err!(peer.send(&msg).await);
                self.elevation_requested = true;
            }
            Data::NewVoiceCall => {
                let msg = new_voice_call_request(true);
                // Save the voice call request timestamp for the further validation.
                self.voice_call_request_timestamp = Some(
                    NonZeroI64::new(msg.voice_call_request().req_timestamp)
                        .unwrap_or(NonZeroI64::new(get_time()).unwrap()),
                );
                allow_err!(peer.send(&msg).await);
                self.handler.on_voice_call_waiting();
            }
            Data::CloseVoiceCall => {
                self.stop_voice_call();
                let msg = new_voice_call_request(false);
                self.handler
                    .on_voice_call_closed("Closed manually by the peer");
                allow_err!(peer.send(&msg).await);
            }
            Data::ResetDecoder(display) => match display {
                Some(display) => {
                    if let Some(v) = self.video_threads.get_mut(&display) {
                        v.video_sender.send(MediaData::Reset).ok();
                    }
                }
                None => {
                    for (_, v) in self.video_threads.iter_mut() {
                        v.video_sender.send(MediaData::Reset).ok();
                    }
                }
            },
            Data::TakeScreenshot((display, sid)) => {
                let mut msg = Message::new();
                msg.set_screenshot_request(ScreenshotRequest {
                    display,
                    sid,
                    ..Default::default()
                });
                allow_err!(peer.send(&msg).await);
            }
            _ => {}
        }
        true
    }

    #[inline]
    fn update_job_status(
        job: &fs::TransferJob,
        elapsed: i32,
        last_update_jobs_status: &mut (Instant, HashMap<i32, u64>),
        handler: &Session<T>,
    ) {
        if elapsed <= 0 {
            return;
        }
        let transferred = job.transferred();
        let last_transferred = {
            if let Some(v) = last_update_jobs_status.1.get(&job.id()) {
                v.to_owned()
            } else {
                0
            }
        };
        last_update_jobs_status.1.insert(job.id(), transferred);
        let speed = (transferred - last_transferred) as f64 / (elapsed as f64 / 1000.);
        let file_num = job.file_num() - 1;
        handler.job_progress(job.id(), file_num, speed, job.finished_size() as f64);
    }

    fn update_jobs_status(&mut self) {
        let elapsed = self.last_update_jobs_status.0.elapsed().as_millis() as i32;
        if elapsed >= 1000 {
            for job in self.read_jobs.iter() {
                Self::update_job_status(
                    job,
                    elapsed,
                    &mut self.last_update_jobs_status,
                    &self.handler,
                );
            }
            for job in self.write_jobs.iter() {
                Self::update_job_status(
                    job,
                    elapsed,
                    &mut self.last_update_jobs_status,
                    &mut self.handler,
                );
            }
            self.last_update_jobs_status.0 = Instant::now();
        }
    }

    async fn cancel_transfer_job(&mut self, id: i32, peer: &mut Stream) {
        let mut msg_out = Message::new();
        let mut file_action = FileAction::new();
        file_action.set_cancel(FileTransferCancel {
            id,
            ..Default::default()
        });
        msg_out.set_file_action(file_action);
        allow_err!(peer.send(&msg_out).await);
        if let Some(mut job) = fs::remove_job(id, &mut self.write_jobs) {
            job.remove_download_file();
        }
        let _ = fs::remove_job(id, &mut self.read_jobs);
        self.remove_jobs.remove(&id);
    }

    pub async fn sync_jobs_status_to_local(&mut self) -> bool {
        if !self.is_connected || !self.handler.is_file_transfer() {
            return false;
        }
        let mut config: PeerConfig = self.handler.load_config();
        let mut transfer_metas = TransferSerde::default();
        for job in self.read_jobs.iter() {
            let json_str = serde_json::to_string(&job.gen_meta()).unwrap_or_default();
            transfer_metas.read_jobs.push(json_str);
        }
        for job in self.write_jobs.iter() {
            let json_str = serde_json::to_string(&job.gen_meta()).unwrap_or_default();
            transfer_metas.write_jobs.push(json_str);
        }
        log::info!("meta: {:?}", transfer_metas);
        if config.transfer != transfer_metas {
            config.transfer = transfer_metas;
            self.handler.save_config(config);
        }
        true
    }

    async fn send_toggle_virtual_display_msg(&self, peer: &mut Stream) {
        if self.handler.is_view_camera() {
            return;
        }
        if !self.peer_info.is_support_virtual_display() {
            return;
        }
        let lc = self.handler.lc.read().unwrap();
        let displays = lc.get_option("virtual-display");
        for d in displays.split(',') {
            if let Ok(index) = d.parse::<i32>() {
                let mut misc = Misc::new();
                misc.set_toggle_virtual_display(ToggleVirtualDisplay {
                    display: index,
                    on: true,
                    ..Default::default()
                });
                let mut msg_out = Message::new();
                msg_out.set_misc(misc);
                allow_err!(peer.send(&msg_out).await);
            }
        }
    }

    async fn send_toggle_privacy_mode_msg(&self, peer: &mut Stream) {
        if self.handler.is_view_camera() {
            return;
        }
        let lc = self.handler.lc.read().unwrap();
        if lc.version >= hbb_common::get_version_number("1.2.4")
            && lc.get_toggle_option("privacy-mode")
        {
            let impl_key = lc.get_option("privacy-mode-impl-key");
            if impl_key == crate::privacy_mode::PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY
                && !self.peer_info.is_support_virtual_display()
            {
                return;
            }
            let mut misc = Misc::new();
            misc.set_toggle_privacy_mode(TogglePrivacyMode {
                impl_key,
                on: true,
                ..Default::default()
            });
            let mut msg_out = Message::new();
            msg_out.set_misc(misc);
            allow_err!(peer.send(&msg_out).await);
        }
    }

    fn contains_key_frame(vf: &VideoFrame) -> bool {
        use video_frame::Union::*;
        match &vf.union {
            Some(vf) => match vf {
                Vp8s(f) | Vp9s(f) | Av1s(f) | H264s(f) | H265s(f) => f.frames.iter().any(|e| e.key),
                _ => false,
            },
            None => false,
        }
    }

    // Currently, this function only considers decoding speed and queue length, not network delay.
    // The controlled end can consider auto fps as the maximum decoding fps.
    #[inline]
    fn fps_control(&mut self, direct: bool) {
        // Use the frames received on the wire. A paused display can still drain
        // its queue, and an overloaded active decoder can produce no frames.
        // A gap between low-rate frames does not invalidate earlier idle samples.
        let active_displays: Vec<_> = self
            .video_threads
            .iter_mut()
            .filter_map(|(&display, thread)| {
                std::mem::take(&mut thread.fps_control.received_frame).then_some(display)
            })
            .collect();
        let (requested_fps, last_auto_fps) = {
            let config = self.handler.lc.read().unwrap();
            let requested_fps = *config.custom_fps.lock().unwrap();
            (requested_fps, config.last_auto_fps)
        };
        let mut custom_fps = requested_fps.unwrap_or(60);
        if custom_fps < 5 || custom_fps > 120 {
            custom_fps = 60;
        }
        let max_queue_len = active_displays
            .iter()
            .map(|display| self.video_threads[display].queued_frame_count())
            .max()
            .unwrap_or_default();
        let min_decode_fps = active_displays
            .iter()
            .filter_map(|display| *self.video_threads[display].decode_fps.read().unwrap())
            .min();
        let feedback_ratio = if direct { 9 } else { 8 };
        let limited_fps = min_decode_fps
            .filter(|&fps| fps < custom_fps)
            .map_or(custom_fps, |fps| fps * feedback_ratio / 10);
        let mut fps_trending = |display: usize| {
            let thread = self.video_threads.get_mut(&display)?;
            let len = thread.queued_frame_count();
            let ctl = &mut thread.fps_control;
            let decode_fps = *thread.decode_fps.read().unwrap();
            let last_auto_fps = last_auto_fps.unwrap_or(custom_fps);
            // A decoder may be backed up before it produces enough frames for an estimate.
            let queue_limit = (decode_fps.unwrap_or(last_auto_fps) / 2).max(1);
            if len > queue_limit
                || (decode_fps.is_some() && len > 1 && last_auto_fps > limited_fps)
            {
                ctl.idle_counter = 0;
                return Some(false);
            }
            if decode_fps.is_none() {
                ctl.idle_counter = 0;
                return None;
            }
            if len <= 1 {
                ctl.idle_counter += 1;
                let gap = limited_fps.saturating_sub(last_auto_fps);
                if ctl.idle_counter > 3 && (gap >= 3 || (gap > 0 && limited_fps == custom_fps)) {
                    return Some(true);
                }
            }
            if len > 1 {
                ctl.idle_counter = 0;
            }
            None
        };
        let trendings: Vec<_> = active_displays
            .iter()
            .map(|&display| fps_trending(display))
            .collect();
        let should_decrease = trendings.iter().any(|v| *v == Some(false));
        let should_increase = !should_decrease && trendings.iter().any(|v| *v == Some(true));
        if should_decrease || should_increase || (last_auto_fps.is_none() && min_decode_fps.is_some())
        {
            // Keep the requested rate until the queue shows that decoding is falling behind.
            let mut auto_fps = if should_decrease || should_increase {
                limited_fps
            } else {
                custom_fps
            };
            if should_decrease {
                // Back off from the last rate even if the decoder estimate is optimistic.
                let previous = last_auto_fps.unwrap_or(custom_fps);
                auto_fps = auto_fps.min(previous * feedback_ratio / 10);
                if limited_fps < max_queue_len {
                    auto_fps /= 2;
                }
            }
            if auto_fps < 1 {
                auto_fps = 1;
            }
            self.send_fps_feedback(requested_fps, auto_fps);
        }
        // send refresh
        for display in active_displays {
            let Some(thread) = self.video_threads.get_mut(&display) else {
                continue;
            };
            let queued_frames = thread.queued_frame_count();
            let ctl = &mut thread.fps_control;
            let tolerable = min_decode_fps
                .unwrap_or(custom_fps)
                .min(client::VIDEO_QUEUE_SIZE / 2);
            if ctl.refresh_times < 20
                && queued_frames > tolerable
                && ctl.allow_refresh(Duration::from_secs(10))
            {
                // Refresh causes client set_display, left frames cause flickering.
                self.handler.refresh_video(display as _);
                log::info!("Refresh display {} to reduce delay", display);
                ctl.refresh_times += 1;
            }
        }
    }

    fn send_fps_feedback(&self, requested_fps: Option<usize>, auto_fps: usize) {
        // Submit feedback in the same order as Session::set_custom_fps.
        let mut config = self.handler.lc.write().unwrap();
        if *config.custom_fps.lock().unwrap() != requested_fps
            || config.last_auto_fps == Some(auto_fps)
        {
            return;
        }
        let mut misc = Misc::new();
        misc.set_auto_adjust_fps(auto_fps as _);
        let mut msg = Message::new();
        msg.set_misc(misc);
        if self.sender.send(Data::Message(msg)).is_ok() {
            log::info!("Set fps to {}", auto_fps);
            config.last_auto_fps = Some(auto_fps);
        }
    }

    fn check_view_camera_support(&self, peer_version: &str, peer_platform: &str) -> bool {
        if self.peer_info.support_view_camera {
            return true;
        }
        if hbb_common::get_version_number(&peer_version) < hbb_common::get_version_number("1.3.9")
            && (peer_platform == "Windows" || peer_platform == "Linux")
        {
            self.handler.msgbox(
                "error",
                "Unsupported version",
                "upgrade_remote_rustdesk_client_to_{1.3.9}_tip",
                "",
            );
        } else {
            self.handler.on_error("view_camera_unsupported_tip");
        }
        return false;
    }

    fn check_terminal_support(&self, peer_version: &str) -> bool {
        if self.peer_info.support_terminal {
            return true;
        }
        if hbb_common::get_version_number(&peer_version) < hbb_common::get_version_number("1.4.1") {
            self.handler.msgbox(
                "error",
                "Remote terminal not supported",
                "Remote terminal is not supported by the remote side. Please upgrade to version 1.4.1 or higher.",
                "",
            );
        } else {
            self.handler
                .on_error("Remote terminal is not supported by the remote side");
        }
        return false;
    }

    async fn handle_msg_from_peer(&mut self, data: &[u8], peer: &mut Stream) -> bool {
        if let Ok(msg_in) = Message::parse_from_bytes(&data) {
            match msg_in.union {
                Some(message::Union::VideoFrame(vf)) => {
                    if !self.first_frame {
                        self.first_frame = true;
                        self.handler.close_success();
                        self.handler.adapt_size();
                        self.send_toggle_virtual_display_msg(peer).await;
                        self.send_toggle_privacy_mode_msg(peer).await;
                    }
                    self.video_format = CodecFormat::from(&vf);

                    let display = vf.display as usize;
                    if !self.video_threads.contains_key(&display) {
                        self.new_video_thread(display);
                    }
                    let Some(thread) = self.video_threads.get_mut(&display) else {
                        return true;
                    };
                    thread.fps_control.received_frame = true;
                    let keyframe = Self::contains_key_frame(&vf);
                    let vf = QueuedVideoFrame::new(vf, &thread.queued_frames);
                    if keyframe {
                        if !thread.video_queue.is_empty() {
                            // Unread notifications still point to the old queue. Keep
                            // newer deltas behind this keyframe even if either queue fills.
                            thread.video_queue = Arc::new(ArrayQueue::new(client::VIDEO_QUEUE_SIZE));
                        }
                        thread
                            .video_sender
                            .send(MediaData::VideoFrame(Box::new(vf)))
                            .ok();
                    } else {
                        let video_queue = &thread.video_queue;
                        if video_queue.force_push(vf).is_some() {
                            // Several deltas can overflow before a requested keyframe arrives.
                            if thread.fps_control.allow_refresh(Duration::from_secs(1)) {
                                self.handler.refresh_video(display as _);
                            }
                        } else {
                            thread
                                .video_sender
                                .send(MediaData::VideoQueue(video_queue.clone()))
                                .ok();
                        }
                    }
                }
                Some(message::Union::LoginResponse(lr)) => {
                    self.handler.set_auth_retry_after(lr.retry_after_seconds);
                    match lr.union {
                        Some(login_response::Union::Error(err)) => {
                            if !self.handler.handle_login_error(&err).await {
                                return false;
                            }
                        }
                        Some(login_response::Union::PeerInfo(pi)) => {
                            let peer_version = pi.version.clone();
                            let peer_platform = pi.platform.clone();
                            self.set_peer_info(&pi);
                            if self.handler.is_view_camera() {
                                if !self.check_view_camera_support(&peer_version, &peer_platform) {
                                    self.handler.lc.write().unwrap().handle_peer_info(&pi);
                                    return false;
                                }
                            }
                            if self.handler.is_terminal() {
                                if !self.check_terminal_support(&peer_version) {
                                    self.handler.lc.write().unwrap().handle_peer_info(&pi);
                                    return false;
                                }
                            }
                            self.handler.handle_peer_info(pi);
                            #[cfg(all(target_os = "windows", not(feature = "flutter")))]
                            self.check_clipboard_file_context();
                            if self.handler.is_default() {
                                #[cfg(feature = "flutter")]
                                #[cfg(not(target_os = "ios"))]
                                let rx = Client::try_start_clipboard(None);
                                #[cfg(not(feature = "flutter"))]
                                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                                let rx = Client::try_start_clipboard(Some(
                                    crate::client::ClientClipboardContext {
                                        cfg: self.handler.get_permission_config(),
                                        tx: self.sender.clone(),
                                        #[cfg(feature = "unix-file-copy-paste")]
                                        is_file_supported: crate::is_support_file_copy_paste(
                                            &peer_version,
                                        ),
                                    },
                                ));
                                // To make sure current text clipboard data is updated.
                                #[cfg(not(target_os = "ios"))]
                                if let Some(mut rx) = rx {
                                    timeout(CLIPBOARD_INTERVAL, rx.recv()).await.ok();
                                }

                                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                                if self.handler.lc.read().unwrap().sync_init_clipboard.v {
                                    if let Some(msg_out) =
                                        crate::clipboard::get_current_clipboard_msg(
                                            &peer_version,
                                            &peer_platform,
                                            crate::clipboard::ClipboardSide::Client,
                                        )
                                    {
                                        let sender = self.sender.clone();
                                        let permission_config =
                                            self.handler.get_permission_config();
                                        tokio::spawn(async move {
                                            if permission_config.is_text_clipboard_required() {
                                                sender.send(Data::Message(msg_out)).ok();
                                            }
                                        });
                                    }
                                }
                                // to-do: Android, is `sync_init_clipboard` really needed?
                                // https://github.com/rustdesk/rustdesk/discussions/9010

                                #[cfg(feature = "flutter")]
                                #[cfg(not(target_os = "ios"))]
                                crate::flutter::update_text_clipboard_required();

                                #[cfg(all(feature = "flutter", feature = "unix-file-copy-paste"))]
                                crate::flutter::update_file_clipboard_required();

                                // on connection established client
                                #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
                                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                                crate::plugin::handle_listen_event(
                                    crate::plugin::EVENT_ON_CONN_CLIENT.to_owned(),
                                    self.handler.get_id(),
                                );
                            }

                            if self.handler.is_file_transfer() {
                                self.handler.load_last_jobs();
                            }

                            self.is_connected = true;
                        }
                        _ => {}
                    }
                }
                Some(message::Union::CursorData(cd)) => {
                    self.handler.set_cursor_data(cd);
                }
                Some(message::Union::CursorId(id)) => {
                    self.handler.set_cursor_id(id.to_string());
                }
                Some(message::Union::CursorPosition(cp)) => {
                    self.handler.set_cursor_position(cp);
                }
                Some(message::Union::Clipboard(cb)) => {
                    let clipboard_allowed = {
                        let lc = self.handler.lc.read().unwrap();
                        !lc.disable_clipboard.v && !lc.view_only.v
                    };
                    if clipboard_allowed {
                        #[cfg(all(
                            feature = "flutter",
                            not(any(target_os = "android", target_os = "ios"))
                        ))]
                        if self.handler.is_text_clipboard_required()
                            && crate::clipboard::is_sync_clipboard_between_sessions_enabled()
                        {
                            let mut msg = Message::new();
                            msg.set_clipboard(cb.clone());
                            let session_id = self.handler.lc.read().unwrap().session_id;
                            crate::flutter::send_clipboard_msg_to_other_sessions(msg, session_id);
                        }
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        update_clipboard(vec![cb], ClipboardSide::Client);
                        #[cfg(target_os = "ios")]
                        {
                            let content = if cb.compress {
                                hbb_common::compress::decompress(&cb.content)
                            } else {
                                cb.content.into()
                            };
                            if let Ok(content) = String::from_utf8(content) {
                                self.handler.clipboard(content);
                            }
                        }
                        #[cfg(target_os = "android")]
                        crate::clipboard::handle_msg_clipboard(cb);
                    }
                }
                Some(message::Union::MultiClipboards(_mcb)) => {
                    let clipboard_allowed = {
                        let lc = self.handler.lc.read().unwrap();
                        !lc.disable_clipboard.v && !lc.view_only.v
                    };
                    if clipboard_allowed {
                        #[cfg(all(
                            feature = "flutter",
                            not(any(target_os = "android", target_os = "ios"))
                        ))]
                        if self.handler.is_text_clipboard_required()
                            && crate::clipboard::is_sync_clipboard_between_sessions_enabled()
                        {
                            let mut msg = Message::new();
                            msg.set_multi_clipboards(_mcb.clone());
                            let session_id = self.handler.lc.read().unwrap().session_id;
                            crate::flutter::send_clipboard_msg_to_other_sessions(msg, session_id);
                        }
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        update_clipboard(_mcb.clipboards, ClipboardSide::Client);
                        #[cfg(target_os = "ios")]
                        {
                            if let Some(cb) = _mcb
                                .clipboards
                                .iter()
                                .find(|c| c.format.enum_value() == Ok(ClipboardFormat::Text))
                            {
                                let content = if cb.compress {
                                    hbb_common::compress::decompress(&cb.content)
                                } else {
                                    cb.content.to_vec()
                                };
                                if let Ok(content) = String::from_utf8(content) {
                                    self.handler.clipboard(content);
                                }
                            }
                        }
                        #[cfg(target_os = "android")]
                        crate::clipboard::handle_msg_multi_clipboards(_mcb);
                    }
                }
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                Some(message::Union::Cliprdr(clip)) => {
                    self.handle_cliprdr_msg(clip, peer).await;
                }
                Some(message::Union::FileResponse(fr)) => {
                    match fr.union {
                        Some(file_response::Union::EmptyDirs(res)) => {
                            self.handler.update_empty_dirs(res);
                        }
                        Some(file_response::Union::Dir(fd)) => {
                            #[cfg(windows)]
                            let entries = fd.entries.to_vec();
                            #[cfg(not(windows))]
                            let mut entries = fd.entries.to_vec();
                            #[cfg(not(windows))]
                            {
                                if self.handler.peer_platform() == "Windows" {
                                    fs::transform_windows_path(&mut entries);
                                }
                            }
                            // We cannot call cancel_transfer_job/handle_job_status while holding
                            // a mutable borrow from fs::get_job(&mut self.write_jobs), so defer
                            // the error handling until after the borrow scope ends.
                            let mut set_files_err = None;
                            if let Some(job) = fs::get_job(fd.id, &mut self.write_jobs) {
                                log::info!("job set_files: {:?}", entries);
                                if let Err(err) = job.set_files(entries) {
                                    set_files_err = Some(err.to_string());
                                } else {
                                    job.set_finished_size_on_resume();
                                    self.handler.update_folder_files(
                                        fd.id,
                                        job.files(),
                                        fd.path,
                                        false,
                                        false,
                                    );
                                }
                            } else if let Some(job) = self.remove_jobs.get_mut(&fd.id) {
                                // Intentionally keep raw entries here:
                                // - remote remove flow executes deletions on peer side;
                                // - local remove flow is populated from local get_recursive_files().
                                job.files = entries;
                                self.handler
                                    .update_folder_files(fd.id, &job.files, fd.path, false, false);
                            } else {
                                self.handler
                                    .update_folder_files(fd.id, &entries, fd.path, false, false);
                            }
                            if let Some(err) = set_files_err {
                                log::warn!(
                                    "Could not prepare to receive files for job {}: {}",
                                    fd.id,
                                    err
                                );
                                self.cancel_transfer_job(fd.id, peer).await;
                                self.handle_job_status(fd.id, -1, Some(err));
                            }
                        }
                        Some(file_response::Union::Digest(digest)) => {
                            if digest.is_upload {
                                if let Some(job) = fs::get_job(digest.id, &mut self.read_jobs) {
                                    if let Some(file) = job.files().get(digest.file_num as usize) {
                                        let fs::DataSource::FilePath(p) = &job.data_source
                                        else {
                                            // In-memory transfer jobs have no on-disk path.
                                            return false;
                                        };
                                        let read_path =
                                            get_string(&fs::TransferJob::join(p, &file.name));
                                        let mut overwrite_strategy =
                                            job.default_overwrite_strategy();
                                        let mut offset = 0;
                                        if digest.is_identical && job.is_resume {
                                            if digest.transferred_size > 0 {
                                                overwrite_strategy = Some(true);
                                                offset = digest.transferred_size;
                                            }
                                        }
                                        if let Some(overwrite) = overwrite_strategy {
                                            let req = fs::file_confirmation(
                                                digest.id,
                                                digest.file_num,
                                                overwrite,
                                                offset,
                                                digest.supports_large_resume_offset,
                                            );
                                            job.confirm(&req).await;
                                            let msg = new_send_confirm(req);
                                            allow_err!(peer.send(&msg).await);
                                        } else {
                                            self.handler.override_file_confirm(
                                                digest.id,
                                                digest.file_num,
                                                read_path,
                                                true,
                                                digest.is_identical,
                                            );
                                        }
                                    }
                                }
                            } else {
                                if let Some(job) = fs::get_job(digest.id, &mut self.write_jobs) {
                                    if let Some(file) = job.files().get(digest.file_num as usize) {
                                        let fs::DataSource::FilePath(p) = &job.data_source
                                        else {
                                            // In-memory transfer jobs have no on-disk path.
                                            return false;
                                        };
                                        let write_path =
                                            get_string(&fs::TransferJob::join(p, &file.name));
                                        job.set_digest(digest.file_size, digest.last_modified);
                                        let peer_ver = self.handler.lc.read().unwrap().version;
                                        let is_support_resume =
                                            crate::is_support_file_transfer_resume_num(peer_ver);
                                        match fs::is_write_need_confirmation(
                                            is_support_resume && job.is_resume,
                                            &write_path,
                                            &digest,
                                        ) {
                                            Ok(res) => match res {
                                                DigestCheckResult::IsSame => {
                                                    let req = FileTransferSendConfirmRequest {
                                                            id: digest.id,
                                                            file_num: digest.file_num,
                                                            union: Some(file_transfer_send_confirm_request::Union::Skip(true)),
                                                            ..Default::default()
                                                        };
                                                    job.confirm(&req).await;
                                                    let msg = new_send_confirm(req);
                                                    allow_err!(peer.send(&msg).await);
                                                }
                                                DigestCheckResult::NeedConfirm(digest) => {
                                                    let mut overwrite_strategy =
                                                        job.default_overwrite_strategy();
                                                    let mut offset = 0;
                                                    if digest.is_identical
                                                        && job.is_resume
                                                        && digest.transferred_size > 0
                                                    {
                                                        overwrite_strategy = Some(true);
                                                        offset = digest.transferred_size;
                                                    }
                                                    if let Some(overwrite) = overwrite_strategy {
                                                        let req = fs::file_confirmation(
                                                            digest.id,
                                                            digest.file_num,
                                                            overwrite,
                                                            offset,
                                                            digest.supports_large_resume_offset,
                                                        );
                                                        if job.confirm(&req).await {
                                                            let msg = new_send_confirm(req);
                                                            allow_err!(peer.send(&msg).await);
                                                        } else if let Some(error) = job.transfer_error().map(str::to_owned) {
                                                            self.cancel_transfer_job(digest.id, peer).await;
                                                            self.handle_job_status(digest.id, digest.file_num, Some(error));
                                                        }
                                                    } else {
                                                        self.handler.override_file_confirm(
                                                            digest.id,
                                                            digest.file_num,
                                                            write_path,
                                                            false,
                                                            digest.is_identical,
                                                        );
                                                    }
                                                }
                                                DigestCheckResult::NoSuchFile => {
                                                    let req = FileTransferSendConfirmRequest {
                                                        id: digest.id,
                                                        file_num: digest.file_num,
                                                        union: Some(file_transfer_send_confirm_request::Union::OffsetBlk(0)),
                                                        ..Default::default()
                                                    };
                                                    job.confirm(&req).await;
                                                    let msg = new_send_confirm(req);
                                                    allow_err!(peer.send(&msg).await);
                                                }
                                            },
                                            Err(err) => {
                                                println!("error receiving digest: {}", err);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Some(file_response::Union::Block(block)) => {
                            if let Some(job) = fs::get_job(block.id, &mut self.write_jobs) {
                                if let Err(err) = job.write(block).await {
                                    log::debug!("Could not write transfer job {}: {err}", job.id());
                                }
                                self.update_jobs_status();
                            }
                        }
                        Some(file_response::Union::Done(d)) => {
                            let mut err: Option<String> = None;
                            if let Some(job) = fs::get_job_immutable(d.id, &self.read_jobs) {
                                if !job.received_upload_result(d.file_num) {
                                    return true;
                                }
                                fs::remove_job(d.id, &mut self.read_jobs);
                            }
                            if let Some(mut job) = fs::remove_job(d.id, &mut self.write_jobs) {
                                err = match job.finish_write().await {
                                    Ok(()) => job.job_error(),
                                    Err(err) => Some(err.to_string()),
                                };
                            }
                            self.handle_job_status(d.id, d.file_num, err);
                        }
                        Some(file_response::Union::FileCommitted(committed)) => {
                            if let Some(job) = fs::get_job(committed.id, &mut self.read_jobs) {
                                job.acknowledge_uploaded_file(committed.file_num);
                            }
                        }
                        Some(file_response::Union::Error(e)) => {
                            fs::remove_job(e.id, &mut self.write_jobs)
                                .or_else(|| fs::remove_job(e.id, &mut self.read_jobs));
                            self.handle_job_status(e.id, e.file_num, Some(e.error));
                        }
                        _ => {}
                    }
                }
                Some(message::Union::Misc(misc)) => match misc.union {
                    Some(misc::Union::AudioFormat(f)) => {
                        self.audio_sender.send(MediaData::AudioFormat(f)).ok();
                    }
                    Some(misc::Union::ChatMessage(c)) => {
                        self.handler.new_message(c.text);
                    }
                    #[cfg(all(feature = "flutter", not(any(target_os = "android", target_os = "ios"))))]
                    Some(misc::Union::DesktopFileDrop(drop))
                        if self.handler.is_default()
                            && self.handler.lc.read().unwrap().peer_info.is_some() =>
                    {
                        if let Some(items) = crate::desktop_file_drop::event_payload(drop) {
                            self.handler.desktop_file_drop(items);
                        }
                    }
                    Some(misc::Union::PermissionInfo(_)) => {
                        log::debug!("Ignoring obsolete server permission bitmap in LAN-only mode");
                    }
                    Some(misc::Union::SwitchDisplay(s)) => {
                        self.handler.handle_peer_switch_display(&s);
                        if let Some(thread) = self.video_threads.get_mut(&(s.display as usize)) {
                            thread.video_sender.send(MediaData::Reset).ok();
                        }

                        let mut scale = 1.0;
                        if let Some(pi) = &self.handler.lc.read().unwrap().peer_info {
                            if let Some(d) = pi.displays.get(s.display as usize) {
                                scale = d.scale;
                            }
                        }

                        if s.width > 0 && s.height > 0 {
                            self.handler.set_display(
                                s.x,
                                s.y,
                                s.width,
                                s.height,
                                s.cursor_embedded,
                                scale,
                            );
                        }
                    }
                    Some(misc::Union::CloseReason(c)) => {
                        self.sent_close_reason = true; // The controlled end will close, no need to send close reason
                        self.handler.msgbox("error", "Connection Error", &c, "");
                        return false;
                    }
                    Some(misc::Union::BackNotification(notification)) => {
                        if !self.handle_back_notification(notification).await {
                            return false;
                        }
                    }
                    Some(misc::Union::Uac(uac)) => {
                        let keyboard = self.handler.server_keyboard_enabled.read().unwrap().clone();
                        #[cfg(feature = "flutter")]
                        {
                            if uac && keyboard {
                                self.handler.msgbox(
                                    "on-uac",
                                    "Prompt",
                                    "Please wait for confirmation of UAC...",
                                    "",
                                );
                            } else {
                                self.handler.cancel_msgbox("on-uac");
                                self.handler.cancel_msgbox("wait-uac");
                                self.handler.cancel_msgbox("elevation-error");
                            }
                        }
                        #[cfg(not(feature = "flutter"))]
                        {
                            let msgtype = "custom-uac-nocancel";
                            let title = "Prompt";
                            let text = "Please wait for confirmation of UAC...";
                            let link = "";
                            if uac && keyboard {
                                self.handler.msgbox(msgtype, title, text, link);
                            } else {
                                self.handler.cancel_msgbox(&format!(
                                    "{}-{}-{}-{}",
                                    msgtype, title, text, link,
                                ));
                            }
                        }
                    }
                    Some(misc::Union::ForegroundWindowElevated(elevated)) => {
                        let keyboard = self.handler.server_keyboard_enabled.read().unwrap().clone();
                        #[cfg(feature = "flutter")]
                        {
                            if elevated && keyboard {
                                self.handler.msgbox(
                                    "on-foreground-elevated",
                                    "Prompt",
                                    "elevated_foreground_window_tip",
                                    "",
                                );
                            } else {
                                self.handler.cancel_msgbox("on-foreground-elevated");
                                self.handler.cancel_msgbox("wait-uac");
                                self.handler.cancel_msgbox("elevation-error");
                            }
                        }
                        #[cfg(not(feature = "flutter"))]
                        {
                            let msgtype = "custom-elevated-foreground-nocancel";
                            let title = "Prompt";
                            let text = "elevated_foreground_window_tip";
                            let link = "";
                            if elevated && keyboard {
                                self.handler.msgbox(msgtype, title, text, link);
                            } else {
                                self.handler.cancel_msgbox(&format!(
                                    "{}-{}-{}-{}",
                                    msgtype, title, text, link,
                                ));
                            }
                        }
                    }
                    Some(misc::Union::ElevationResponse(err)) => {
                        if err.is_empty() {
                            self.handler.msgbox("wait-uac", "", "", "");
                        } else {
                            self.handler.cancel_msgbox("wait-uac");
                            self.handler
                                .msgbox("elevation-error", "Elevation Error", &err, "");
                        }
                    }
                    Some(misc::Union::PortableServiceRunning(b)) => {
                        self.handler.portable_service_running(b);
                        if self.elevation_requested && b {
                            self.handler.msgbox(
                                "custom-nocancel-success",
                                "Successful",
                                "Elevate successfully",
                                "",
                            );
                        }
                    }
                    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::PluginRequest(p)) => {
                        allow_err!(crate::plugin::handle_server_event(
                            &p.id,
                            &self.handler.get_id(),
                            &p.content
                        ));
                        // to-do: show message box on UI when error occurs?
                    }
                    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::PluginFailure(p)) => {
                        let name = if p.name.is_empty() {
                            "plugin".to_string()
                        } else {
                            p.name
                        };
                        self.handler.msgbox("custom-nocancel", &name, &p.msg, "");
                    }
                    Some(misc::Union::SupportedEncoding(e)) => {
                        log::info!("update supported encoding:{:?}", e);
                        self.handler.lc.write().unwrap().supported_encoding = e;
                    }
                    Some(misc::Union::FollowCurrentDisplay(d_idx)) => {
                        self.handler.set_current_display(d_idx);
                    }
                    #[cfg(feature = "flutter")]
                    Some(misc::Union::VirtualDisplayModeResult(result)) => {
                        self.handler.handle_virtual_display_mode_result(result);
                    }
                    _ => {}
                },
                Some(message::Union::TestDelay(t)) => {
                    self.handler.handle_test_delay(t, peer).await;
                }
                Some(message::Union::AudioFrame(frame)) => {
                    if !self.handler.lc.read().unwrap().disable_audio.v {
                        self.audio_sender
                            .send(MediaData::AudioFrame(Box::new(frame)))
                            .ok();
                    }
                }
                Some(message::Union::FileAction(action)) => match action.union {
                    Some(file_action::Union::Send(s))
                        if s.file_type.enum_value()
                            == Ok(file_transfer_send_request::FileType::Printer) =>
                    {
                        log::debug!("Ignoring unsupported legacy remote print request");
                    }
                    Some(file_action::Union::SendConfirm(c)) => {
                        if let Some(job) = fs::get_job(c.id, &mut self.read_jobs) {
                            job.confirm(&c).await;
                        }
                    }
                    _ => {}
                },
                Some(message::Union::MessageBox(msgbox)) => {
                    self.handler
                        .msgbox(&msgbox.msgtype, &msgbox.title, &msgbox.text, "");
                }
                Some(message::Union::VoiceCallRequest(request)) => {
                    if request.is_connect {
                        // TODO: maybe we will do a voice call from the peer in the future.
                    } else {
                        log::debug!("The remote has requested to close the voice call");
                        if let Some(sender) = self.stop_voice_call_sender.take() {
                            allow_err!(sender.send(()));
                            self.handler.on_voice_call_closed("");
                        }
                    }
                }
                Some(message::Union::VoiceCallResponse(response)) => {
                    let ts = std::mem::replace(&mut self.voice_call_request_timestamp, None);
                    if let Some(ts) = ts {
                        if response.req_timestamp != ts.get() {
                            log::debug!("Possible encountering a voice call attack.");
                        } else {
                            if response.accepted {
                                // The peer accepted the voice call.
                                self.handler.on_voice_call_started();
                                self.stop_voice_call_sender = self.start_voice_call();
                            } else {
                                // The peer refused the voice call.
                                self.handler.on_voice_call_closed("");
                            }
                        }
                    }
                }
                Some(message::Union::PeerInfo(pi)) => {
                    self.handler.set_displays(&pi.displays);
                    self.handler.set_platform_additions(&pi.platform_additions);
                }
                Some(message::Union::ScreenshotResponse(response)) => {
                    crate::client::screenshot::set_screenshot(response.data);
                    self.handler
                        .handle_screenshot_resp(response.sid, response.msg);
                }
                Some(message::Union::TerminalResponse(response)) => {
                    use base::message_proto::terminal_response::Union;
                    if let Some(Union::Opened(opened)) = &response.union {
                        if opened.success && !opened.service_id.is_empty() {
                            let mut lc = self.handler.lc.write().unwrap();
                            let key = lc.get_key_terminal_service_id().to_owned();
                            lc.set_option(key, opened.service_id.clone());
                        }
                    }
                    self.handler.handle_terminal_response(response);
                }
                _ => {}
            }
        }
        true
    }

    fn set_peer_info(&mut self, pi: &PeerInfo) {
        self.peer_info.platform = pi.platform.clone();

        // Check features field for terminal support
        if let Some(features) = pi.features.as_ref() {
            self.peer_info.support_terminal = features.terminal;
        }

        if let Ok(platform_additions) =
            serde_json::from_str::<HashMap<String, serde_json::Value>>(&pi.platform_additions)
        {
            self.peer_info.is_installed = platform_additions
                .get("is_installed")
                .map(|v| v.as_bool())
                .flatten()
                .unwrap_or(false);
            self.peer_info.idd_impl = platform_additions
                .get("idd_impl")
                .map(|v| v.as_str())
                .flatten()
                .unwrap_or_default()
                .to_string();
            self.peer_info.support_view_camera = platform_additions
                .get("support_view_camera")
                .map(|v| v.as_bool())
                .flatten()
                .unwrap_or(false);
        }
    }

    async fn handle_back_notification(&mut self, notification: BackNotification) -> bool {
        match notification.union {
            Some(back_notification::Union::BlockInputState(state)) => {
                self.handle_back_msg_block_input(
                    state.enum_value_or(back_notification::BlockInputState::BlkStateUnknown),
                    notification.details,
                )
                .await;
            }
            Some(back_notification::Union::PrivacyModeState(state)) => {
                if !self
                    .handle_back_msg_privacy_mode(
                        state.enum_value_or(back_notification::PrivacyModeState::PrvStateUnknown),
                        notification.details,
                        notification.impl_key,
                    )
                    .await
                {
                    return false;
                }
            }
            _ => {}
        }
        true
    }

    #[inline(always)]
    fn update_block_input_state(&mut self, on: bool) {
        self.handler.update_block_input_state(on);
    }

    async fn handle_back_msg_block_input(
        &mut self,
        state: back_notification::BlockInputState,
        details: String,
    ) {
        match state {
            back_notification::BlockInputState::BlkOnSucceeded => {
                self.update_block_input_state(true);
            }
            back_notification::BlockInputState::BlkOnFailed => {
                self.handler.msgbox(
                    "custom-error",
                    "Block user input",
                    if details.is_empty() {
                        "Failed"
                    } else {
                        &details
                    },
                    "",
                );
                self.update_block_input_state(false);
            }
            back_notification::BlockInputState::BlkOffSucceeded => {
                self.update_block_input_state(false);
            }
            back_notification::BlockInputState::BlkOffFailed => {
                self.handler.msgbox(
                    "custom-error",
                    "Unblock user input",
                    if details.is_empty() {
                        "Failed"
                    } else {
                        &details
                    },
                    "",
                );
            }
            _ => {}
        }
    }

    #[inline(always)]
    fn update_privacy_mode(&mut self, impl_key: String, on: bool) {
        let mut config = self.handler.load_config();
        config.privacy_mode.v = on;
        if on {
            // For compatibility, version < 1.2.4, the default value is 'privacy_mode_impl_mag'.
            let impl_key = if impl_key.is_empty() {
                "privacy_mode_impl_mag".to_string()
            } else {
                impl_key
            };
            config
                .options
                .insert("privacy-mode-impl-key".to_string(), impl_key);
        }
        self.handler.save_config(config);

        self.handler.update_privacy_mode();
    }

    async fn handle_back_msg_privacy_mode(
        &mut self,
        state: back_notification::PrivacyModeState,
        details: String,
        impl_key: String,
    ) -> bool {
        match state {
            back_notification::PrivacyModeState::PrvOnByOther => {
                self.handler.msgbox(
                    "error",
                    "Connecting...",
                    "Someone turns on privacy mode, exit",
                    "",
                );
                return false;
            }
            back_notification::PrivacyModeState::PrvNotSupported => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Unsupported", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOnSucceeded => {
                self.handler
                    .msgbox("custom-nocancel", "Privacy mode", "Enter privacy mode", "");
                self.update_privacy_mode(impl_key, true);
            }
            back_notification::PrivacyModeState::PrvOnFailedDenied => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Peer denied", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOnFailedPlugin => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Please install plugins", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOnFailed => {
                self.handler.msgbox(
                    "custom-error",
                    "Privacy mode",
                    if details.is_empty() {
                        "Failed"
                    } else {
                        &details
                    },
                    "",
                );
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOffSucceeded => {
                self.handler
                    .msgbox("custom-nocancel", "Privacy mode", "Exit privacy mode", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOffByPeer => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Peer exit", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOffFailed => {
                self.handler.msgbox(
                    "custom-error",
                    "Privacy mode",
                    if details.is_empty() {
                        "Failed to turn off"
                    } else {
                        &details
                    },
                    "",
                );
            }
            back_notification::PrivacyModeState::PrvOffUnknown => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Turned off", "");
                // log::error!("Privacy mode is turned off with unknown reason");
                self.update_privacy_mode(impl_key, false);
            }
            _ => {}
        }
        true
    }

    #[cfg(all(target_os = "windows", not(feature = "flutter")))]
    fn check_clipboard_file_context(&self) {
        let enabled = *self.handler.server_file_transfer_enabled.read().unwrap()
            && self.handler.lc.read().unwrap().enable_file_copy_paste.v;
        ContextSend::enable(enabled);
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    async fn handle_cliprdr_msg(&mut self, clip: base::message_proto::Cliprdr, _peer: &mut Stream) {
        log::debug!("handling cliprdr msg from server peer");
        #[cfg(feature = "flutter")]
        if let Some(base::message_proto::cliprdr::Union::FormatList(_)) = &clip.union {
            if self.client_conn_id
                != clipboard::get_client_conn_id(&crate::flutter::get_cur_peer_id()).unwrap_or(0)
            {
                return;
            }
        }

        let Some(clip) = crate::clipboard_file::msg_2_clip(clip) else {
            log::warn!("failed to decode cliprdr msg from server peer");
            return;
        };

        let is_stopping_allowed = clip.is_beginning_message();
        let file_transfer_enabled = self.handler.is_file_clipboard_required();
        let stop = is_stopping_allowed && !file_transfer_enabled;
        log::debug!(
                "Process clipboard message from server peer, stop: {}, is_stopping_allowed: {}, file_transfer_enabled: {}",
                stop, is_stopping_allowed, file_transfer_enabled);
        if !stop {
            #[cfg(any(
                target_os = "windows",
                all(target_os = "macos", feature = "unix-file-copy-paste")
            ))]
            if let Err(e) = ContextSend::make_sure_enabled() {
                log::error!("failed to restart clipboard context: {}", e);
            };
            #[cfg(target_os = "windows")]
            {
                let _ = ContextSend::proc(|context| -> ResultType<()> {
                    context
                        .server_clip_file(self.client_conn_id, clip)
                        .map_err(|e| e.into())
                });
            }
            #[cfg(feature = "unix-file-copy-paste")]
            if crate::is_support_file_copy_paste_num(self.handler.lc.read().unwrap().version) {
                let mut out_msgs = vec![];

                #[cfg(target_os = "macos")]
                if clipboard::platform::unix::macos::should_handle_msg(&clip) {
                    if let Err(e) = ContextSend::proc(|context| -> ResultType<()> {
                        context
                            .server_clip_file(self.client_conn_id, clip)
                            .map_err(|e| e.into())
                    }) {
                        log::error!("failed to handle cliprdr msg: {}", e);
                    }
                } else {
                    out_msgs = unix_file_clip::serve_clip_messages(
                        ClipboardSide::Client,
                        clip,
                        self.client_conn_id,
                    );
                }

                #[cfg(not(target_os = "macos"))]
                {
                    out_msgs = unix_file_clip::serve_clip_messages(
                        ClipboardSide::Client,
                        clip,
                        self.client_conn_id,
                    );
                }

                for msg in out_msgs.into_iter() {
                    allow_err!(_peer.send(&msg).await);
                }
            }
        }
    }

    fn new_video_thread(&mut self, display: usize) {
        let video_queue = Arc::new(ArrayQueue::new(client::VIDEO_QUEUE_SIZE));
        let (video_sender, video_receiver) = std::sync::mpsc::channel::<MediaData>();
        let decode_fps = Arc::new(RwLock::new(None));
        let frame_count = Arc::new(RwLock::new(0));
        let discard_queue = Arc::new(RwLock::new(false));
        let video_thread = VideoThread {
            video_queue,
            video_sender,
            queued_frames: Default::default(),
            decode_fps: decode_fps.clone(),
            frame_count: frame_count.clone(),
            fps_control: Default::default(),
            discard_queue: discard_queue.clone(),
        };
        let handler = self.handler.ui_handler.clone();
        crate::client::start_video_thread(
            self.handler.clone(),
            display,
            video_receiver,
            decode_fps,
            self.chroma.clone(),
            discard_queue,
            move |display: usize,
                  data: &mut scrap::ImageRgb,
                  _texture: *mut c_void,
                  pixelbuffer: bool| {
                *frame_count.write().unwrap() += 1;
                if pixelbuffer {
                    handler.on_rgba(display, data);
                } else {
                    #[cfg(all(feature = "vram", feature = "flutter"))]
                    handler.on_texture(display, _texture);
                }
            },
        );
        self.video_threads.insert(display, video_thread);
        if self.video_threads.len() == 1 {
            let auto_record = LocalConfig::get_bool_option(keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING);
            self.handler.lc.write().unwrap().record_state = auto_record;
            self.update_record_state();
        }
    }

    fn update_record_state(&mut self) {
        // state
        let permission = self.handler.lc.read().unwrap().record_permission;
        if !permission {
            self.handler.lc.write().unwrap().record_state = false;
        }
        let state = self.handler.lc.read().unwrap().record_state;
        let start = state && permission;
        if self.last_record_state == start {
            return;
        }
        self.last_record_state = start;
        log::info!("record screen start: {start}");
        // update local
        for (_, v) in self.video_threads.iter_mut() {
            v.video_sender.send(MediaData::RecordScreen(start)).ok();
        }
        self.handler.update_record_status(start);
        // update remote
        let mut misc = Misc::new();
        misc.set_client_record_status(start);
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.sender.send(Data::Message(msg)).ok();
    }
}

struct RemoveJob {
    files: Vec<FileEntry>,
    path: String,
    sep: &'static str,
    is_remote: bool,
    no_confirm: bool,
    last_update_job_status: Instant,
}

impl RemoveJob {
    fn new(files: Vec<FileEntry>, path: String, sep: &'static str, is_remote: bool) -> Self {
        Self {
            files,
            path,
            sep,
            is_remote,
            no_confirm: false,
            last_update_job_status: Instant::now(),
        }
    }

    pub fn _gen_meta(&self) -> RemoveJobMeta {
        RemoveJobMeta {
            path: self.path.clone(),
            is_remote: self.is_remote,
            no_confirm: self.no_confirm,
        }
    }
}

#[derive(Debug, Default)]
struct FpsControl {
    refresh_times: usize,
    last_refresh_instant: Option<Instant>,
    idle_counter: usize,
    received_frame: bool,
}

impl FpsControl {
    fn allow_refresh(&mut self, interval: Duration) -> bool {
        let now = Instant::now();
        if self
            .last_refresh_instant
            .is_some_and(|last| now - last < interval)
        {
            return false;
        }
        self.last_refresh_instant = Some(now);
        true
    }
}

struct VideoThread {
    video_queue: Arc<ArrayQueue<QueuedVideoFrame>>,
    video_sender: MediaSender,
    // Keyframes and retained delta queues share one decoder backlog.
    queued_frames: Arc<AtomicUsize>,
    decode_fps: Arc<RwLock<Option<usize>>>,
    frame_count: Arc<RwLock<usize>>,
    discard_queue: Arc<RwLock<bool>>,
    fps_control: FpsControl,
}

impl VideoThread {
    fn queued_frame_count(&self) -> usize {
        self.queued_frames.load(Ordering::Relaxed)
    }
}

impl Drop for VideoThread {
    fn drop(&mut self) {
        // since channels are buffered, messages sent before the disconnect will still be properly received.
        *self.discard_queue.write().unwrap() = true;
    }
}

#[cfg(all(test, feature = "flutter"))]
#[tokio::test]
async fn desktop_session_does_not_erase_paused_file_transfers() {
    const CHILD: &str = "SUBNETDESK_TEST_FILE_TRANSFER_SNAPSHOT";
    if std::env::var_os(CHILD).is_none() {
        let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "client::io_loop::desktop_session_does_not_erase_paused_file_transfers",
            ])
            .env("SUBNETDESK_DATA_DIR", &directory)
            .env(CHILD, "1")
            .output()
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
    let peer = "a".repeat(64);
    let session = Session::<crate::flutter::FlutterHandler>::default();
    session.lc.write().unwrap().initialize(peer.clone(), ConnType::DEFAULT_CONN, None);

    let mut saved = PeerConfig::load(&peer);
    saved.transfer.read_jobs = vec!["paused upload metadata".into()];
    saved.transfer.write_jobs = vec!["paused download metadata".into()];
    saved.store(&peer);

    let (_ui, receiver) = mpsc::unbounded_channel();
    let (sender, _events) = mpsc::unbounded_channel();
    let mut remote = Remote::new(session.clone(), receiver, sender);
    remote.is_connected = true;
    remote.sync_jobs_status_to_local().await;
    assert_eq!(PeerConfig::load(&peer).transfer, saved.transfer);

    session.lc.write().unwrap().toggle_option("test-session-option".into());
    let updated = PeerConfig::load(&peer);
    assert_eq!(updated.transfer, saved.transfer);
    assert_eq!(updated.options.get("test-session-option").map(String::as_str), Some("Y"));

    session.lc.write().unwrap().conn_type = ConnType::FILE_TRANSFER;
    remote.sync_jobs_status_to_local().await;
    assert_eq!(PeerConfig::load(&peer).transfer, TransferSerde::default());
}

#[cfg(all(test, feature = "flutter"))]
#[tokio::test]
async fn delayed_fps_feedback_does_not_override_a_new_target() {
    let session = Session::<crate::flutter::FlutterHandler>::default();
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let (_unused, remote_receiver) = mpsc::unbounded_channel();
    let remote = Remote::new(session.clone(), remote_receiver, sender);

    let previous_target = Some(60);
    *session.lc.read().unwrap().custom_fps.lock().unwrap() = previous_target;
    // The preset changes while the I/O thread is computing feedback for 60 FPS.
    *session.lc.read().unwrap().custom_fps.lock().unwrap() = Some(120);

    remote.send_fps_feedback(previous_target, 54);
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(session.lc.read().unwrap().last_auto_fps, None);

    remote.send_fps_feedback(Some(120), 120);
    let Data::Message(message) = receiver.try_recv().unwrap() else {
        panic!("Expected frame rate feedback");
    };
    assert_eq!(message.misc().auto_adjust_fps(), 120);
    assert_eq!(session.lc.read().unwrap().last_auto_fps, Some(120));
}

#[cfg(all(test, feature = "flutter"))]
#[tokio::test]
async fn fps_feedback_keeps_the_requested_rate_until_the_decoder_is_overloaded() {
    let session = Session::<crate::flutter::FlutterHandler>::default();
    *session.lc.read().unwrap().custom_fps.lock().unwrap() = Some(120);
    let (_ui, receiver) = mpsc::unbounded_channel();
    let (sender, mut feedback) = mpsc::unbounded_channel();
    let mut remote = Remote::new(session, receiver, sender);
    let (video_sender, _video_receiver) = std::sync::mpsc::channel();
    let queue = Arc::new(ArrayQueue::new(client::VIDEO_QUEUE_SIZE));
    let queued_frames = Arc::new(AtomicUsize::new(0));
    remote.video_threads.insert(
        0,
        VideoThread {
            video_queue: queue.clone(),
            video_sender,
            queued_frames: queued_frames.clone(),
            decode_fps: Arc::new(RwLock::new(Some(100))),
            frame_count: Default::default(),
            discard_queue: Default::default(),
            fps_control: Default::default(),
        },
    );
    let (new_display_sender, _new_display_receiver) = std::sync::mpsc::channel();
    let new_display_decode_fps = Arc::new(RwLock::new(None));
    let new_display_queue = Arc::new(ArrayQueue::new(client::VIDEO_QUEUE_SIZE));
    let new_display_queued_frames = Arc::new(AtomicUsize::new(0));
    remote.video_threads.insert(
        1,
        VideoThread {
            video_queue: new_display_queue.clone(),
            video_sender: new_display_sender,
            queued_frames: new_display_queued_frames.clone(),
            decode_fps: new_display_decode_fps.clone(),
            frame_count: Default::default(),
            discard_queue: Default::default(),
            fps_control: Default::default(),
        },
    );
    let take_fps =
        |feedback: &mut mpsc::UnboundedReceiver<Data>| match feedback.try_recv().unwrap() {
            Data::Message(message) => message.misc().auto_adjust_fps(),
            _ => panic!("Expected frame rate feedback"),
        };
    let tick = |remote: &mut Remote<_>, receiving: &[usize]| {
        for display in receiving {
            remote
                .video_threads
                .get_mut(display)
                .unwrap()
                .fps_control
                .received_frame = true;
        }
        remote.fps_control(true);
    };
    tick(&mut remote, &[0]);
    // The first estimate alone should not limit a decoder with an empty queue.
    assert_eq!(take_fps(&mut feedback), 120);
    *remote.video_threads[&0].decode_fps.write().unwrap() = Some(125);

    for _ in 0..65 {
        queue
            .push(QueuedVideoFrame::new(VideoFrame::new(), &queued_frames))
            .unwrap();
    }
    tick(&mut remote, &[0]);
    assert_eq!(take_fps(&mut feedback), 108);

    while queue.pop().is_some() {}
    for _ in 0..4 {
        tick(&mut remote, &[0]);
    }
    assert_eq!(take_fps(&mut feedback), 120);

    *new_display_decode_fps.write().unwrap() = Some(50);
    for _ in 0..2 {
        new_display_queue
            .push(QueuedVideoFrame::new(
                VideoFrame::new(),
                &new_display_queued_frames,
            ))
            .unwrap();
    }
    // Display 1 is receiving data even though the decoder has not output a frame.
    assert_eq!(*remote.video_threads[&1].frame_count.read().unwrap(), 0);
    tick(&mut remote, &[0, 1]);
    assert_eq!(take_fps(&mut feedback), 45);

    // Display 1 stopped receiving frames, but its old queue still has a backlog.
    for _ in 0..98 {
        new_display_queue
            .push(QueuedVideoFrame::new(
                VideoFrame::new(),
                &new_display_queued_frames,
            ))
            .unwrap();
    }
    *remote.video_threads[&0].decode_fps.write().unwrap() = Some(100);
    for _ in 0..2 {
        queue
            .push(QueuedVideoFrame::new(VideoFrame::new(), &queued_frames))
            .unwrap();
    }
    remote.handler.lc.write().unwrap().last_auto_fps = Some(120);
    tick(&mut remote, &[0]);
    assert_eq!(take_fps(&mut feedback), 90);
    assert_eq!(remote.video_threads[&1].fps_control.refresh_times, 0);

    // A stable decoder can return to the requested rate even within the deadband.
    while queue.pop().is_some() {}
    *remote.video_threads[&0].decode_fps.write().unwrap() = Some(125);
    for previous in [118, 119] {
        remote.handler.lc.write().unwrap().last_auto_fps = Some(previous);
        let active = remote.video_threads.get_mut(&0).unwrap();
        active.fps_control.idle_counter = 0;
        for _ in 0..3 {
            tick(&mut remote, &[0]);
            assert!(matches!(
                feedback.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
        tick(&mut remote, &[0]);
        assert_eq!(take_fps(&mut feedback), 120);
    }

    // Frames from a 1 FPS source can arrive on either side of a feedback tick.
    remote.handler.lc.write().unwrap().last_auto_fps = Some(1);
    remote
        .video_threads
        .get_mut(&0)
        .unwrap()
        .fps_control
        .idle_counter = 0;
    for _ in 0..3 {
        tick(&mut remote, &[0]);
        tick(&mut remote, &[]);
        assert!(matches!(
            feedback.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
    tick(&mut remote, &[0]);
    assert_eq!(take_fps(&mut feedback), 120);
}

#[cfg(all(test, feature = "flutter"))]
#[tokio::test]
async fn overflowing_video_requests_one_refresh_and_limits_an_unmeasured_decoder() {
    let session = Session::<crate::flutter::FlutterHandler>::default();
    *session.lc.read().unwrap().custom_fps.lock().unwrap() = Some(120);
    let (_ui, receiver) = mpsc::unbounded_channel();
    let (sender, mut feedback) = mpsc::unbounded_channel();
    *session.sender.write().unwrap() = Some(sender.clone());
    let mut remote = Remote::new(session, receiver, sender);
    remote.first_frame = true;
    let (video_sender, video_receiver) = std::sync::mpsc::channel();
    let queue = Arc::new(ArrayQueue::new(client::VIDEO_QUEUE_SIZE));
    let decode_fps = Arc::new(RwLock::new(None));
    remote.video_threads.insert(
        0,
        VideoThread {
            video_queue: queue.clone(),
            video_sender,
            queued_frames: Default::default(),
            decode_fps: decode_fps.clone(),
            frame_count: Default::default(),
            discard_queue: Default::default(),
            fps_control: Default::default(),
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
    let (_accepted, _) = listener.accept().await.unwrap();
    let mut peer = Stream::from(tcp, address);
    let mut frame = Message::new();
    frame.set_video_frame(VideoFrame::new());
    let bytes = frame.write_to_bytes().unwrap();

    assert!(remote.handle_msg_from_peer(&bytes, &mut peer).await);
    remote.fps_control(true);
    assert!(feedback.try_recv().is_err());

    for _ in 0..client::VIDEO_QUEUE_SIZE + 4 {
        assert!(remote.handle_msg_from_peer(&bytes, &mut peer).await);
    }
    assert_eq!(
        remote.video_threads[&0].queued_frame_count(),
        client::VIDEO_QUEUE_SIZE
    );
    let mut refreshes = 0;
    while let Ok(Data::Message(message)) = feedback.try_recv() {
        assert!(message.misc().refresh_video());
        refreshes += 1;
    }
    assert_eq!(refreshes, 1);

    remote.fps_control(true);
    let Data::Message(reduced) = feedback.try_recv().unwrap() else {
        panic!("expected rate feedback for the congested queue");
    };
    assert_eq!(reduced.misc().auto_adjust_fps(), 108);
    assert!(feedback.try_recv().is_err());

    remote.video_threads.get_mut(&0).unwrap().fps_control.last_refresh_instant =
        Some(Instant::now() - Duration::from_secs(2));
    assert!(remote.handle_msg_from_peer(&bytes, &mut peer).await);
    let Data::Message(retry) = feedback.try_recv().unwrap() else {
        panic!("expected a keyframe refresh retry as long as the queue overflows");
    };
    assert!(retry.misc().refresh_video());

    while queue.pop().is_some() {}
    assert_eq!(remote.video_threads[&0].queued_frame_count(), 0);
    *decode_fps.write().unwrap() = Some(150);
    for _ in 0..4 {
        assert!(remote.handle_msg_from_peer(&bytes, &mut peer).await);
        queue.pop();
        remote.fps_control(true);
    }
    let Data::Message(restored) = feedback.try_recv().unwrap() else {
        panic!("expected the requested rate after the decoder recovers");
    };
    assert_eq!(restored.misc().auto_adjust_fps(), 120);
    assert!(feedback.try_recv().is_err());
    while video_receiver.try_recv().is_ok() {}

    let packet = |pts: i64, key: bool| {
        let mut frame = VideoFrame::new();
        frame.set_vp9s(EncodedVideoFrames {
            frames: vec![EncodedVideoFrame {
                pts,
                key,
                ..Default::default()
            }],
            ..Default::default()
        });
        let mut message = Message::new();
        message.set_video_frame(frame);
        message.write_to_bytes().unwrap()
    };
    assert!(remote
        .handle_msg_from_peer(&packet(10, false), &mut peer)
        .await);
    assert!(remote
        .handle_msg_from_peer(&packet(11, true), &mut peer)
        .await);
    for pts in 12..13 + client::VIDEO_QUEUE_SIZE as i64 {
        assert!(remote
            .handle_msg_from_peer(&packet(pts, false), &mut peer)
            .await);
    }
    // A worker still processing older wakeups must not read deltas that need
    // keyframe 11 until it handles that keyframe.
    let MediaData::VideoQueue(older) = video_receiver.try_recv().unwrap() else {
        panic!("expected the delta preceding the keyframe");
    };
    assert_eq!(older.pop().unwrap().into_frame().vp9s().frames[0].pts, 10);
    let MediaData::VideoFrame(keyframe) = video_receiver.try_recv().unwrap() else {
        panic!("expected the new keyframe between delta queues");
    };
    assert_eq!(keyframe.into_frame().vp9s().frames[0].pts, 11);
    let MediaData::VideoQueue(newer) = video_receiver.try_recv().unwrap() else {
        panic!("expected a delta following the keyframe");
    };
    assert_eq!(newer.pop().unwrap().into_frame().vp9s().frames[0].pts, 13);

    while feedback.try_recv().is_ok() {}
    assert!(remote
        .handle_msg_from_peer(&packet(1000, true), &mut peer)
        .await);
    assert!(remote.video_threads[&0].video_queue.is_empty());
    // A keyframe opens a new delta queue. The decoder is still behind on old frames.
    remote.fps_control(true);
    assert!(
        std::iter::from_fn(|| feedback.try_recv().ok())
            .any(|data| matches!(data, Data::Message(msg) if msg.misc().auto_adjust_fps() == 108)),
        "the new queue must not hide frames still waiting in the previous queue"
    );
}

#[cfg(test)]
mod lan_login_tests {
    use super::*;

    #[tokio::test]
    async fn stalled_credential_store_times_out() {
        let (_sender, mut receiver) = mpsc::unbounded_channel();
        let mut pending = VecDeque::new();
        assert_eq!(
            wait_for_lan_login(
                std::future::pending(),
                &mut receiver,
                &mut pending,
                Duration::from_millis(10),
            )
            .await,
            LanLoginOutcome::TimedOut,
        );
    }

    #[tokio::test]
    async fn close_cancels_a_stalled_credential_store() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut pending = VecDeque::new();
        sender.send(Data::Close).unwrap();
        assert_eq!(
            wait_for_lan_login(
                std::future::pending(),
                &mut receiver,
                &mut pending,
                Duration::from_secs(10),
            )
            .await,
            LanLoginOutcome::Cancelled,
        );
    }

    #[tokio::test]
    async fn successful_login_preserves_queued_ui_messages() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut pending = VecDeque::new();
        sender.send(Data::SubmitLanCredentials).unwrap();
        sender.send(Data::TrustLanDevice).unwrap();
        assert_eq!(
            wait_for_lan_login(
                std::future::ready(()),
                &mut receiver,
                &mut pending,
                Duration::from_secs(10),
            )
            .await,
            LanLoginOutcome::Ready,
        );
        assert!(matches!(
            pending.pop_front(),
            Some(Data::SubmitLanCredentials)
        ));
        assert!(matches!(pending.pop_front(), Some(Data::TrustLanDevice)));
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn closed_ui_channel_cancels_login() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        drop(sender);
        assert_eq!(
            wait_for_lan_login(
                std::future::pending(),
                &mut receiver,
                &mut VecDeque::new(),
                Duration::from_secs(10),
            )
            .await,
            LanLoginOutcome::Cancelled,
        );
    }
}
