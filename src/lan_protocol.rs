use base::message_proto::{
    lan_connection_refused::Reason, message, LanClientHello, LanConnectionRefused, LanServerHello,
    Message, PublicKey,
};
use bytes::Bytes;
use hbb_common::{
    anyhow::{anyhow, bail},
    config::{Config, CONNECT_TIMEOUT, READ_TIMEOUT},
    lan::{NONCE_LEN, PROTOCOL_VERSION},
    protobuf::Message as _,
    sodiumoxide::{
        crypto::{box_, sign},
        randombytes,
    },
    tcp, timeout,
    tokio::net::TcpStream,
    ResultType, Stream,
};
use std::{
    fmt,
    net::{IpAddr, SocketAddr},
};

const TRANSCRIPT_PREFIX: &[u8] = b"rustdesk-lan-handshake-v1\0";
const REFUSAL_TIMEOUT_MS: u64 = 1_000;
const MAX_REFUSED_HELLO_SIZE: usize = 256;

pub struct LanPeerIdentity {
    pub device_public_key: Vec<u8>,
    pub fingerprint: String,
}

#[derive(Debug)]
pub(super) struct SourceNetworkRejected(pub(super) Option<IpAddr>);

impl fmt::Display for SourceNetworkRejected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("The host rejected the source IP")?;
        if let Some(source_ip) = self.0 {
            write!(formatter, " {source_ip}")?;
        }
        formatter.write_str(
            ". Check Allowed source networks on the controlled device and include the source \
             address as seen by that device.",
        )
    }
}

impl std::error::Error for SourceNetworkRejected {}

fn require_protocol_version(remote: u32, role: &str) -> ResultType<()> {
    if remote != PROTOCOL_VERSION {
        bail!(
            "LAN protocol version mismatch: {role} {}, peer {}",
            PROTOCOL_VERSION,
            remote
        );
    }
    Ok(())
}

fn transcript(
    client_nonce: &[u8],
    server_nonce: &[u8],
    ephemeral_public_key: &[u8],
) -> ResultType<Vec<u8>> {
    if client_nonce.len() != NONCE_LEN || server_nonce.len() != NONCE_LEN {
        bail!("Handshake failed: invalid nonce length");
    }
    if ephemeral_public_key.len() != box_::PUBLICKEYBYTES {
        bail!("Handshake failed: invalid ephemeral public key length");
    }
    let mut out =
        Vec::with_capacity(TRANSCRIPT_PREFIX.len() + 4 + NONCE_LEN * 2 + box_::PUBLICKEYBYTES);
    out.extend_from_slice(TRANSCRIPT_PREFIX);
    out.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
    out.extend_from_slice(client_nonce);
    out.extend_from_slice(server_nonce);
    out.extend_from_slice(ephemeral_public_key);
    Ok(out)
}

pub fn fingerprint(device_public_key: &[u8]) -> String {
    hbb_common::lan::device_fingerprint(device_public_key)
}

