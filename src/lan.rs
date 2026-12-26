#[cfg(not(target_os = "ios"))]
use hbb_common::whoami;
#[cfg(not(target_os = "ios"))]
use std::net::ToSocketAddrs;
use hbb_common::{
    allow_err,
    anyhow::bail,
    config::Config,
    config::{self},
    log,
    protobuf::Message as _,
    rendezvous_proto::*,
    tokio::{
        self,
        sync::{
            mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
            watch,
        },
    },
    ResultType,
};

use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    sync::Mutex,
    time::{Duration, Instant},
};

mod discovery_cache;
pub(crate) use discovery_cache::{load as load_discovered_peers, update as update_discovery_cache};

pub(crate) const DEFAULT_PORT: u16 = 22_118;
const LAN_DISCOVERY_PORT: u16 = 22_119;

// The shared parser also serves older clients. Only supply our port for bare addresses.
pub(crate) fn parse_endpoint(input: &str) -> ResultType<hbb_common::lan::Endpoint> {
    use hbb_common::lan::Endpoint;
    let parsed = Endpoint::parse(input)?;
    if input == parsed.host() || input.ends_with(']') {
        let host = if parsed.host().contains(':') {
            format!("[{}]", parsed.host())
        } else {
            parsed.host().to_owned()
        };
        return Endpoint::parse(&format!("{host}:{DEFAULT_PORT}"));
    }
    Ok(parsed)
}

#[test]
fn subnetdesk_default_port_preserves_explicit_ports() {
    for input in ["host.local", "192.0.2.3", "fd00::1", "[fd00::1]"] {
        assert_eq!(parse_endpoint(input).unwrap().port(), 22118);
    }
    for input in ["host.local:21118", "[fd00::1]:21118", "192.0.2.3:21118"] {
        assert_eq!(parse_endpoint(input).unwrap().authority(), input);
    }
    assert!(parse_endpoint("host:").is_err());
    assert!(parse_endpoint("bad name").is_err());
}

pub(crate) const LAN_DEVICE_NAME_OPTION: &str = "lan-device-name";

type DiscoveryOutcome = Option<std::result::Result<(), String>>;

struct DiscoveryScan {
    active: Mutex<Option<watch::Receiver<DiscoveryOutcome>>>,
}

static DISCOVERY_SCAN: DiscoveryScan = DiscoveryScan {
    active: Mutex::new(None),
};

struct DiscoveryGuard<'a> {
    scan: &'a DiscoveryScan,
    completion: watch::Sender<DiscoveryOutcome>,
}

impl Drop for DiscoveryGuard<'_> {
    fn drop(&mut self) {
        *self.scan.active.lock().unwrap() = None;
    }
}

impl DiscoveryScan {
    fn start_or_join(&self) -> Result<DiscoveryGuard<'_>, watch::Receiver<DiscoveryOutcome>> {
        let mut active = self.active.lock().unwrap();
        if let Some(receiver) = active.as_ref() {
            return Err(receiver.clone());
        }
        let (completion, receiver) = watch::channel(None);
        *active = Some(receiver);
        Ok(DiscoveryGuard {
            scan: self,
            completion,
        })
    }

    async fn run(&self, discover: impl Future<Output = ResultType<()>>) -> ResultType<()> {
        loop {
            match self.start_or_join() {
                Ok(guard) => {
                    let result = discover.await;
                    let outcome = result
                        .as_ref()
                        .map(|_| ())
                        .map_err(|err| format!("{err:#}"));
                    guard.completion.send_replace(Some(outcome));
                    return result;
                }
                Err(mut receiver) => {
                    // A reconnect needs the cache committed by the current scan. If
                    // that caller cancelled its scan, take over or join its replacement.
                    let outcome = receiver
                        .wait_for(Option::is_some)
                        .await
                        .ok()
                        .and_then(|outcome| outcome.as_ref().cloned());
                    if let Some(outcome) = outcome {
                        return outcome.map_err(hbb_common::anyhow::Error::msg);
                    }
                }
            }
        }
    }
}

type Message = RendezvousMessage;

pub(crate) fn connectable_local_address(address: IpAddr) -> bool {
    if address.is_loopback() || address.is_unspecified() || address.is_multicast() {
        return false;
    }
    match address {
        IpAddr::V4(_) => true,
        IpAddr::V6(address) => (address.segments()[0] & 0xffc0) != 0xfe80,
    }
}

#[cfg(not(target_os = "ios"))]
pub(crate) fn local_connectable_addresses() -> Vec<IpAddr> {
    let mut addresses = default_net::get_interfaces()
        .into_iter()
        .flat_map(|interface| {
            interface
                .ipv4
                .into_iter()
                .map(|network| IpAddr::V4(network.addr))
                .chain(
                    interface
                        .ipv6
                        .into_iter()
                        .map(|network| IpAddr::V6(network.addr)),
                )
        })
        .filter(|address| connectable_local_address(*address))
        .collect::<BTreeSet<_>>();
    if let Some(address) = get_ipaddr_by_peer((Ipv4Addr::new(192, 0, 2, 1), 9)) {
        if connectable_local_address(address) {
            addresses.insert(address);
        }
    }
    addresses.into_iter().collect()
}

#[cfg(target_os = "ios")]
pub(crate) fn local_connectable_addresses() -> Vec<IpAddr> {
    Vec::new()
}

pub(crate) fn local_lan_listener_addresses() -> Vec<IpAddr> {
    crate::lan_server::configured_listen_addresses()
        .map(|listeners| local_addresses_covered_by(&listeners))
        .unwrap_or_default()
}

pub(crate) fn local_addresses_covered_by(listeners: &[IpAddr]) -> Vec<IpAddr> {
    local_connectable_addresses()
        .into_iter()
        .filter(|address| crate::lan_server::listener_covers_address(listeners, *address))
        .collect()
}

fn directed_broadcast(address: Ipv4Addr, netmask: Ipv4Addr) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(address) | !u32::from(netmask))
}

pub(crate) fn sanitize_lan_device_name(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|character| !character.is_control())
        .take(64)
        .collect()
}

