use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::Duration,
};
#[cfg(not(target_os = "ios"))]
use std::sync::Arc;

use cidr_utils::cidr::{IpCidr, Ipv4Cidr};
use hbb_common::{
    config::{option2bool, Config},
    log,
    tcp::listen_any,
    tokio::{self, sync::watch},
    ResultType, Stream,
};

#[cfg(not(target_os = "ios"))]
use crate::server::{new as new_server, ServerPtr};

static RESTART_GENERATION: AtomicU64 = AtomicU64::new(0);

pub const RUNTIME_STATE_STOPPED: &str = "stopped";
pub const RUNTIME_STATE_STARTING: &str = "starting";
pub const RUNTIME_STATE_LISTENING: &str = "listening";
pub const RUNTIME_STATE_FAILED: &str = "failed";

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub struct LanServerRuntimeStatus {
    pub state: String,
    pub last_error: String,
    pub(crate) listeners: Option<LanListenerConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) host_info: Option<String>,
}

impl LanServerRuntimeStatus {
    pub(crate) fn new(state: &str, last_error: String) -> Self {
        Self {
            state: state.to_owned(),
            last_error,
            listeners: None,
            host_info: None,
        }
    }
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct LanListenerConfig {
    pub addresses: Vec<IpAddr>,
    pub port: u16,
}

lazy_static::lazy_static! {
    static ref RUNTIME_STATUS: Mutex<LanServerRuntimeStatus> = Mutex::new(
        LanServerRuntimeStatus::new(RUNTIME_STATE_STARTING, String::new()),
    );
}

fn set_runtime_status(state: &str, last_error: String) {
    *RUNTIME_STATUS.lock().unwrap() = LanServerRuntimeStatus::new(state, last_error);
}

pub struct LanServer;

impl LanServer {
    pub fn restart() {
        RESTART_GENERATION.fetch_add(1, Ordering::SeqCst);
        // Keep reporting the old endpoints until the listener loop leaves them.
        let mut status = RUNTIME_STATUS.lock().unwrap();
        status.state = RUNTIME_STATE_STARTING.to_owned();
        status.last_error.clear();
        log::info!("LAN server restart requested");
    }

    pub fn is_running() -> bool {
        RUNTIME_STATUS.lock().unwrap().listeners.is_some()
    }

    pub fn runtime_status() -> LanServerRuntimeStatus {
        RUNTIME_STATUS.lock().unwrap().clone()
    }

    pub(crate) fn is_discoverable() -> bool {
        // Discovery advertises presence, independently of incoming access.
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        return !desktop_stopping();
        #[cfg(any(target_os = "android", target_os = "ios"))]
        return Self::is_running() && service_ready();
    }