pub async fn client_handshake(stream: &mut Stream) -> ResultType<LanPeerIdentity> {
    let client_nonce = randombytes::randombytes(NONCE_LEN);
    let mut hello = Message::new();
    hello.set_lan_client_hello(LanClientHello {
        protocol_version: PROTOCOL_VERSION,
        client_nonce: Bytes::from(client_nonce.clone()),
        client_capabilities: 0,
        ..Default::default()
    });
    timeout(CONNECT_TIMEOUT, stream.send(&hello)).await??;

    let bytes = timeout(READ_TIMEOUT, stream.next()).await?.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "Handshake failed: server closed the connection",
        )
    })??;
    let message = Message::parse_from_bytes(&bytes)
        .map_err(|_| anyhow!("Handshake failed: invalid server hello"))?;
    let server_hello = match message.union {
        Some(message::Union::LanServerHello(value)) => value,
        Some(message::Union::LanConnectionRefused(value))
            if value.reason.enum_value() == Ok(Reason::SOURCE_NETWORK) =>
        {
            return Err(SourceNetworkRejected(value.source_ip.parse().ok()).into());
        }
        _ => bail!("Handshake failed: LAN protocol required"),
    };
    require_protocol_version(server_hello.protocol_version, "client")?;
    if server_hello.device_public_key.len() != sign::PUBLICKEYBYTES {
        bail!("Handshake failed: invalid device public key length");
    }
    let mut device_pk = [0u8; sign::PUBLICKEYBYTES];
    device_pk.copy_from_slice(&server_hello.device_public_key);
    let device_pk = sign::PublicKey(device_pk);
    let expected = transcript(
        &client_nonce,
        &server_hello.server_nonce,
        &server_hello.ephemeral_public_key,
    )?;
    let signed = sign::verify(&server_hello.signature, &device_pk)
        .map_err(|_| anyhow!("Handshake failed: device signature mismatch"))?;
    if signed != expected {
        bail!("Handshake failed: signed transcript mismatch");
    }

    let mut ephemeral_pk = [0u8; box_::PUBLICKEYBYTES];
    ephemeral_pk.copy_from_slice(&server_hello.ephemeral_public_key);
    let (asymmetric_value, symmetric_value, key) = crate::create_symmetric_key_msg(ephemeral_pk);
    let mut key_message = Message::new();
    key_message.set_public_key(PublicKey {
        asymmetric_value,
        symmetric_value,
        ..Default::default()
    });
    timeout(CONNECT_TIMEOUT, stream.send(&key_message)).await??;
    stream.set_key(key);

    let device_public_key = server_hello.device_public_key.to_vec();
    Ok(LanPeerIdentity {
        fingerprint: fingerprint(&device_public_key),
        device_public_key,
    })
}

pub async fn server_handshake(stream: &mut Stream) -> ResultType<()> {
    let (secret_key, public_key) = Config::get_key_pair();
    if secret_key.len() != sign::SECRETKEYBYTES || public_key.len() != sign::PUBLICKEYBYTES {
        bail!("Handshake failed: invalid device identity key");
    }
    let mut secret = [0u8; sign::SECRETKEYBYTES];
    secret.copy_from_slice(&secret_key);
    let mut public = [0u8; sign::PUBLICKEYBYTES];
    public.copy_from_slice(&public_key);
    server_handshake_with_identity(stream, &sign::SecretKey(secret), &sign::PublicKey(public)).await
}

async fn read_client_hello(stream: &mut Stream) -> ResultType<LanClientHello> {
    let bytes = timeout(READ_TIMEOUT, stream.next())
        .await?
        .ok_or_else(|| anyhow!("Handshake failed: client closed the connection"))??;
    let message = Message::parse_from_bytes(&bytes)
        .map_err(|_| anyhow!("Handshake failed: invalid client hello"))?;
    let client_hello = match message.union {
        Some(message::Union::LanClientHello(value)) => value,
        _ => bail!("Handshake failed: LAN protocol required"),
    };
    require_protocol_version(client_hello.protocol_version, "server")?;
    if client_hello.client_nonce.len() != NONCE_LEN {
        bail!("Handshake failed: invalid client nonce length");
    }
    Ok(client_hello)
}

pub(super) async fn refuse_source_network(
    socket: TcpStream,
    local_addr: SocketAddr,
    source_ip: IpAddr,
) {
    let mut framed = tcp::FramedStream::from(socket, local_addr);
    framed
        .codec_mut()
        .set_max_packet_length(MAX_REFUSED_HELLO_SIZE);
    let mut stream = Stream::from_framed(framed);
    // Read the hello before closing so TCP can deliver the refusal without a reset.
    let _ = timeout(REFUSAL_TIMEOUT_MS, async {
        read_client_hello(&mut stream).await?;
        let mut refusal = Message::new();
        refusal.set_lan_connection_refused(LanConnectionRefused {
            reason: Reason::SOURCE_NETWORK.into(),
            source_ip: source_ip.to_string(),
            ..Default::default()
        });
        stream.send(&refusal).await
    })
    .await;
}