fn select_device_display_name(custom_name: &str, system_hostname: &str) -> String {
    let custom_name = sanitize_lan_device_name(custom_name);
    if !custom_name.is_empty() {
        return custom_name;
    }
    let system_hostname = sanitize_lan_device_name(system_hostname);
    if system_hostname.is_empty() {
        "SubnetDesk".to_owned()
    } else {
        system_hostname
    }
}

pub(crate) fn device_display_name() -> String {
    select_device_display_name(
        &Config::get_option(LAN_DEVICE_NAME_OPTION),
        &crate::hostname(),
    )
}

#[cfg(not(target_os = "ios"))]
pub(super) fn start_listening() -> ResultType<()> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    std::thread::spawn(|| {
        if let Err(err) = crate::lan_mdns::start_publisher() {
            log::warn!("mDNS publisher stopped: {err}");
        }
    });

    let addr = SocketAddr::from(([0, 0, 0, 0], get_broadcast_port()));
    let socket = std::net::UdpSocket::bind(addr)?;
    socket.set_read_timeout(Some(std::time::Duration::from_millis(1000)))?;
    log::info!("lan discovery listener started");
    loop {
        let mut buf = [0; 2048];
        if let Ok((len, addr)) = socket.recv_from(&mut buf) {
            if let Ok(msg_in) = Message::parse_from_bytes(&buf[0..len]) {
                if let Some(rendezvous_message::Union::PeerDiscovery(ping)) = msg_in.union {
                    if let Err(err) = reply_to_discovery(&socket, ping, addr) {
                        log::debug!("Could not answer LAN discovery from {addr}: {err:#}");
                    }
                }
            }
        }
    }
}

#[cfg(not(target_os = "ios"))]
pub(crate) fn reply_to_discovery(
    socket: &UdpSocket,
    ping: PeerDiscovery,
    addr: SocketAddr,
) -> ResultType<()> {
    if ping.cmd != "ping"
        || Config::get_option("lan-discovery-enabled") == "N"
        || !crate::lan_server::LanServer::is_discoverable()
        || !crate::lan_server::source_allowed(addr.ip())
    {
        return Ok(());
    }
    let fingerprint = crate::lan_protocol::fingerprint(&Config::get_key_pair().1);
    if ping.id == fingerprint {
        return Ok(());
    }
    let listener = crate::lan_server::discovery_listener_config()?;
    let Some((reply_ip, alternate)) = discovery_reply_route(addr, &listener.addresses)? else {
        return Ok(());
    };
    let mut msg_out = Message::new();
    msg_out.set_peer_discovery(PeerDiscovery {
        cmd: "pong".to_owned(),
        mac: get_mac(&reply_ip),
        id: fingerprint.clone(),
        hostname: device_display_name(),
        platform: whoami::platform().to_string(),
        misc: serde_json::json!({
            "protocol_version": hbb_common::lan::PROTOCOL_VERSION,
            "port": listener.port,
            "fingerprint": fingerprint,
            "device_type": crate::device_type::local(),
        })
        .to_string(),
        ..Default::default()
    });
    let reply = msg_out.write_to_bytes()?;
    if let Some(alternate) = alternate {
        alternate.send(&reply)?;
    } else {
        socket.send_to(&reply, addr)?;
    }
    Ok(())
}

#[cfg(not(target_os = "ios"))]
fn discovery_reply_route(
    addr: SocketAddr,
    listeners: &[IpAddr],
) -> std::io::Result<Option<(IpAddr, Option<UdpSocket>)>> {
    let primary = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    primary.connect(addr)?;
    let primary_ip = primary.local_addr()?.ip();
    if crate::lan_server::listener_covers_address(listeners, primary_ip) {
        return Ok(Some((primary_ip, None)));
    }

    // The controller uses the reply's source IP as the address of the TCP service.
    // If routing chose an unlisted address, reply from a listening address on its subnet.
    let IpAddr::V4(source) = addr.ip() else {
        return Ok(None);
    };
    for network in default_net::get_interfaces()
        .into_iter()
        .flat_map(|interface| interface.ipv4)
    {
        let same_subnet = (u32::from(source) & u32::from(network.netmask))
            == (u32::from(network.addr) & u32::from(network.netmask));
        if same_subnet && listeners.contains(&IpAddr::V4(network.addr)) {
            match UdpSocket::bind((network.addr, 0)).and_then(|reply| {
                reply.connect(addr)?;
                Ok(reply)
            }) {
                Ok(reply) => return Ok(Some((IpAddr::V4(network.addr), Some(reply)))),
                Err(err) => log::debug!(
                    "Could not bind LAN discovery reply from {} to {addr}: {err}",
                    network.addr
                ),
            }
        }
    }
    Ok(None)
}

pub(crate) async fn discover_async() -> ResultType<()> {
    DISCOVERY_SCAN.run(scan_discovery()).await
}