    #[cfg(not(target_os = "ios"))]
    pub async fn start() {
        let server = new_server();
        if !crate::is_wayland_greeter() {
            start_auxiliary_services_once();
        }
        loop {
            let generation = RESTART_GENERATION.load(Ordering::SeqCst);
            let signature = listener_signature();
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            if crate::desktop_runtime::is_stopping() {
                server.write().unwrap().close_connections();
                set_runtime_status(RUNTIME_STATE_STOPPED, String::new());
                return;
            }
            if !service_ready() {
                server.write().unwrap().close_connections();
                set_runtime_status(RUNTIME_STATE_STOPPED, String::new());
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            let (stop_tx, stop_rx) = watch::channel(false);
            let mut listeners = match bind_listeners(&server, &stop_rx).await {
                Ok(result) => result,
                Err(err) => {
                    log::error!("Failed to start LAN server: {err}");
                    set_runtime_status(RUNTIME_STATE_FAILED, err.to_string());
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            listeners.report_status();
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if generation != RESTART_GENERATION.load(Ordering::SeqCst)
                    || signature != listener_signature()
                    || !service_ready()
                    || desktop_stopping()
                {
                    break;
                }
                if !listeners.pending.is_empty() {
                    listeners.retry_pending(&server, &stop_rx);
                    listeners.report_status();
                }
            }
            if stop_tx.send(true).is_err() {
                log::debug!("LAN listener stop receivers already closed");
            }
            set_runtime_status(
                if service_ready() {
                    RUNTIME_STATE_STARTING
                } else {
                    RUNTIME_STATE_STOPPED
                },
                String::new(),
            );
            for handle in listeners.tasks {
                if let Err(err) = handle.await {
                    log::debug!("LAN listener task ended: {err}");
                }
            }
        }
    }
}

pub fn normalize_listen_addresses(value: &str) -> ResultType<String> {
    Ok(parse_listen_addresses(value)?
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(","))
}

pub(crate) fn parse_listen_addresses(value: &str) -> ResultType<Vec<IpAddr>> {
    let mut addresses = Vec::new();
    let mut seen = HashSet::new();
    for value in value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let address = value
            .parse::<IpAddr>()
            .map(normalize_mapped_ip)
            .map_err(|_| hbb_common::anyhow::anyhow!("Invalid listen address: {value}"))?;
        // An IPv4-mapped IPv6 address needs an IPv4 listener on Windows.
        if seen.insert(address) {
            addresses.push(address);
        }
    }
    // Binding the wildcard already reserves every address in its own family.
    // A second socket for a covered address can fail when address reuse is off.
    let all_ipv4 = seen.contains(&IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let all_ipv6 = seen.contains(&IpAddr::V6(Ipv6Addr::UNSPECIFIED));
    addresses.retain(|address| {
        address.is_unspecified()
            || match address {
                IpAddr::V4(_) => !all_ipv4,
                IpAddr::V6(_) => !all_ipv6,
            }
    });
    Ok(addresses)
}

pub(crate) fn configured_listen_addresses() -> ResultType<Vec<IpAddr>> {
    parse_listen_addresses(&Config::get_option("lan-listen-addresses"))
}

pub(crate) fn discovery_listener_config() -> ResultType<LanListenerConfig> {
    if let Some(active) = RUNTIME_STATUS.lock().unwrap().listeners.clone() {
        return Ok(active);
    }
    // Desktop discovery also publishes presence when incoming access is off.
    Ok(LanListenerConfig {
        addresses: configured_listen_addresses()?,
        port: listen_port(),
    })
}

pub(crate) fn listener_covers_address(listeners: &[IpAddr], address: IpAddr) -> bool {
    listeners.is_empty()
        || listeners.iter().any(|listener| {
            *listener == address
                || (listener.is_unspecified() && listener.is_ipv4() == address.is_ipv4())
        })
}

#[cfg(not(target_os = "ios"))]
pub(crate) fn bind_configured_listener(
    endpoint: SocketAddr,
    reuse: bool,
) -> std::io::Result<std::net::TcpListener> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(endpoint),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    if endpoint.is_ipv6() {
        // An explicit IPv6 address covers only IPv6, regardless of system defaults.
        socket.set_only_v6(true)?;
    }
    if reuse {
        #[cfg(all(unix, not(target_os = "illumos")))]
        let _ = socket.set_reuse_port(true);
        let _ = socket.set_reuse_address(true);
    }
    socket.bind(&endpoint.into())?;
    socket.listen(128)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

pub fn normalize_allowed_networks(value: &str) -> ResultType<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|network| {
            if !network.contains('/') {
                return Err(hbb_common::anyhow::anyhow!(
                    "Invalid allowed network: {network}"
                ));
            }
            parse_source_network(network)
                .map(|network| network.to_string())
                .ok_or_else(|| hbb_common::anyhow::anyhow!("Invalid allowed network: {network}"))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|networks| networks.join(","))
}

fn parse_source_network(network: &str) -> Option<IpCidr> {
    if let Some((address, bits)) = network.split_once('/') {
        if let (Ok(IpAddr::V6(address)), Ok(bits @ 96..=128)) =
            (address.parse::<IpAddr>(), bits.parse::<u8>())
        {
            if let Some(address) = address.to_ipv4_mapped() {
                return Ipv4Cidr::from_prefix_and_bits(address, bits - 96)
                    .ok()
                    .map(IpCidr::V4);
            }
        }
    }
    IpCidr::from_str(network).ok()
}

fn desktop_stopping() -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return crate::desktop_runtime::is_stopping();
    #[cfg(any(target_os = "android", target_os = "ios"))]
    false
}

fn service_ready() -> bool {
    !desktop_stopping() && Config::lan_credentials_configured()
        && crate::host_permissions::ready()
        && !option2bool("stop-service", &Config::get_option("stop-service"))
}

fn listen_port() -> u16 {
    if crate::is_wayland_greeter() {
        return 22120;
    }
    Config::get_option("lan-listen-port")
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .unwrap_or(crate::lan::DEFAULT_PORT)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ListenerOptions {
    stopped: bool,
    lan_port: u16,
    lan_addresses: Result<Vec<IpAddr>, String>,
    web_enabled: bool,
    web_port: String,
    web_certificate: String,
    web_key: String,
    web_addresses: String,
    web_networks: String,
    web_hosts: String,
    web_permission_profile: String,
    invalid_inherited_web_networks: bool,
}

impl ListenerOptions {
    pub(crate) fn current() -> Self {
        let web_enabled = Config::get_option("web-access-enabled") == "Y";
        let web_networks = Config::get_option("web-allowed-networks");
        // Admission reads the LAN allowlist for each connection. Rebind only when
        // its validity changes whether Web can bind with the inherited policy.
        let invalid_inherited_web_networks = web_enabled
            && web_networks.trim().is_empty()
            && normalize_allowed_networks(&Config::get_option("lan-allowed-networks")).is_err();

        Self {
            stopped: Config::get_bool_option("stop-service"),
            lan_port: listen_port(),
            lan_addresses: configured_listen_addresses().map_err(|error| error.to_string()),
            web_enabled,
            web_port: Config::get_option("web-listen-port"),
            web_certificate: Config::get_option("web-certificate-path"),
            web_key: Config::get_option("web-private-key-path"),
            web_addresses: Config::get_option("web-listen-addresses"),
            web_networks,
            web_hosts: Config::get_option("web-allowed-hosts"),
            web_permission_profile: Config::get_option("web-permission-profile"),
            invalid_inherited_web_networks,
        }
    }
}

fn listener_signature() -> (ListenerOptions, Vec<String>) {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let web_certificate_addresses = crate::web_gateway::certificate_address_signature();
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let web_certificate_addresses = Vec::new();
    (ListenerOptions::current(), web_certificate_addresses)
}

#[cfg(not(target_os = "ios"))]
struct ListenerTasks {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    bound: LanListenerConfig,
    pending: Vec<(SocketAddr, String)>,
    pending_refusals: Arc<tokio::sync::Semaphore>,
}

#[cfg(not(target_os = "ios"))]
impl ListenerTasks {
    fn start_native(
        &mut self,
        listener: tokio::net::TcpListener,
        server: &ServerPtr,
        stop_rx: &watch::Receiver<bool>,
    ) -> std::io::Result<()> {
        let address = listener.local_addr()?.ip();
        self.bound.addresses.push(address);
        if address == IpAddr::V6(Ipv6Addr::UNSPECIFIED)
            && matches!(socket2::SockRef::from(&listener).only_v6(), Ok(false))
        {
            self.bound.addresses.push(Ipv4Addr::UNSPECIFIED.into());
        }
        self.tasks.push(spawn_native_listener(
            listener,
            server.clone(),
            stop_rx.clone(),
            self.pending_refusals.clone(),
        ));
        Ok(())
    }

    fn retry_pending(&mut self, server: &ServerPtr, stop_rx: &watch::Receiver<bool>) {
        // Retry only unavailable endpoints so the working interfaces keep listening.
        let mut pending = std::mem::take(&mut self.pending);
        pending.retain_mut(|(endpoint, previous_error)| {
            match bind_configured_listener(*endpoint, true)
                .and_then(tokio::net::TcpListener::from_std)
                .and_then(|listener| self.start_native(listener, server, stop_rx))
            {
                Ok(()) => false,
                Err(err) => {
                    let error = format!("Failed to listen on {endpoint}: {err}");
                    if error != *previous_error {
                        log::warn!("{error}");
                        *previous_error = error;
                    }
                    true
                }
            }
        });
        self.pending = pending;
    }

    fn pending_errors(&self) -> String {
        self.pending
            .iter()
            .map(|(_, error)| error.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn report_status(&self) {
        *RUNTIME_STATUS.lock().unwrap() = LanServerRuntimeStatus {
            state: RUNTIME_STATE_LISTENING.to_owned(),
            last_error: self.pending_errors(),
            listeners: Some(self.bound.clone()),
            host_info: None,
        };
    }
}

#[cfg(not(target_os = "ios"))]
async fn bind_listeners(
    server: &ServerPtr,
    stop_rx: &watch::Receiver<bool>,
) -> ResultType<ListenerTasks> {
    let port = listen_port();
    let addresses = configured_listen_addresses()?;
    let mut listeners = ListenerTasks {
        tasks: Vec::new(),
        bound: LanListenerConfig {
            addresses: Vec::new(),
            port,
        },
        pending: addresses
            .into_iter()
            .map(|address| (SocketAddr::new(address, port), String::new()))
            .collect(),
        pending_refusals: Arc::new(tokio::sync::Semaphore::new(8)),
    };
    if listeners.pending.is_empty() {
        let listener = listen_any(port)
            .await
            .map_err(|err| hbb_common::anyhow::anyhow!("Failed to listen on port {port}: {err}"))?;
        listeners.start_native(listener, server, stop_rx)?;
    } else {
        listeners.retry_pending(server, stop_rx);
        if listeners.bound.addresses.is_empty() {
            hbb_common::bail!("{}", listeners.pending_errors());
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if !crate::is_wayland_greeter() {
        match crate::web_gateway::bind(server.clone(), stop_rx.clone()).await {
            Ok(handles) => listeners.tasks.extend(handles),
            Err(err) => {
                log::error!("Failed to start optional Web access: {err}");
                crate::web_gateway::record_start_failure(&err.to_string());
            }
        }
    }
    Ok(listeners)
}

#[cfg(not(target_os = "ios"))]
fn spawn_native_listener(
    listener: tokio::net::TcpListener,
    server: ServerPtr,
    mut stop_rx: watch::Receiver<bool>,
    pending_refusals: Arc<tokio::sync::Semaphore>,
) -> tokio::task::JoinHandle<()> {
    if let Ok(address) = listener.local_addr() {
        log::info!("LAN server listening on {address}");
    }
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, addr)) => {
                            let addr = normalize_source_addr(addr);
                            if !source_allowed(addr.ip()) {
                                log::warn!("Rejected LAN connection from disallowed source {addr}");
                                if let (Ok(local_addr), Ok(permit)) = (
                                    stream.local_addr(),
                                    pending_refusals.clone().try_acquire_owned(),
                                ) {
                                    tokio::spawn(async move {
                                        let _permit = permit;
                                        crate::lan_protocol::refuse_source_network(stream, local_addr, addr.ip()).await;
                                    });
                                }
                                continue;
                            }
                            if let Err(err) = stream.set_nodelay(true) {
                                log::debug!("Failed to enable TCP_NODELAY for {addr}: {err}");
                            }
                            let local_addr = match stream.local_addr() {
                                Ok(value) => value,
                                Err(err) => {
                                    log::warn!("Failed to read local address for {addr}: {err}");
                                    continue;
                                }
                            };
                            let server = server.clone();
                            tokio::spawn(async move {
                                let stream = Stream::from(stream, local_addr);
                                if let Err(err) = crate::server::create_lan_connection(server, stream, addr, false).await {
                                    log::warn!("LAN connection from {addr} failed: {err}");
                                }
                            });
                        }
                        Err(err) => {
                            log::warn!("LAN listener accept failed: {err}");
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    }
                }
            }
        }
    })
}