pub(super) async fn server_handshake_with_identity(
    stream: &mut Stream,
    device_secret_key: &sign::SecretKey,
    device_public_key: &sign::PublicKey,
) -> ResultType<()> {
    let client_hello = read_client_hello(stream).await?;

    let (ephemeral_public_key, ephemeral_secret_key) = box_::gen_keypair();
    let server_nonce = randombytes::randombytes(NONCE_LEN);
    let transcript = transcript(
        &client_hello.client_nonce,
        &server_nonce,
        &ephemeral_public_key.0,
    )?;
    let signature = sign::sign(&transcript, device_secret_key);

    let mut server_hello = Message::new();
    server_hello.set_lan_server_hello(LanServerHello {
        protocol_version: PROTOCOL_VERSION,
        server_nonce: Bytes::from(server_nonce),
        device_public_key: Bytes::from(device_public_key.0.to_vec()),
        ephemeral_public_key: Bytes::from(ephemeral_public_key.0.to_vec()),
        signature: Bytes::from(signature),
        ..Default::default()
    });
    timeout(CONNECT_TIMEOUT, stream.send(&server_hello)).await??;

    let bytes = timeout(READ_TIMEOUT, stream.next())
        .await?
        .ok_or_else(|| anyhow!("Handshake failed: client closed during key exchange"))??;
    let message = Message::parse_from_bytes(&bytes)
        .map_err(|_| anyhow!("Handshake failed: invalid client key message"))?;
    let client_key = match message.union {
        Some(message::Union::PublicKey(value)) => value,
        _ => bail!("Handshake failed: client key message required"),
    };
    let key = tcp::Encrypt::decode(
        &client_key.symmetric_value,
        &client_key.asymmetric_value,
        &ephemeral_secret_key,
    )?;
    stream.set_key(key);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{confirm_lan_device, Client, Data, Interface, LoginConfigHandler};
    use base::message_proto::{message, ChatMessage, Misc, PeerInfo, TestDelay, WindowsSession};
    use hbb_common::tokio::{
        self,
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    use std::sync::{Arc, Mutex, RwLock};

    #[derive(Clone, Default)]
    struct IdentityTestUi {
        id: String,
        login: Arc<RwLock<LoginConfigHandler>>,
        prompts: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl Interface for IdentityTestUi {
        fn send(&self, _: Data) {}
        fn msgbox(&self, kind: &str, _: &str, _: &str, _: &str) {
            self.prompts.lock().unwrap().push(kind.to_owned());
        }
        async fn handle_login_error(&self, _: &str) -> bool {
            false
        }
        fn handle_peer_info(&self, _: PeerInfo) {}
        fn set_multiple_windows_session(&self, _: Vec<WindowsSession>) {}
        async fn send_initial_lan_login(&self, _: &mut Stream) {}
        async fn handle_login_from_ui(
            &self,
            _: String,
            _: String,
            _: String,
            _: bool,
            _: &mut Stream,
        ) {
        }
        async fn handle_test_delay(&self, _: TestDelay, _: &mut Stream) {}
        fn get_lch(&self) -> Arc<RwLock<LoginConfigHandler>> {
            self.login.clone()
        }
        fn get_id(&self) -> String {
            self.id.clone()
        }
    }

    #[cfg(feature = "flutter")]
    #[tokio::test]
    async fn proxy_authentication_failure_stops_saved_device_address_fallback() {
        const PHASE: &str = "SUBNETDESK_TEST_PROXY_AUTH_FAILURE";
        if std::env::var_os(PHASE).is_none() {
            tokio::task::spawn_blocking(|| {
                let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
                let test = concat!(
                    "lan_protocol::tests::",
                    "proxy_authentication_failure_stops_saved_device_address_fallback"
                );
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", test, "--nocapture"])
                    .env(PHASE, "1")
                    .env("SUBNETDESK_DATA_DIR", &dir)
                    .output()
                    .unwrap();
                std::fs::remove_dir_all(dir).unwrap();
                assert!(
                    output.status.success(),
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            })
            .await
            .unwrap();
            return;
        }

        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        hbb_common::sodiumoxide::init().unwrap();
        let (public, _) = sign::gen_keypair();
        let device = fingerprint(&public.0);
        let endpoint = "192.0.2.100:21118";
        use hbb_common::config::{DiscoveryPeer, LanPeers, RecentLanEndpoint};
        crate::lan_devices::remember_connection(
            &device,
            RecentLanEndpoint {
                endpoint: endpoint.to_owned(),
                fingerprint: device.clone(),
                last_connected_at: hbb_common::get_time(),
                ..Default::default()
            },
        )
        .unwrap();
        LanPeers::store(&[DiscoveryPeer {
            endpoint: "192.0.2.101:21118".to_owned(),
            fingerprint: device.clone(),
            ..Default::default()
        }]);
        let routes = crate::lan::connection_candidates(&device);
        assert_eq!(routes.addresses, [endpoint, "192.0.2.101:21118"]);

        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        crate::lan_proxy::ProxySettings::save(
            &proxy.local_addr().unwrap().to_string(),
            "lan",
            "bad",
        )
        .unwrap();
        let proxy_task = tokio::spawn(async move {
            let (mut socket, _) = proxy.accept().await.unwrap();
            let mut greeting = [0; 4];
            socket.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 2, 0, 2]);
            socket.write_all(&[5, 2]).await.unwrap();
            let mut credentials = [0; 9];
            socket.read_exact(&mut credentials).await.unwrap();
            assert_eq!(&credentials, b"\x01\x03lan\x03bad");
            socket.write_all(&[1, 1]).await.unwrap();

            if let Ok(Ok((mut retry, _))) = timeout(500, proxy.accept()).await {
                retry.read_exact(&mut greeting).await.unwrap();
                retry.write_all(&[5, 255]).await.unwrap();
                return 2;
            }
            1
        });
        let interface = IdentityTestUi {
            id: device.clone(),
            ..Default::default()
        };
        let error = Client::start(&device, Default::default(), interface)
            .await
            .err()
            .unwrap();
        assert_eq!(proxy_task.await.unwrap(), 1);
        assert!(
            matches!(
                error.downcast_ref::<tokio_socks::Error>(),
                Some(tokio_socks::Error::PasswordAuthFailure(1))
            ),
            "{error:#}"
        );
        assert!(error
            .to_string()
            .contains("SOCKS5 proxy authentication failed"));
    }

    #[tokio::test]
    async fn saved_device_tries_its_next_address_when_direct_handshake_stalls() {
        const PROFILE: &str = "SUBNETDESK_TEST_STALLED_DIRECT_LAN_HANDSHAKE";
        if std::env::var_os(PROFILE).is_none() {
            tokio::task::spawn_blocking(|| {
                let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "lan_protocol::tests::saved_device_tries_its_next_address_when_direct_handshake_stalls",
                    ])
                    .env(PROFILE, "1")
                    .env("SUBNETDESK_DATA_DIR", &dir)
                    .output()
                    .unwrap();
                std::fs::remove_dir_all(dir).unwrap();
                assert!(
                    output.status.success(),
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            })
            .await
            .unwrap();
            return;
        }

        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        hbb_common::sodiumoxide::init().unwrap();
        let (public, secret) = sign::gen_keypair();
        let device = fingerprint(&public.0);
        let stale = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let replacement = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stale_address = stale.local_addr().unwrap().to_string();
        let replacement_address = replacement.local_addr().unwrap().to_string();
        let live_address = live.local_addr().unwrap().to_string();

        use hbb_common::config::{DiscoveryPeer, LanPeers, RecentLanEndpoint};
        crate::lan_devices::remember_connection(
            &device,
            RecentLanEndpoint {
                endpoint: stale_address.clone(),
                fingerprint: device.clone(),
                last_connected_at: hbb_common::get_time(),
                ..Default::default()
            },
        )
        .unwrap();
        LanPeers::store(&[replacement_address.clone(), live_address.clone()].map(|endpoint| {
            DiscoveryPeer {
                endpoint,
                fingerprint: device.clone(),
                ..Default::default()
            }
        }));
        let routes = crate::lan::connection_candidates(&device);
        assert_eq!(
            routes.addresses,
            [stale_address, replacement_address, live_address.clone()]
        );

        let stalled = tokio::spawn(async move {
            let (mut socket, _) = stale.accept().await.unwrap();
            let mut hello = Vec::new();
            socket.read_to_end(&mut hello).await.unwrap();
            assert!(!hello.is_empty());
        });
        let reassigned = tokio::spawn(async move {
            let (socket, address) = replacement.accept().await.unwrap();
            let mut stream = Stream::from(socket, address);
            let (public, secret) = sign::gen_keypair();
            server_handshake_with_identity(&mut stream, &secret, &public)
                .await
                .unwrap();
            assert!(stream.next().await.is_none());
        });
        let peer = tokio::spawn(async move {
            let (socket, address) = live.accept().await.unwrap();
            let mut stream = Stream::from(socket, address);
            server_handshake_with_identity(&mut stream, &secret, &public)
                .await
                .unwrap();
        });
        let interface = IdentityTestUi {
            id: device.clone(),
            ..Default::default()
        };
        let (stream, key, connected, _, previous) =
            timeout(3_000, Client::start(&device, Default::default(), interface))
                .await
                .expect("The reachable address had to wait for the stalled handshake")
                .unwrap();
        assert_eq!(connected, live_address);
        assert_eq!(fingerprint(&key), device);
        assert!(stream.is_secured());
        assert!(previous.is_none());
        stalled.await.unwrap();
        reassigned.await.unwrap();
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn reused_manual_address_can_offer_verification_without_retargeting_a_saved_device() {
        const PROFILE: &str = "SUBNETDESK_TEST_REUSED_LAN_ADDRESS";
        if std::env::var_os(PROFILE).is_none() {
            tokio::task::spawn_blocking(|| {
                let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
                let test = concat!(
                    "lan_protocol::tests::",
                    "reused_manual_address_can_offer_verification_without_retargeting_a_saved_device"
                );
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", test, "--nocapture"])
                    .env(PROFILE, "1")
                    .env("SUBNETDESK_DATA_DIR", &dir)
                    .output()
                    .unwrap();
                std::fs::remove_dir_all(dir).unwrap();
                assert!(
                    output.status.success(),
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            })
            .await
            .unwrap();
            return;
        }
        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        let _ = hbb_common::sodiumoxide::init();
        let (replacement_key, replacement_secret) = sign::gen_keypair();
        let replacement = fingerprint(&replacement_key.0);
        let (old_key, _) = sign::gen_keypair();
        let original = fingerprint(&old_key.0);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            loop {
                let (socket, address) = listener.accept().await.unwrap();
                let mut stream = Stream::from(socket, address);
                server_handshake_with_identity(&mut stream, &replacement_secret, &replacement_key)
                    .await
                    .unwrap();
            }
        });

        let record = |fingerprint: &str, last_connected_at| hbb_common::config::RecentLanEndpoint {
            endpoint: endpoint.clone(),
            fingerprint: fingerprint.to_owned(),
            last_connected_at,
            ..Default::default()
        };
        // An upgraded profile can still have favorites and aliases stored by address.
        hbb_common::config::LocalConfig::set_fav(vec![endpoint.clone()]);
        crate::ui_interface::set_peer_alias(endpoint.clone(), "Original workstation".to_owned())
            .unwrap();
        crate::lan_devices::remember_connection(&endpoint, record(&original, 1)).unwrap();
        Config::trust_lan_fingerprint(&endpoint, &original).unwrap();
        let saved = IdentityTestUi {
            id: original.clone(),
            ..Default::default()
        };
        let direct = IdentityTestUi {
            id: endpoint.clone(),
            ..Default::default()
        };
        let (_, key, connected, _, previous) =
            Client::start(&endpoint, Default::default(), direct.clone())
                .await
                .unwrap();
        assert_eq!(fingerprint(&key), replacement);
        assert_eq!(previous.as_deref(), Some(original.as_str()));
        let (choice, mut choices) = tokio::sync::mpsc::unbounded_channel();
        assert!(choice.send(Data::RejectLanDevice).is_ok());
        assert!(
            !confirm_lan_device(&direct, &mut choices, &connected, &key, previous.clone()).await
        );
        assert_eq!(
            Config::get_trusted_lan_fingerprint(&connected).as_deref(),
            Some(original.as_str())
        );
        let favorites = crate::lan_devices::favorites().unwrap();
        assert!(favorites == [endpoint.clone()] || favorites == [original.clone()]);

        let err = Client::start(&original, Default::default(), saved)
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("device identity changed"));

        // Even if the endpoint pin was removed while connecting, a different key
        // remembered at this address still requires a choice.
        Config::forget_lan_fingerprint(&endpoint).unwrap();
        Config::trust_lan_fingerprint("replacement.local:21118", &replacement).unwrap();
        // The completed background scan may already have migrated the favorite.
        // Block the transaction itself, including when no rewrite is needed.
        let blocked_registry = Config::path("lan-devices.json").with_extension("lock");
        std::fs::remove_file(&blocked_registry).unwrap();
        std::fs::create_dir(&blocked_registry).unwrap();
        assert!(choice.send(Data::TrustLanDevice).is_ok());
        assert!(
            !confirm_lan_device(&direct, &mut choices, &connected, &key, previous.clone()).await
        );
        assert!(Config::get_trusted_lan_fingerprint(&connected).is_none());
        std::fs::remove_dir(blocked_registry).unwrap();

        assert!(choice.send(Data::TrustLanDevice).is_ok());
        assert!(confirm_lan_device(&direct, &mut choices, &connected, &key, previous).await);
        assert_eq!(
            direct.prompts.lock().unwrap().as_slice(),
            ["lan-device-key-changed"; 3]
        );
        assert_eq!(
            Config::get_trusted_lan_fingerprint(&connected).as_deref(),
            Some(replacement.as_str())
        );
        assert_eq!(
            crate::lan_devices::favorites().unwrap(),
            vec![original.clone()]
        );
        // The rename dialog may have opened before the favorite acquired a
        // fingerprint. A network address change must not redirect its name.
        crate::ui_interface::set_peer_alias(endpoint.clone(), "Renamed workstation".to_owned())
            .unwrap();
        assert_eq!(
            crate::ui_interface::get_peer_option(original.clone(), "alias".to_owned()),
            "Renamed workstation"
        );
        assert_eq!(
            crate::ui_interface::get_peer_option(endpoint.clone(), "alias".to_owned()),
            "Renamed workstation"
        );
        crate::ui_interface::set_peer_alias(endpoint.clone(), String::new()).unwrap();
        assert_eq!(crate::ui_interface::get_saved_lan_peers(true)[0]["alias"], "");
        crate::ui_interface::set_peer_alias(endpoint.clone(), "Renamed workstation".to_owned())
            .unwrap();

        crate::lan_devices::remember_connection(&endpoint, record(&replacement, 2)).unwrap();
        assert!(crate::lan_devices::set_favorite(replacement.clone(), true).unwrap());
        assert!(crate::ui_interface::set_peer_alias(
            endpoint.clone(),
            "Ambiguous rename".to_owned(),
        )
        .is_err());
        let favorites = crate::ui_interface::get_saved_lan_peers(true);
        assert_eq!(favorites.len(), 2);
        assert_eq!(favorites[0]["id"], original.as_str());
        assert_eq!(favorites[0]["alias"], "Renamed workstation");
        assert_eq!(favorites[1]["id"], replacement.as_str());
        assert_eq!(favorites[1]["alias"], "");
        assert_eq!(
            crate::lan_devices::favorites().unwrap(),
            vec![original, replacement]
        );
        assert_eq!(crate::lan_devices::recent().unwrap().len(), 2);
        server.abort();
    }

    #[test]
    fn transcript_binds_every_handshake_value() {
        let (pk, _) = box_::gen_keypair();
        let first = transcript(&[1; NONCE_LEN], &[2; NONCE_LEN], &pk.0).unwrap();
        let second = transcript(&[3; NONCE_LEN], &[2; NONCE_LEN], &pk.0).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn rejects_malformed_transcript_inputs() {
        assert!(transcript(&[], &[2; NONCE_LEN], &[0; box_::PUBLICKEYBYTES]).is_err());
        assert!(transcript(&[1; NONCE_LEN], &[2; NONCE_LEN], &[]).is_err());
    }

    #[test]
    fn signature_rejects_tampered_handshake() {
        let (ephemeral, _) = box_::gen_keypair();
        let (device_pk, device_sk) = sign::gen_keypair();
        let original = transcript(&[1; NONCE_LEN], &[2; NONCE_LEN], &ephemeral.0).unwrap();
        let signed = sign::sign(&original, &device_sk);
        let mut tampered = original.clone();
        tampered[TRANSCRIPT_PREFIX.len() + 4] ^= 1;
        assert_eq!(sign::verify(&signed, &device_pk).unwrap(), original);
        assert_ne!(sign::verify(&signed, &device_pk).unwrap(), tampered);
    }

    #[test]
    fn replayed_server_hello_is_bound_to_client_nonce() {
        let (ephemeral, _) = box_::gen_keypair();
        let first = transcript(&[7; NONCE_LEN], &[9; NONCE_LEN], &ephemeral.0).unwrap();
        let replay_target = transcript(&[8; NONCE_LEN], &[9; NONCE_LEN], &ephemeral.0).unwrap();
        assert_ne!(first, replay_target);
    }

    #[test]
    fn protocol_downgrade_is_rejected() {
        assert!(require_protocol_version(PROTOCOL_VERSION, "client").is_ok());
        assert!(require_protocol_version(PROTOCOL_VERSION.saturating_sub(1), "client").is_err());
        assert!(require_protocol_version(PROTOCOL_VERSION + 1, "server").is_err());
    }

    #[tokio::test]
    async fn refused_source_reports_network_policy_before_key_exchange() {
        let _ = hbb_common::sodiumoxide::init();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, source) = listener.accept().await.unwrap();
            refuse_source_network(socket, endpoint, source.ip()).await;
        });

        let socket = TcpStream::connect(endpoint).await.unwrap();
        let local_addr = socket.local_addr().unwrap();
        let mut stream = Stream::from(socket, local_addr);
        let error = client_handshake(&mut stream).await.err().unwrap();
        assert!(error.is::<SourceNetworkRejected>());
        assert!(error.to_string().contains("Allowed source networks"));
        assert!(error.to_string().contains(&local_addr.ip().to_string()));
        assert!(!stream.is_secured());
        server.await.unwrap();
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn source_refusal_without_a_valid_ip_keeps_the_generic_message() {
        let _ = hbb_common::sodiumoxide::init();
        for source_ip in ["", "not an IP address"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = Stream::from(socket, endpoint);
                read_client_hello(&mut stream).await.unwrap();
                let mut refusal = Message::new();
                refusal.set_lan_connection_refused(LanConnectionRefused {
                    reason: Reason::SOURCE_NETWORK.into(),
                    source_ip: source_ip.to_owned(),
                    ..Default::default()
                });
                stream.send(&refusal).await.unwrap();
            });
            let socket = TcpStream::connect(endpoint).await.unwrap();
            let local_addr = socket.local_addr().unwrap();
            let error = client_handshake(&mut Stream::from(socket, local_addr))
                .await
                .err()
                .unwrap();
            assert!(matches!(
                error.downcast_ref(),
                Some(SourceNetworkRejected(None))
            ));
            assert!(error
                .to_string()
                .starts_with("The host rejected the source IP."));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn loopback_handshake_encrypts_application_payload() {
        let _ = hbb_common::sodiumoxide::init();
        let (device_public_key, device_secret_key) = sign::gen_keypair();
        let server_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_listener.local_addr().unwrap();
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let captured_client_bytes = Arc::new(Mutex::new(Vec::new()));

        let expected_public_key = device_public_key.0.to_vec();
        let server_task = tokio::spawn(async move {
            let (socket, _) = server_listener.accept().await.unwrap();
            let local_addr = socket.local_addr().unwrap();
            let mut stream = Stream::from(socket, local_addr);
            server_handshake_with_identity(&mut stream, &device_secret_key, &device_public_key)
                .await
                .unwrap();
            assert!(stream.is_secured());
            let bytes = stream.next().await.unwrap().unwrap();
            let message = Message::parse_from_bytes(&bytes).unwrap();
            let Some(message::Union::Misc(misc)) = message.union else {
                panic!("expected encrypted misc message");
            };
            let Some(base::message_proto::misc::Union::ChatMessage(chat)) = misc.union else {
                panic!("expected encrypted chat message");
            };
            chat.text
        });

        let capture = captured_client_bytes.clone();
        let proxy_task = tokio::spawn(async move {
            let (client, _) = proxy_listener.accept().await.unwrap();
            let upstream = TcpStream::connect(server_addr).await.unwrap();
            let (mut client_read, mut client_write) = client.into_split();
            let (mut server_read, mut server_write) = upstream.into_split();
            let to_server = async move {
                let mut buffer = [0u8; 4096];
                loop {
                    let read = client_read.read(&mut buffer).await?;
                    if read == 0 {
                        break;
                    }
                    {
                        capture.lock().unwrap().extend_from_slice(&buffer[..read]);
                    }
                    server_write.write_all(&buffer[..read]).await?;
                }
                server_write.shutdown().await
            };
            let to_client = async move {
                tokio::io::copy(&mut server_read, &mut client_write).await?;
                client_write.shutdown().await
            };
            tokio::try_join!(to_server, to_client)
        });

        let socket = TcpStream::connect(proxy_addr).await.unwrap();
        let local_addr = socket.local_addr().unwrap();
        let mut stream = Stream::from(socket, local_addr);
        let identity = client_handshake(&mut stream).await.unwrap();
        assert!(stream.is_secured());
        assert_eq!(identity.device_public_key, expected_public_key);

        let marker = "lan-only-secret-payload-7f79f9";
        let mut misc = Misc::new();
        misc.set_chat_message(ChatMessage {
            text: marker.to_owned(),
            ..Default::default()
        });
        let mut message = Message::new();
        message.set_misc(misc);
        stream.send(&message).await.unwrap();
        drop(stream);

        assert_eq!(server_task.await.unwrap(), marker);
        proxy_task.await.unwrap().unwrap();
        let captured = captured_client_bytes.lock().unwrap();
        assert!(!captured
            .windows(marker.len())
            .any(|window| window == marker.as_bytes()));
    }
}