async fn scan_discovery() -> ResultType<()> {
    let started_at = hbb_common::get_time();
    let (tx, rx) = unbounded_channel::<_>();
    let mut worker_started = false;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let local_fingerprint = crate::ui_interface::get_lan_server_runtime_status()
        .host_info
        .and_then(|info| serde_json::from_str::<serde_json::Value>(&info).ok())
        .and_then(|info| info["fingerprint"].as_str().map(str::to_owned))
        .unwrap_or_else(|| crate::lan_protocol::fingerprint(&Config::get_key_pair().1));
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let local_fingerprint = crate::lan_protocol::fingerprint(&Config::get_key_pair().1);
    match send_query(&local_fingerprint) {
        Ok(sockets) if !sockets.is_empty() => {
            spawn_wait_responses(sockets, tx.clone(), &local_fingerprint);
            worker_started = true;
        }
        Ok(_) => log::warn!("No UDP LAN discovery interfaces are available"),
        Err(err) => log::warn!("UDP LAN discovery unavailable: {err}"),
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    match crate::lan_mdns::spawn_browse(tx.clone(), local_fingerprint) {
        Ok(()) => worker_started = true,
        Err(err) => log::warn!("mDNS discovery unavailable: {err}"),
    }
    drop(tx);
    if !worker_started {
        tokio::task::spawn_blocking(move || {
            update_discovery_cache(|mut cached| {
                for peer in &mut cached {
                    if peer.last_checked < started_at {
                        peer.last_checked = 0;
                    }
                }
                cached
            })
        })
        .await??;
        publish_discovery();
        bail!("No LAN discovery transport is available");
    }
    handle_received_peers(rx, started_at).await?;

    log::info!("discover ping done");
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
pub async fn discover() -> ResultType<()> {
    discover_async().await
}

pub(crate) struct ConnectionCandidates {
    pub fingerprint: Option<String>,
    pub addresses: Vec<String>,
    pub allow_discovery: bool,
}

pub(crate) async fn connection_candidates_async(
    endpoint: String,
) -> ResultType<ConnectionCandidates> {
    Ok(tokio::task::spawn_blocking(move || connection_candidates(&endpoint)).await?)
}

pub(crate) fn connection_candidates(endpoint: &str) -> ConnectionCandidates {
    let peers = load_discovered_peers();
    let (saved, recent) = crate::lan_devices::connection_records(endpoint, &peers);
    let (fingerprint, addresses, allow_discovery) = if crate::lan_devices::valid_fingerprint(endpoint)
    {
        let fingerprint = endpoint.to_ascii_lowercase();
        match saved {
            Some(saved) if saved.automatic => {
                let (_, addresses) = connection_candidates_with_identity(
                    &saved.endpoint,
                    &recent,
                    &peers,
                    Some(&fingerprint),
                );
                (Some(fingerprint), addresses, true)
            }
            Some(saved) => (Some(fingerprint), vec![saved.endpoint], false),
            None => (Some(fingerprint), Vec::new(), false),
        }
    } else {
        let (fingerprint, addresses) = connection_candidates_from(endpoint, &recent, &peers);
        (fingerprint, addresses, true)
    };
    ConnectionCandidates {
        fingerprint,
        addresses,
        allow_discovery,
    }
}

fn connection_candidates_from(
    endpoint: &str,
    recent: &[config::RecentLanEndpoint],
    peers: &[config::DiscoveryPeer],
) -> (Option<String>, Vec<String>) {
    connection_candidates_with_identity(endpoint, recent, peers, None)
}

fn connection_candidates_with_identity(
    endpoint: &str,
    recent: &[config::RecentLanEndpoint],
    peers: &[config::DiscoveryPeer],
    expected: Option<&str>,
) -> (Option<String>, Vec<String>) {
    let Ok(requested) = crate::lan::parse_endpoint(endpoint) else {
        return (None, vec![endpoint.to_owned()]);
    };
    let valid_fingerprint = crate::lan_devices::valid_fingerprint;
    let fingerprint = expected
        .filter(|value| valid_fingerprint(value))
        .map(str::to_ascii_lowercase)
        .or_else(|| {
            recent
                .iter()
                .find(|peer| {
                    peer.endpoint == requested.authority()
                        && valid_fingerprint(&peer.fingerprint)
                })
                .map(|peer| peer.fingerprint.to_ascii_lowercase())
        })
        .or_else(|| discovered_fingerprint(&requested, peers));

    let mut candidates = Vec::new();
    push_unique(&mut candidates, requested.authority().to_owned());
    if let Some(fingerprint) = fingerprint.as_ref() {
        for recent in recent
            .iter()
            .filter(|recent| recent.fingerprint.eq_ignore_ascii_case(fingerprint))
        {
            push_unique(&mut candidates, recent.endpoint.clone());
        }
        for peer in peers
            .iter()
            .filter(|peer| peer.fingerprint.eq_ignore_ascii_case(fingerprint))
        {
            push_unique(&mut candidates, peer.endpoint.clone());
            let port = crate::lan::parse_endpoint(&peer.endpoint)
                .map(|endpoint| endpoint.port())
                .unwrap_or(crate::lan::DEFAULT_PORT);
            let mut addresses = peer.ip_mac.keys().collect::<Vec<_>>();
            addresses.sort();
            for address in addresses {
                if let Ok(address) = address.parse::<IpAddr>() {
                    let endpoint = match address {
                        IpAddr::V4(address) => format!("{address}:{port}"),
                        IpAddr::V6(address) => format!("[{address}]:{port}"),
                    };
                    push_unique(&mut candidates, endpoint);
                }
            }
        }
    }
    (fingerprint, candidates)
}

fn discovered_fingerprint(
    endpoint: &hbb_common::lan::Endpoint,
    peers: &[config::DiscoveryPeer],
) -> Option<String> {
    let exact = |peer: &config::DiscoveryPeer| peer.endpoint == endpoint.authority();
    let has_exact = peers.iter().any(exact);
    let mut matches = peers.iter().filter(|peer| {
        crate::lan_devices::valid_fingerprint(&peer.fingerprint)
            && if has_exact {
                exact(peer)
            } else {
                discovery_advertises_alternate_address(peer, endpoint)
            }
    });
    let fingerprint = &matches.next()?.fingerprint;
    // Ambiguous discovery entries should not choose an identity for a manual connection.
    matches
        .all(|peer| peer.fingerprint.eq_ignore_ascii_case(fingerprint))
        .then(|| fingerprint.to_ascii_lowercase())
}

pub(crate) fn discovery_advertises_alternate_address(
    peer: &config::DiscoveryPeer,
    endpoint: &hbb_common::lan::Endpoint,
) -> bool {
    peer.ip_mac.contains_key(endpoint.host())
        && crate::lan::parse_endpoint(&peer.endpoint)
            .is_ok_and(|advertised| advertised.port() == endpoint.port())
}

fn push_unique(values: &mut Vec<String>, value: String) {
    if !value.is_empty() && !values.contains(&value) {
        values.push(value);
    }
}

pub fn send_wol(id: String) {
    let interfaces = default_net::get_interfaces();
    for peer in &load_discovered_peers() {
        if peer.id == id || peer.fingerprint.eq_ignore_ascii_case(&id) {
            for (_, mac) in peer.ip_mac.iter() {
                if let Ok(mac_addr) = mac.parse() {
                    for interface in &interfaces {
                        for ipv4 in &interface.ipv4 {
                            // remove below mask check to avoid unexpected bug
                            // if (u32::from(ipv4.addr) & u32::from(ipv4.netmask)) == (u32::from(peer_ip) & u32::from(ipv4.netmask))
                            log::info!("Send wol to {mac_addr} of {}", ipv4.addr);
                            allow_err!(wol::send_wol(mac_addr, None, Some(IpAddr::V4(ipv4.addr))));
                        }
                    }
                }
            }
            break;
        }
    }
}

#[inline]
fn get_broadcast_port() -> u16 {
    LAN_DISCOVERY_PORT
}

#[cfg(not(target_os = "ios"))]
fn get_mac(ip: &IpAddr) -> String {
    get_mac_by_ip(ip).unwrap_or_default()
}

#[cfg(not(target_os = "ios"))]
fn get_mac_by_ip(ip: &IpAddr) -> ResultType<String> {
    for interface in default_net::get_interfaces() {
        match ip {
            IpAddr::V4(local_ipv4) => {
                if interface.ipv4.iter().any(|x| x.addr == *local_ipv4) {
                    if let Some(mac_addr) = interface.mac_addr {
                        return Ok(mac_addr.address());
                    }
                }
            }
            IpAddr::V6(local_ipv6) => {
                if interface.ipv6.iter().any(|x| x.addr == *local_ipv6) {
                    if let Some(mac_addr) = interface.mac_addr {
                        return Ok(mac_addr.address());
                    }
                }
            }
        }
    }
    bail!("No interface found for ip: {:?}", ip);
}

// Mainly from https://github.com/shellrow/default-net/blob/cf7ca24e7e6e8e566ed32346c9cfddab3f47e2d6/src/interface/shared.rs#L4
#[cfg(not(target_os = "ios"))]
fn get_ipaddr_by_peer<A: ToSocketAddrs>(peer: A) -> Option<IpAddr> {
    let socket = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(_) => return None,
    };

    match socket.connect(peer) {
        Ok(()) => (),
        Err(_) => return None,
    };

    match socket.local_addr() {
        Ok(addr) => return Some(addr.ip()),
        Err(_) => return None,
    };
}

fn create_broadcast_sockets() -> Vec<(UdpSocket, Ipv4Addr)> {
    let mut ipv4s = Vec::new();
    // TODO: maybe we should use a better way to get ipv4 addresses.
    // But currently, it's ok to use `[Ipv4Addr::UNSPECIFIED]` for discovery.
    // `default_net::get_interfaces()` causes undefined symbols error when `flutter build` on iOS simulator x86_64
    #[cfg(not(any(target_os = "ios")))]
    for interface in default_net::get_interfaces() {
        for ipv4 in &interface.ipv4 {
            if connectable_local_address(IpAddr::V4(ipv4.addr)) {
                ipv4s.push((ipv4.addr, directed_broadcast(ipv4.addr, ipv4.netmask)));
            }
        }
    }
    #[cfg(not(target_os = "ios"))]
    if let Some(IpAddr::V4(address)) = get_ipaddr_by_peer((Ipv4Addr::new(192, 0, 2, 1), 9)) {
        if connectable_local_address(IpAddr::V4(address))
            && !ipv4s.iter().any(|(candidate, _)| *candidate == address)
        {
            ipv4s.push((address, Ipv4Addr::BROADCAST));
        }
    }
    ipv4s.push((Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST)); // for robustness
    let mut sockets = Vec::new();
    for (v4_addr, broadcast) in ipv4s {
        // removing v4_addr.is_private() check, https://github.com/rustdesk/rustdesk/issues/4663
        if let Ok(s) = UdpSocket::bind(SocketAddr::from((v4_addr, 0))) {
            if s.set_broadcast(true).is_ok() {
                sockets.push((s, broadcast));
            }
        }
    }
    sockets
}

fn send_query(local_fingerprint: &str) -> ResultType<Vec<UdpSocket>> {
    let sockets = create_broadcast_sockets();
    if sockets.is_empty() {
        bail!("Found no bindable ipv4 addresses");
    }

    let mut msg_out = Message::new();
    let peer = PeerDiscovery {
        cmd: "ping".to_owned(),
        id: local_fingerprint.to_owned(),
        ..Default::default()
    };
    msg_out.set_peer_discovery(peer);
    let out = msg_out.write_to_bytes()?;
    let maddr = SocketAddr::from(([255, 255, 255, 255], get_broadcast_port()));
    for (socket, broadcast) in &sockets {
        let directed = SocketAddr::from((*broadcast, get_broadcast_port()));
        allow_err!(socket.send_to(&out, directed));
        if *broadcast != Ipv4Addr::BROADCAST {
            allow_err!(socket.send_to(&out, maddr));
        }
    }
    log::info!("discover ping sent");
    Ok(sockets.into_iter().map(|(socket, _)| socket).collect())
}

fn wait_response(
    socket: UdpSocket,
    timeout: Option<Duration>,
    tx: UnboundedSender<config::DiscoveryPeer>,
    local_fingerprint: &str,
) -> ResultType<()> {
    let start = Instant::now();
    socket.set_read_timeout(timeout)?;
    let mut buf = [0; 2048];
    while start.elapsed() < Duration::from_secs(3) {
        let Ok((len, addr)) = socket.recv_from(&mut buf) else {
            continue;
        };
        let Ok(message) = Message::parse_from_bytes(&buf[..len]) else {
            continue;
        };
        let Some(rendezvous_message::Union::PeerDiscovery(peer)) = message.union else {
            continue;
        };
        if peer.cmd != "pong" || peer.id.eq_ignore_ascii_case(local_fingerprint) {
            continue;
        }
        if !crate::lan_devices::valid_fingerprint(&peer.id) {
            log::warn!("Ignoring LAN discovery response from {addr} with invalid fingerprint");
            continue;
        }

        let misc = serde_json::from_str::<serde_json::Value>(&peer.misc).unwrap_or_default();
        let port = misc
            .get("port")
            .and_then(|value| value.as_u64())
            .and_then(|value| u16::try_from(value).ok())
            .filter(|value| *value > 0)
            .unwrap_or(crate::lan::DEFAULT_PORT);
        let endpoint = SocketAddr::new(addr.ip(), port).to_string();
        let device_type = misc.get("device_type").and_then(|value| value.as_str());
        // Multiple peers can use the same network adapter. Keep the MAC for
        // Wake-on-LAN, and use the fingerprint to filter our own announcement.
        let discovered = config::DiscoveryPeer {
            id: endpoint.clone(),
            endpoint,
            fingerprint: peer.id,
            ip_mac: HashMap::from([(addr.ip().to_string(), peer.mac)]),
            username: peer.username,
            hostname: peer.hostname,
            platform: peer.platform,
            device_type: crate::device_type::normalize(device_type.unwrap_or_default()).to_owned(),
            online: true,
            ..Default::default()
        };
        if tx.send(discovered).is_err() {
            break;
        }
    }
    Ok(())
}

fn spawn_wait_responses(
    sockets: Vec<UdpSocket>,
    tx: UnboundedSender<config::DiscoveryPeer>,
    local_fingerprint: &str,
) {
    for socket in sockets {
        let tx_clone = tx.clone();
        let local_fingerprint = local_fingerprint.to_owned();
        std::thread::spawn(move || {
            allow_err!(wait_response(
                socket,
                Some(Duration::from_millis(10)),
                tx_clone,
                &local_fingerprint,
            ));
        });
    }
}

async fn handle_received_peers(
    rx: UnboundedReceiver<config::DiscoveryPeer>,
    started_at: i64,
) -> ResultType<()> {
    let observed = collect_discovery_scan(rx).await;
    tokio::task::spawn_blocking(move || {
        update_discovery_cache(|cached| {
            merge_discovery_scan(cached, observed, started_at, hbb_common::get_time())
        })
    })
    .await??;
    publish_discovery();
    Ok(())
}

async fn collect_discovery_scan(
    mut rx: UnboundedReceiver<config::DiscoveryPeer>,
) -> Vec<config::DiscoveryPeer> {
    use hbb_common::lan::Endpoint;

    let mut observed: Vec<config::DiscoveryPeer> = Vec::new();
    while let Some(mut peer) = rx.recv().await {
        peer.mark_seen(hbb_common::get_time());
        if let Some(index) = observed.iter().position(|reply| reply.is_same_peer(&peer)) {
            let prior = observed.remove(index);
            if peer.device_type.is_empty() {
                peer.device_type = prior.device_type;
            }
            if let (Ok(current), Ok(earlier)) = (
                Endpoint::parse(&peer.endpoint),
                Endpoint::parse(&prior.endpoint),
            ) {
                // Alternate addresses in DiscoveryPeer share its service port.
                if current.port() == earlier.port() {
                    for (ip, mac) in prior.ip_mac {
                        let current_mac = peer.ip_mac.entry(ip).or_default();
                        if current_mac.is_empty() {
                            *current_mac = mac;
                        }
                    }
                }
            }
        }
        observed.insert(0, peer);
    }
    observed
}

fn merge_discovery_scan(
    mut cached: Vec<config::DiscoveryPeer>,
    mut observed: Vec<config::DiscoveryPeer>,
    started_at: i64,
    now: i64,
) -> Vec<config::DiscoveryPeer> {
    use hbb_common::lan::Endpoint;

    // A different process may have published fresher replies while this scan was running.
    observed.retain(|peer| {
        !cached.iter().any(|prior| {
            prior.is_same_peer(peer) && prior.last_seen >= peer.last_seen && prior.last_seen <= now
        })
    });
    for peer in &mut observed {
        let Some(prior) = cached
            .iter()
            .find(|entry| entry.fingerprint.eq_ignore_ascii_case(&peer.fingerprint))
        else {
            continue;
        };
        if peer.device_type.is_empty() {
            peer.device_type.clone_from(&prior.device_type);
        }
        if let (Ok(current), Ok(earlier)) = (
            Endpoint::parse(&peer.endpoint),
            Endpoint::parse(&prior.endpoint),
        ) {
            if current.port() == earlier.port() && peer.ip_mac.contains_key(earlier.host()) {
                // Keep the previous address if it was advertised in this scan.
                peer.endpoint.clone_from(&prior.endpoint);
                peer.id.clone_from(&peer.endpoint);
            }
        }
        for (ip, mac) in &mut peer.ip_mac {
            // mDNS does not provide a MAC address. Reuse one only for an IP that
            // this device still advertises, and prefer a fresh UDP result.
            if mac.is_empty() {
                if let Some(previous_mac) = prior.ip_mac.get(ip) {
                    mac.clone_from(previous_mac);
                }
            }
        }
    }

    cached.retain(|entry| !observed.iter().any(|peer| peer.is_same_peer(entry)));
    for peer in &mut cached {
        if peer.last_checked < started_at {
            peer.mark_missed(now);
        }
    }
    observed.append(&mut cached);
    observed
}

fn publish_discovery() {
    #[cfg(any(feature = "flutter", target_os = "android", target_os = "ios"))]
    {
        crate::flutter_ffi::main_load_lan_peers();
        crate::flutter_ffi::main_load_recent_peers();
        crate::flutter_ffi::main_load_fav_peers();
    }
}

pub(crate) fn find_discovered_peer<'a>(
    peers: &'a [config::DiscoveryPeer],
    fingerprint: &str,
    endpoint: &str,
) -> Option<&'a config::DiscoveryPeer> {
    peers.iter().find(|peer| {
        if !fingerprint.is_empty() {
            peer.fingerprint.eq_ignore_ascii_case(fingerprint)
        } else {
            peer.endpoint == endpoint || peer.id == endpoint
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn discovery_preserves_changes_committed_while_waiting_for_responses() {
        const CHILD: &str = "SUBNETDESK_TEST_DISCOVERY_CACHE_MERGE";
        if std::env::var_os(CHILD).is_none() {
            let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lan::tests::discovery_preserves_changes_committed_while_waiting_for_responses",
                ])
                .env("SUBNETDESK_DATA_DIR", &directory)
                .env(CHILD, "1")
                .output()
                .unwrap();
            std::fs::remove_dir_all(directory).unwrap();
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr),
            );
            return;
        }

        use std::{future::poll_fn, task::Poll};

        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        let first = discovery_sighting("192.0.2.20:21118", &"a".repeat(64), "");
        let removed = discovery_sighting("192.0.2.21:21118", &"b".repeat(64), "");
        let latest = discovery_sighting("192.0.2.22:21118", &"c".repeat(64), "");
        config::LanPeers::store(&[first.clone(), removed.clone()]);

        let (tx, rx) = unbounded_channel();
        let first_scan = handle_received_peers(rx, hbb_common::get_time());
        tokio::pin!(first_scan);
        poll_fn(|cx| {
            assert!(first_scan.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        crate::ui_interface::remove_discovered(removed.fingerprint.clone());
        let (other_tx, other_rx) = unbounded_channel();
        other_tx.send(latest.clone()).unwrap();
        drop(other_tx);
        handle_received_peers(other_rx, hbb_common::get_time())
            .await
            .unwrap();

        tx.send(first.clone()).unwrap();
        drop(tx);
        first_scan.await.unwrap();

        let peers = config::LanPeers::load().peers;
        assert!(find_discovered_peer(&peers, &first.fingerprint, "").is_some());
        assert!(find_discovered_peer(&peers, &removed.fingerprint, "").is_none());
        let latest = find_discovered_peer(&peers, &latest.fingerprint, "").unwrap();
        assert_eq!(latest.online_state(hbb_common::get_time()), Some(true));
    }

    #[test]
    fn a_delayed_scan_keeps_a_newer_address_and_online_status() {
        let fingerprint = "a".repeat(64);
        let mut older = discovery_sighting("192.0.2.20:21118", &fingerprint, "");
        older.mark_seen(120_000);
        let mut newer = discovery_sighting("192.0.2.21:21119", &fingerprint, "");
        newer.mark_seen(121_000);
        let peers = merge_discovery_scan(vec![newer], vec![older], 119_000, 122_000);
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].endpoint, "192.0.2.21:21119");
        assert_eq!(peers[0].last_checked, 121_000);
        assert_eq!(peers[0].online_state(122_000), Some(true));
    }

    #[tokio::test]
    async fn discovery_keeps_a_responding_address_across_interface_reply_order() {
        let primary = "192.0.2.20:21118";
        let secondary = "192.0.2.21:21118";
        let old_mac = "02:00:00:00:00:01";
        let new_mac = "02:00:00:00:00:02";
        let fingerprint = "a".repeat(64);
        let cached = discovery_sighting(primary, &fingerprint, old_mac);
        let replies = [
            discovery_sighting(primary, &fingerprint, new_mac),
            discovery_sighting(secondary, &fingerprint, ""),
        ];
        for replies in [replies.clone(), [replies[1].clone(), replies[0].clone()]] {
            let (tx, rx) = unbounded_channel();
            for reply in replies {
                tx.send(reply).unwrap();
            }
            drop(tx);
            let started_at = hbb_common::get_time();
            let observed = collect_discovery_scan(rx).await;
            let peers = merge_discovery_scan(
                vec![cached.clone()],
                observed,
                started_at,
                hbb_common::get_time(),
            );
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].endpoint, primary);
            assert_eq!(peers[0].ip_mac["192.0.2.20"], new_mac);
            assert!(peers[0].ip_mac.contains_key("192.0.2.21"));
        }
    }

    #[tokio::test]
    async fn a_moved_device_and_the_new_owner_of_its_old_address_stay_separate() {
        let old = "192.0.2.20:21118";
        let first = "a".repeat(64);
        let second = "b".repeat(64);
        let cached = discovery_sighting(old, &first, "02:00:00:00:00:01");
        for moved in ["192.0.2.21:21118", "192.0.2.21:21119"] {
            let (tx, rx) = unbounded_channel();
            tx.send(discovery_sighting(moved, &first, "")).unwrap();
            tx.send(discovery_sighting(old, &second, "")).unwrap();
            drop(tx);

            let started_at = hbb_common::get_time();
            let observed = collect_discovery_scan(rx).await;
            let peers = merge_discovery_scan(
                vec![cached.clone()],
                observed,
                started_at,
                hbb_common::get_time(),
            );
            assert_eq!(peers.len(), 2);
            let first_peer = find_discovered_peer(&peers, &first, "").unwrap();
            assert_eq!(first_peer.endpoint, moved);
            assert!(!first_peer.ip_mac.contains_key("192.0.2.20"));
            let second_peer = find_discovered_peer(&peers, &second, "").unwrap();
            assert_eq!(second_peer.endpoint, old);
        }
    }

    fn discovery_sighting(endpoint: &str, fingerprint: &str, mac: &str) -> config::DiscoveryPeer {
        let host = crate::lan::parse_endpoint(endpoint)
            .unwrap()
            .host()
            .to_owned();
        config::DiscoveryPeer {
            id: endpoint.to_owned(),
            endpoint: endpoint.to_owned(),
            fingerprint: fingerprint.to_owned(),
            ip_mac: HashMap::from([(host, mac.to_owned())]),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn reconnect_joins_in_progress_discovery_before_reading_candidates() {
        use hbb_common::futures::poll;

        let scan = DiscoveryScan {
            active: Mutex::new(None),
        };
        let old_endpoint = "192.0.2.20:21118";
        let new_endpoint = "192.0.2.21:21118";
        let fingerprint = "a".repeat(64);
        let peers = Mutex::new(Vec::new());
        let (finish, wait) = tokio::sync::oneshot::channel();
        let mut background = Box::pin(scan.run(async {
            wait.await?;
            peers.lock().unwrap().push(config::DiscoveryPeer {
                endpoint: new_endpoint.into(),
                fingerprint: fingerprint.clone(),
                ..Default::default()
            });
            Ok(())
        }));
        assert!(poll!(&mut background).is_pending());

        let mut reconnect = Box::pin(async {
            scan.run(async { panic!("a discovery is already running") })
                .await?;
            let (_, candidates) = connection_candidates_with_identity(
                old_endpoint,
                &[],
                &peers.lock().unwrap(),
                Some(&fingerprint),
            );
            Ok::<_, hbb_common::anyhow::Error>(candidates)
        });
        assert!(poll!(&mut reconnect).is_pending());
        finish.send(()).unwrap();
        background.await.unwrap();
        assert_eq!(reconnect.await.unwrap(), [old_endpoint, new_endpoint]);
    }

    #[cfg(feature = "flutter")]
    #[tokio::test]
    async fn reconnect_retries_the_same_endpoint_after_discovery() {
        const CHILD: &str = "SUBNETDESK_TEST_REDISCOVER_SAME_ENDPOINT";
        if std::env::var_os(CHILD).is_none() {
            let directory = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lan::tests::reconnect_retries_the_same_endpoint_after_discovery",
                ])
                .env("SUBNETDESK_DATA_DIR", &directory)
                .env(CHILD, "1")
                .output()
                .unwrap();
            std::fs::remove_dir_all(directory).unwrap();
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr),
            );
            return;
        }

        use hbb_common::{sodiumoxide::crypto::sign, tokio::net::TcpListener, Stream};

        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        hbb_common::sodiumoxide::init().unwrap();
        let (public, secret) = sign::gen_keypair();
        let fingerprint = crate::lan_protocol::fingerprint(&public.0);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        crate::lan_devices::remember_connection(
            &fingerprint,
            config::RecentLanEndpoint {
                endpoint: endpoint.clone(),
                fingerprint: fingerprint.clone(),
                last_connected_at: hbb_common::get_time(),
                ..Default::default()
            },
        )
        .unwrap();

        let discovery = DISCOVERY_SCAN.start_or_join().unwrap();
        let (closed, wait_closed) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, addr) = listener.accept().await.unwrap();
            let mut stream = Stream::from(socket, addr);
            assert!(stream.next().await.unwrap().is_ok());
            drop(stream);
            closed.send(()).unwrap();

            let (socket, addr) = listener.accept().await.unwrap();
            let mut stream = Stream::from(socket, addr);
            crate::lan_protocol::server_handshake_with_identity(&mut stream, &secret, &public)
                .await
                .unwrap();
        });
        let session =
            crate::ui_session_interface::Session::<crate::flutter::FlutterHandler>::default();
        session
            .lc
            .write()
            .unwrap()
            .initialize(fingerprint.clone(), Default::default(), None);
        let connect = crate::client::Client::start(&fingerprint, Default::default(), session);
        let refresh = async {
            wait_closed.await.unwrap();
            while discovery.completion.receiver_count() == 1 {
                tokio::task::yield_now().await;
            }
            let mut peer = discovery_sighting(&endpoint, &fingerprint, "");
            peer.mark_seen(hbb_common::get_time());
            update_discovery_cache(|_| vec![peer]).unwrap();
            discovery.completion.send_replace(Some(Ok(())));
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(connect, refresh)
        })
        .await
        .unwrap();
        let (stream, key, connected, _, _) = result.unwrap();
        assert_eq!(connected, endpoint);
        assert_eq!(crate::lan_protocol::fingerprint(&key), fingerprint);
        assert!(stream.is_secured());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn discovery_waiter_takes_over_after_cancellation() {
        use hbb_common::futures::poll;

        let scan = DiscoveryScan {
            active: Mutex::new(None),
        };
        let mut cancelled = Box::pin(scan.run(std::future::pending()));
        assert!(poll!(&mut cancelled).is_pending());
        let mut reconnect = Box::pin(scan.run(async { bail!("No discovery transport") }));
        assert!(poll!(&mut reconnect).is_pending());
        drop(cancelled);
        assert_eq!(
            reconnect.await.unwrap_err().to_string(),
            "No discovery transport"
        );
        assert!(scan.run(async { Ok(()) }).await.is_ok());
    }

    #[cfg(not(target_os = "ios"))]
    #[test]
    fn udp_discovery_distinguishes_fingerprints_on_the_same_adapter() {
        let receiver = local_connectable_addresses()
            .into_iter()
            .filter(|ip| !get_mac(ip).is_empty())
            .find_map(|ip| UdpSocket::bind((ip, 0)).ok())
            .unwrap_or_else(|| UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        let address = receiver.local_addr().unwrap();
        let mac = get_mac(&address.ip());
        let sender = UdpSocket::bind((address.ip(), 0)).unwrap();
        let local_fingerprint = "c".repeat(64);
        let first = "a".repeat(64);
        let second = "b".repeat(64);
        for (fingerprint, mac, port) in [
            (&first, mac.as_str(), 21118),
            (&second, mac.as_str(), 21119),
            (&local_fingerprint, "", 21120),
        ] {
            let mut message = Message::new();
            message.set_peer_discovery(PeerDiscovery {
                cmd: "pong".to_owned(),
                id: fingerprint.to_owned(),
                mac: mac.to_owned(),
                hostname: "Shared host name".to_owned(),
                misc: serde_json::json!({"port": port}).to_string(),
                ..Default::default()
            });
            sender
                .send_to(&message.write_to_bytes().unwrap(), address)
                .unwrap();
        }
        let (tx, mut rx) = unbounded_channel();
        wait_response(receiver, Some(Duration::from_millis(10)), tx, &local_fingerprint).unwrap();
        let mut peers = BTreeSet::new();
        while let Ok(peer) = rx.try_recv() {
            assert_eq!(peer.ip_mac.get(&address.ip().to_string()), Some(&mac));
            peers.insert((peer.fingerprint, peer.endpoint));
        }
        assert_eq!(
            peers,
            BTreeSet::from([
                (first, SocketAddr::new(address.ip(), 21118).to_string()),
                (second, SocketAddr::new(address.ip(), 21119).to_string()),
            ])
        );
    }

    #[test]
    fn discovery_presence_follows_identity_not_reassigned_address() {
        let peers = vec![config::DiscoveryPeer {
            id: "192.168.1.22:21118".to_owned(),
            endpoint: "192.168.1.22:21118".to_owned(),
            fingerprint: "a".repeat(64),
            ..Default::default()
        }];
        assert!(find_discovered_peer(&peers, &"A".repeat(64), "old.lan:21118").is_some());
        assert!(find_discovered_peer(&peers, &"b".repeat(64), &peers[0].endpoint).is_none());
        assert!(find_discovered_peer(&peers, "", &peers[0].endpoint).is_some());
        assert!(find_discovered_peer(&peers, "", "vpn.lan:21118").is_none());
    }

    #[test]
    fn custom_device_name_is_trimmed_filtered_and_bounded() {
        assert_eq!(sanitize_lan_device_name("  Meeting Room  "), "Meeting Room");
        assert_eq!(sanitize_lan_device_name("会议\n室"), "会议室");
        assert_eq!(sanitize_lan_device_name(&"a".repeat(80)).len(), 64);
    }

    #[test]
    fn custom_device_name_overrides_hostname_and_empty_value_restores_it() {
        assert_eq!(
            select_device_display_name("Studio Mac", "host.local"),
            "Studio Mac"
        );
        assert_eq!(select_device_display_name("", "host.local"), "host.local");
        assert_eq!(select_device_display_name("", "\n"), "SubnetDesk");
    }

    #[test]
    fn connection_candidates_keep_vpn_endpoint_and_add_discovered_addresses() {
        let fingerprint = "a".repeat(64);
        let recent = config::RecentLanEndpoint {
            endpoint: "10.8.0.15:21118".to_owned(),
            fingerprint: fingerprint.clone(),
            ..Default::default()
        };
        let peers = vec![config::DiscoveryPeer {
            endpoint: "192.168.1.99:21118".to_owned(),
            fingerprint: fingerprint.clone(),
            ip_mac: HashMap::from([
                ("192.168.1.99".to_owned(), String::new()),
                ("10.8.0.15".to_owned(), String::new()),
            ]),
            ..Default::default()
        }];

        let (resolved_fingerprint, candidates) =
            connection_candidates_from(&recent.endpoint, &[recent.clone()], &peers);

        assert_eq!(resolved_fingerprint, Some(fingerprint));
        assert_eq!(candidates[0], "10.8.0.15:21118");
        assert!(candidates.contains(&"192.168.1.99:21118".to_owned()));
        assert_eq!(
            candidates
                .iter()
                .filter(|endpoint| endpoint.as_str() == "10.8.0.15:21118")
                .count(),
            1
        );
    }

    #[test]
    fn connection_candidates_can_identify_device_from_discovery_cache() {
        let fingerprint = "b".repeat(64);
        let peers = vec![config::DiscoveryPeer {
            endpoint: "192.168.1.20:21118".to_owned(),
            fingerprint: fingerprint.clone(),
            ip_mac: HashMap::from([("10.9.0.20".to_owned(), String::new())]),
            ..Default::default()
        }];

        let (resolved_fingerprint, candidates) =
            connection_candidates_from("10.9.0.20:21118", &[], &peers);

        assert_eq!(resolved_fingerprint, Some(fingerprint));
        assert_eq!(candidates[0], "10.9.0.20:21118");
        assert!(candidates.contains(&"192.168.1.20:21118".to_owned()));
    }

    #[test]
    fn connection_candidates_keep_devices_on_one_ip_separate_by_port() {
        let peers = [
            config::DiscoveryPeer {
                endpoint: "192.168.1.20:21118".to_owned(),
                fingerprint: "a".repeat(64),
                ip_mac: HashMap::from([("192.168.1.20".to_owned(), String::new())]),
                ..Default::default()
            },
            config::DiscoveryPeer {
                endpoint: "192.168.1.20:21119".to_owned(),
                fingerprint: "b".repeat(64),
                ip_mac: HashMap::from([("192.168.1.20".to_owned(), String::new())]),
                ..Default::default()
            },
        ];

        for peer in &peers {
            assert_eq!(
                connection_candidates_from(&peer.endpoint, &[], &peers),
                (Some(peer.fingerprint.clone()), vec![peer.endpoint.clone()])
            );
        }
        let unknown = "192.168.1.20:21120";
        assert_eq!(
            connection_candidates_from(unknown, &[], &peers),
            (None, vec![unknown.to_owned()])
        );
    }

    #[test]
    fn connection_candidates_use_exact_discovery_before_an_ip_alias() {
        let endpoint = "10.9.0.20:21118";
        let mut peers = [
            config::DiscoveryPeer {
                endpoint: "192.168.1.20:21118".to_owned(),
                fingerprint: "a".repeat(64),
                ip_mac: HashMap::from([("10.9.0.20".to_owned(), String::new())]),
                ..Default::default()
            },
            config::DiscoveryPeer {
                endpoint: endpoint.to_owned(),
                fingerprint: "b".repeat(64),
                ..Default::default()
            },
        ];
        assert_eq!(
            connection_candidates_from(endpoint, &[], &peers),
            (Some("b".repeat(64)), vec![endpoint.to_owned()])
        );

        peers[1].endpoint = "192.168.1.21:21118".to_owned();
        peers[1]
            .ip_mac
            .insert("10.9.0.20".to_owned(), String::new());
        assert_eq!(
            connection_candidates_from(endpoint, &[], &peers),
            (None, vec![endpoint.to_owned()])
        );
    }

    #[test]
    fn calculates_interface_directed_broadcast() {
        assert_eq!(
            directed_broadcast(
                "192.168.42.19".parse().unwrap(),
                "255.255.255.0".parse().unwrap()
            ),
            "192.168.42.255".parse::<Ipv4Addr>().unwrap()
        );
        assert_eq!(
            directed_broadcast("10.12.3.4".parse().unwrap(), "255.255.0.0".parse().unwrap()),
            "10.12.255.255".parse::<Ipv4Addr>().unwrap()
        );
    }

    #[test]
    fn excludes_unscoped_or_unusable_local_addresses() {
        assert!(connectable_local_address("192.168.1.20".parse().unwrap()));
        assert!(connectable_local_address("fd00::20".parse().unwrap()));
        assert!(!connectable_local_address("0.0.0.0".parse().unwrap()));
        assert!(!connectable_local_address("127.0.0.1".parse().unwrap()));
        assert!(!connectable_local_address("fe80::20".parse().unwrap()));
        assert!(!connectable_local_address("ff02::fb".parse().unwrap()));
    }
}