pub fn source_allowed(ip: IpAddr) -> bool {
    let configured = Config::get_option("lan-allowed-networks");
    source_allowed_with(ip, &configured)
}

pub(crate) fn source_allowed_with(ip: IpAddr, configured: &str) -> bool {
    let ip = normalize_mapped_ip(ip);
    if configured.trim().is_empty() {
        return in_default_lan_network(ip);
    }
    configured
        .split(',')
        .map(str::trim)
        .filter_map(parse_source_network)
        .any(|network| network.contains(ip))
}

pub(crate) fn in_default_lan_network(ip: IpAddr) -> bool {
    let ip = normalize_mapped_ip(ip);
    [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "100.64.0.0/10",
        "127.0.0.0/8",
        "169.254.0.0/16",
        "fc00::/7",
        "fe80::/10",
        "::1/128",
    ]
    .into_iter()
    .filter_map(parse_source_network)
    .any(|network| network.contains(ip))
}

fn normalize_source_addr(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(normalize_mapped_ip(addr.ip()), addr.port())
}

fn normalize_mapped_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ipv6) => ipv6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(ipv6)),
        IpAddr::V4(_) => ip,
    }
}

#[cfg(not(target_os = "ios"))]
fn start_auxiliary_services_once() {
    std::thread::spawn(|| {
        if let Err(err) = crate::lan::start_listening() {
            log::warn!("LAN discovery stopped: {err}");
        }
    });
    #[cfg(target_os = "linux")]
    if crate::is_server() {
        crate::platform::linux_desktop_manager::start_xdesktop();
    }
    scrap::codec::test_av1();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_os = "ios"))]
    #[tokio::test]
    async fn an_unavailable_listen_address_keeps_the_other_listener_open() {
        const PROFILE: &str = "SUBNETDESK_TEST_PARTIAL_LISTEN";
        if std::env::var_os(PROFILE).is_none() {
            let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lan_server::tests::an_unavailable_listen_address_keeps_the_other_listener_open",
                ])
                .env(PROFILE, "1")
                .env("SUBNETDESK_DATA_DIR", &directory)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(directory);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        let occupied = bind_configured_listener((Ipv6Addr::LOCALHOST, 0).into(), false).unwrap();
        let ipv6 = occupied.local_addr().unwrap();
        let ipv4 = SocketAddr::from((Ipv4Addr::LOCALHOST, ipv6.port()));
        Config::set_option("lan-listen-port".into(), ipv6.port().to_string());
        Config::set_option(
            "lan-listen-addresses".into(),
            "192.0.2.93,127.0.0.1,::1".into(),
        );

        let server = new_server();
        let (stop, stop_rx) = watch::channel(false);
        let mut listeners = bind_listeners(&server, &stop_rx).await.unwrap();
        listeners.report_status();
        assert!(LanServer::is_running());
        assert_eq!(discovery_listener_config().unwrap().addresses, [ipv4.ip()]);
        assert!(LanServer::runtime_status()
            .last_error
            .contains("192.0.2.93"));
        assert!(LanServer::runtime_status().last_error.contains("[::1]"));
        tokio::net::TcpStream::connect(ipv4).await.unwrap();

        let receiver = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let discovery = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let configured_port = if ipv4.port() == 21_118 { 21_119 } else { 21_118 };
        Config::set_option("lan-listen-port".into(), configured_port.to_string());
        Config::set_option("lan-listen-addresses".into(), "::1".into());
        let info: serde_json::Value = serde_json::from_str(
            &crate::lan_ui::lan_server_info_with_runtime(LanServer::runtime_status()),
        )
        .unwrap();
        assert_eq!(info["port"], ipv4.port());
        let ping = hbb_common::rendezvous_proto::PeerDiscovery {
            cmd: "ping".into(),
            ..Default::default()
        };
        crate::lan::reply_to_discovery(&discovery, ping, receiver.local_addr().unwrap())
            .unwrap();
        let mut packet = [0; 2_048];
        let (len, _) = receiver.recv_from(&mut packet).unwrap();
        use hbb_common::protobuf::Message as _;
        let response = hbb_common::rendezvous_proto::RendezvousMessage::parse_from_bytes(
            &packet[..len],
        )
        .unwrap();
        let discovery = response.peer_discovery();
        let metadata: serde_json::Value = serde_json::from_str(&discovery.misc).unwrap();
        assert_eq!(metadata["port"], ipv4.port());

        drop(occupied);
        listeners.retry_pending(&server, &stop_rx);
        listeners.report_status();
        let active = discovery_listener_config().unwrap();
        assert_eq!(active.port, ipv4.port());
        assert_eq!(active.addresses, [ipv4.ip(), ipv6.ip()]);
        assert!(!LanServer::runtime_status().last_error.contains("[::1]"));
        tokio::net::TcpStream::connect(ipv4).await.unwrap();
        tokio::net::TcpStream::connect(ipv6).await.unwrap();

        stop.send(true).unwrap();
        for handle in listeners.tasks {
            handle.await.unwrap();
        }
    }

    #[cfg(not(target_os = "ios"))]
    #[tokio::test]
    async fn a_pending_lan_login_uses_the_current_source_policy() {
        const PROFILE: &str = "SUBNETDESK_TEST_PENDING_LAN_SOURCE";
        if std::env::var_os(PROFILE).is_none() {
            tokio::task::spawn_blocking(|| {
                let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "lan_server::tests::a_pending_lan_login_uses_the_current_source_policy",
                        "--nocapture",
                    ])
                    .env(PROFILE, "1")
                    .env("SUBNETDESK_DATA_DIR", &directory)
                    .output()
                    .unwrap();
                let _ = std::fs::remove_dir_all(directory);
                assert!(
                    output.status.success(),
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            })
            .await
            .unwrap();
            return;
        }

        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        hbb_common::sodiumoxide::init().unwrap();
        let password = uuid::Uuid::new_v4().to_string();
        Config::set_lan_credentials("acl-test", password.as_bytes()).unwrap();
        Config::set_option("lan-allowed-networks".to_owned(), "127.0.0.1/32".to_owned());
        assert_pending_login_denied(false, "lan-allowed-networks").await;

        #[cfg(not(target_os = "android"))]
        {
            Config::set_option("lan-allowed-networks".to_owned(), "127.0.0.1/32".to_owned());
            Config::set_option("web-allowed-networks".to_owned(), "127.0.0.1/32".to_owned());
            assert_pending_login_denied(true, "web-allowed-networks").await;
        }
    }

    #[cfg(not(target_os = "ios"))]
    async fn assert_pending_login_denied(web_client: bool, policy_key: &str) {
        use base::message_proto::Message;
        use hbb_common::protobuf::Message as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, source) = listener.accept().await.unwrap();
            crate::server::create_lan_connection(
                new_server(),
                Stream::from(socket, endpoint),
                source,
                web_client,
            )
            .await
            .unwrap();
        });
        let socket = tokio::net::TcpStream::connect(endpoint).await.unwrap();
        let source = socket.local_addr().unwrap();
        let mut stream = Stream::from(socket, source);
        crate::lan_protocol::client_handshake(&mut stream)
            .await
            .unwrap();
        Config::set_option(policy_key.to_owned(), "198.51.100.0/24".to_owned());
        let mut login = crate::client::LoginConfigHandler::default();
        login.initialize(endpoint.to_string(), Default::default(), None);
        let login = Arc::new(std::sync::RwLock::new(login));
        crate::client::send_lan_login(
            login,
            "acl-test".to_owned(),
            b"wrong test password".to_vec(),
            &mut stream,
        )
        .await;
        let message = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let response = stream.next().await.unwrap().unwrap();
                let mut message = Message::parse_from_bytes(&response).unwrap();
                if !message.has_test_delay() {
                    break message;
                }
                crate::client::handle_test_delay(message.take_test_delay(), &mut stream).await;
            }
        })
        .await
        .unwrap();
        assert!(message.has_login_response());
        let error = message.login_response().error();
        assert!(error.contains("Allowed source networks"), "{error}");
        assert!(error.contains(&source.ip().to_string()), "{error}");
        server.await.unwrap();
    }

    #[test]
    fn default_policy_has_expected_private_networks() {
        assert!(source_allowed_with("192.168.1.20".parse().unwrap(), ""));
        assert!(source_allowed_with(
            "::ffff:192.168.1.20".parse().unwrap(),
            ""
        ));
        assert!(source_allowed_with("::ffff:127.0.0.1".parse().unwrap(), ""));
        assert!(source_allowed_with("100.64.10.2".parse().unwrap(), ""));
        assert!(source_allowed_with("fd00::20".parse().unwrap(), ""));
        assert!(!source_allowed_with("8.8.8.8".parse().unwrap(), ""));
        assert!(!source_allowed_with("::ffff:8.8.8.8".parse().unwrap(), ""));
        assert!(source_allowed_with(
            "10.23.1.9".parse().unwrap(),
            "10.23.0.0/16"
        ));
        assert!(source_allowed_with(
            "::ffff:10.23.1.9".parse().unwrap(),
            "10.23.0.0/16"
        ));
        assert_eq!(
            normalize_source_addr("[::ffff:192.168.1.20]:21118".parse().unwrap()),
            "192.168.1.20:21118".parse().unwrap()
        );
    }

    #[test]
    fn normalizes_listener_configuration() {
        assert_eq!(
            normalize_listen_addresses(" 192.168.1.2, fd00::2 ").unwrap(),
            "192.168.1.2,fd00::2"
        );
        assert_eq!(
            normalize_allowed_networks(" 192.168.0.0/16, fd00::/8 ").unwrap(),
            "192.168.0.0/16,fd00::/8"
        );
        assert!(normalize_listen_addresses("host.lan").is_err());
        assert!(normalize_allowed_networks("192.168.1.1").is_err());
    }

    #[test]
    fn mapped_ipv4_and_native_ipv4_use_one_listener() {
        assert_eq!(
            normalize_listen_addresses("::ffff:192.168.1.2, fd00::2, 192.168.1.2, fd00::2")
                .unwrap(),
            "192.168.1.2,fd00::2"
        );
    }

    #[test]
    fn wildcards_only_cover_their_own_family() {
        assert_eq!(
            normalize_listen_addresses("192.168.1.2,fd00::2,::ffff:0.0.0.0").unwrap(),
            "fd00::2,0.0.0.0"
        );
        assert_eq!(
            normalize_listen_addresses("::1,127.0.0.1,::").unwrap(),
            "127.0.0.1,::"
        );
        assert_eq!(
            normalize_listen_addresses("127.0.0.1,::1,0.0.0.0,::").unwrap(),
            "0.0.0.0,::"
        );
    }

    #[cfg(not(target_os = "ios"))]
    #[test]
    fn wildcard_and_explicit_address_do_not_compete_for_the_same_port() {
        use std::net::{Ipv4Addr, Ipv6Addr, TcpStream};

        // Web binds without address reuse and can inherit the native address list.
        let addresses = parse_listen_addresses("0.0.0.0,127.0.0.1,::1").unwrap();
        let mut port = 0;
        let listeners: Vec<_> = addresses
            .into_iter()
            .map(|address| {
                let listener = bind_configured_listener(SocketAddr::new(address, port), false)
                    .unwrap_or_else(|err| panic!("Failed to bind {address}:{port}: {err}"));
                port = listener.local_addr().unwrap().port();
                listener
            })
            .collect();
        assert_eq!(listeners.len(), 2);
        let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
        let timeout = Duration::from_secs(1);
        let _ipv4_client = TcpStream::connect_timeout(&v4, timeout).unwrap();
        let _ipv6_client = TcpStream::connect_timeout(&v6, timeout).unwrap();
        assert!(listeners[0].accept().unwrap().1.is_ipv4());
        assert!(listeners[1].accept().unwrap().1.is_ipv6());
    }

    #[cfg(not(target_os = "ios"))]
    #[test]
    fn explicitly_configured_wildcards_use_separate_address_families() {
        use std::net::{Ipv4Addr, Ipv6Addr, TcpStream};

        for reuse in [true, false] {
            let ipv6 = bind_configured_listener((Ipv6Addr::UNSPECIFIED, 0).into(), reuse).unwrap();
            let port = ipv6.local_addr().unwrap().port();
            let ipv4_loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            let ipv6_loopback = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
            let timeout = Duration::from_secs(1);

            assert!(
                TcpStream::connect_timeout(&ipv4_loopback, timeout).is_err(),
                "IPv4 connected to an IPv6-only listener (reuse={reuse})"
            );
            let ipv4 =
                bind_configured_listener((Ipv4Addr::UNSPECIFIED, port).into(), reuse).unwrap();
            let _ipv4_client = TcpStream::connect_timeout(&ipv4_loopback, timeout).unwrap();
            let _ipv6_client = TcpStream::connect_timeout(&ipv6_loopback, timeout).unwrap();
            assert!(ipv4.accept().unwrap().1.is_ipv4());
            assert!(ipv6.accept().unwrap().1.is_ipv6());
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn source_only_edits_keep_the_listener_configuration() {
        const PHASE: &str = "SUBNETDESK_TEST_LAN_LISTENER_OPTIONS";
        if std::env::var_os(PHASE).is_none() {
            let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lan_server::tests::source_only_edits_keep_the_listener_configuration",
                    "--nocapture",
                ])
                .env("SUBNETDESK_DATA_DIR", &directory)
                .env(PHASE, "1")
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(directory);
            assert!(
                child.status.success(),
                "{}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        }

        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        assert!(crate::desktop_runtime::claim().unwrap());
        Config::set_lan_credentials("listener-test", b"isolated-test-password").unwrap();
        Config::set_option("lan-listen-port".into(), "21118".into());
        Config::set_option("lan-listen-addresses".into(), "::ffff:127.0.0.1".into());
        Config::set_option("web-access-enabled".into(), "N".into());
        Config::set_option("web-listen-port".into(), "18123".into());
        Config::set_option("lan-allowed-networks".into(), "192.0.2.0/24".into());
        let listener = discovery_listener_config().unwrap();
        RUNTIME_STATUS.lock().unwrap().listeners = Some(listener);
        let signature = listener_signature();
        let generation = RESTART_GENERATION.load(Ordering::SeqCst);

        let result = crate::lan_ui::apply_lan_settings(
            "listener-test".into(),
            String::new(),
            "127.0.0.1, ::ffff:127.0.0.1".into(),
            "21118".into(),
            "198.51.100.0/24".into(),
            true,
            false,
            "18123".into(),
            String::new(),
            String::new(),
            None,
        );
        assert!(result.is_empty(), "{result}");
        assert!(source_allowed("198.51.100.34".parse().unwrap()));
        assert!(!source_allowed("192.0.2.34".parse().unwrap()));
        assert_eq!(RESTART_GENERATION.load(Ordering::SeqCst), generation);
        assert_eq!(listener_signature(), signature);

        {
            let _restart = crate::ipc::CheckIfRestart::new();
            Config::set_option("lan-allowed-networks".into(), "203.0.113.0/24".into());
        }
        assert_eq!(RESTART_GENERATION.load(Ordering::SeqCst), generation);
        assert_eq!(listener_signature(), signature);
        assert!(source_allowed("203.0.113.34".parse().unwrap()));

        {
            let _restart = crate::ipc::CheckIfRestart::new();
            Config::set_option("lan-listen-port".into(), "21119".into());
        }
        assert_ne!(RESTART_GENERATION.load(Ordering::SeqCst), generation);
        assert_ne!(listener_signature(), signature);

        Config::set_option("web-access-enabled".into(), "Y".into());
        let web_signature = listener_signature();
        Config::set_option("lan-allowed-networks".into(), "198.51.100.0/24".into());
        assert!(crate::web_gateway::web_source_allowed(
            "198.51.100.34".parse().unwrap()
        ));
        assert!(!crate::web_gateway::web_source_allowed(
            "203.0.113.34".parse().unwrap()
        ));
        assert_eq!(listener_signature(), web_signature);
        Config::set_option("lan-allowed-networks".into(), "invalid network".into());
        assert_ne!(listener_signature(), web_signature);
        Config::set_option("lan-allowed-networks".into(), "198.51.100.0/24".into());
        assert_eq!(listener_signature(), web_signature);

        #[cfg(feature = "flutter")]
        assert_lan_and_web_settings_share_one_save();
    }

    #[cfg(all(feature = "flutter", any(target_os = "linux", target_os = "macos")))]
    fn assert_lan_and_web_settings_share_one_save() {
        use base::config::keys::OPTION_ENABLE_FILE_TRANSFER;

        Config::set_option(OPTION_ENABLE_FILE_TRANSFER.to_owned(), "N".to_owned());
        let previous = Config::get_options();
        let generation = RESTART_GENERATION.load(Ordering::SeqCst);
        let credential_revision = Config::get_credential_revision();
        let apply = |lan: &str, web: &str, password: &str| {
            crate::flutter_ffi::main_apply_lan_settings(
                "listener-test".to_owned(),
                password.to_owned(),
                "127.0.0.1".to_owned(),
                "21119".to_owned(),
                lan.to_owned(),
                true,
                true,
                "18123".to_owned(),
                String::new(),
                String::new(),
                serde_json::json!({
                    "listen_addresses": "127.0.0.1",
                    "allowed_networks": web,
                    "allowed_hosts": "desktop.test",
                    "permission_profile": "view-only",
                })
                .to_string(),
            )
        };
        for (lan, web) in [
            ("not a CIDR", "192.0.2.0/24"),
            ("203.0.113.0/24", "not a CIDR"),
        ] {
            let error = apply(lan, web, "would-replace-the-password");
            assert!(error.contains("Invalid allowed network"), "{error}");
            assert_eq!(Config::get_options(), previous);
            assert_eq!(Config::get_credential_revision(), credential_revision);
            assert_eq!(RESTART_GENERATION.load(Ordering::SeqCst), generation);
        }

        let result = apply("203.0.113.29/24", "192.0.2.0/24", "");
        assert!(result.is_empty(), "{result}");
        assert_eq!(Config::get_option_from_file(OPTION_ENABLE_FILE_TRANSFER), "N");
        assert_eq!(
            Config::get_option_from_file("lan-allowed-networks"),
            "203.0.113.0/24"
        );
        assert_eq!(
            Config::get_option_from_file("web-allowed-networks"),
            "192.0.2.0/24"
        );
        assert_eq!(
            Config::get_option_from_file("web-permission-profile"),
            "view-only"
        );
        assert!(source_allowed("203.0.113.20".parse().unwrap()));
        assert!(!source_allowed("192.0.2.20".parse().unwrap()));
        assert!(crate::web_gateway::web_source_allowed("192.0.2.20".parse().unwrap()));
    }

    #[test]
    fn explicit_overlay_network_matches_the_remote_source_and_replaces_defaults() {
        let configured = normalize_allowed_networks("198.51.100.164/24").unwrap();
        assert!(source_allowed_with("198.51.100.200".parse().unwrap(), &configured));
        assert!(source_allowed_with("::ffff:198.51.100.200".parse().unwrap(), &configured));
        assert!(!source_allowed_with("203.0.113.200".parse().unwrap(), &configured));
        assert!(!source_allowed_with("192.168.1.20".parse().unwrap(), &configured));
    }

    #[test]
    fn mapped_ipv4_networks_match_both_socket_address_forms() {
        let configured = "::ffff:198.51.100.0/120,fd10:1::/64";
        assert_eq!(
            normalize_allowed_networks(configured).unwrap(),
            "198.51.100.0/24,fd10:1::/64"
        );
        for source in ["198.51.100.42", "::ffff:198.51.100.42", "fd10:1::42"] {
            assert!(source_allowed_with(source.parse().unwrap(), configured));
        }
        assert!(!source_allowed_with("198.51.101.42".parse().unwrap(), configured));
        assert!(!source_allowed_with("198.51.100.42".parse().unwrap(), "::/0"));
    }
}
