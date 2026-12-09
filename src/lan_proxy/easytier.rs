use std::{
    io::Write,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

use hbb_common::{
    anyhow::{anyhow, bail, Context},
    password_security::symmetric_crypt,
    rand,
    sodiumoxide::crypto::auth,
    tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        process::{Child, Command},
        sync::OnceCell,
        time,
    },
    ResultType,
};
use serde::{Deserialize, Serialize};
use url::Url;
use zeroize::Zeroizing;

static RUNNING: Mutex<Vec<Weak<Process>>> = Mutex::new(Vec::new());
static PROCESS_SECRET_KEY: OnceLock<auth::Key> = OnceLock::new();
const STARTUP_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Settings {
    executable: PathBuf,
    peer: String,
    network: String,
    ipv4: Option<Ipv4Addr>,
    encrypted_secret: String,
}

impl Settings {
    pub(super) fn new(
        executable: String,
        peer: String,
        network: String,
        ipv4: String,
        secret: &str,
        previous: Option<Self>,
    ) -> ResultType<Self> {
        let executable = PathBuf::from(executable.trim());
        if !executable.is_absolute() || !executable.is_file() {
            bail!("Select the EasyTier core executable");
        }
        let peer = Url::parse(peer.trim())
            .context("Enter an EasyTier peer such as tcp://192.168.1.10:11010")?;
        if !matches!(peer.scheme(), "tcp" | "udp" | "ws" | "wss")
            || !peer.has_host()
            || peer.port_or_known_default().is_none()
            || peer.port() == Some(0)
            || !peer.username().is_empty()
            || peer.password().is_some()
            || peer.fragment().is_some()
        {
            bail!("Enter an EasyTier peer with a TCP, UDP, WS or WSS address and port");
        }
        let network = network.trim();
        if network.is_empty() || network.starts_with('-') || network.chars().any(char::is_control) {
            bail!("Enter the EasyTier network name");
        }
        let ipv4 = match ipv4.trim() {
            "" => None,
            address => Some(
                address
                    .parse()
                    .context("Enter a valid EasyTier IPv4 address")?,
            ),
        };
        let encrypted_secret = if secret.is_empty() {
            previous
                .filter(|old| old.network == network && old.peer == peer.as_str())
                .map(|old| old.encrypted_secret)
                .ok_or_else(|| anyhow!("Enter the EasyTier network secret"))?
        } else {
            if secret.contains('\0') {
                bail!("Invalid EasyTier network secret");
            }
            hex::encode(
                symmetric_crypt(secret.as_bytes(), true)
                    .map_err(|_| anyhow!("Could not protect the EasyTier network secret"))?,
            )
        };
        Ok(Self {
            executable,
            peer: peer.to_string(),
            network: network.to_owned(),
            ipv4,
            encrypted_secret,
        })
    }

    pub(super) fn summary(&self) -> serde_json::Value {
        serde_json::json!({
            "executable": self.executable,
            "peer": self.peer,
            "network": self.network,
            "ipv4": self.ipv4.map(|ip| ip.to_string()).unwrap_or_default(),
        })
    }

    pub(super) async fn activate(self) -> ResultType<Arc<Process>> {
        let secret = self.open_secret()?;
        let process = self.reserve_process(&secret)?;
        // Matching sessions await one startup without blocking unrelated routes.
        time::timeout(
            STARTUP_TIMEOUT,
            process
                .core
                .get_or_try_init(|| RunningCore::start(&process.settings, &secret)),
        )
        .await
        .context("EasyTier did not open its local SOCKS5 port")??;
        Ok(process)
    }

    fn open_secret(&self) -> ResultType<Zeroizing<Vec<u8>>> {
        let encrypted = hex::decode(&self.encrypted_secret)
            .map_err(|_| anyhow!("Could not read the saved EasyTier network secret"))?;
        symmetric_crypt(&encrypted, false)
            .map(Zeroizing::new)
            .map_err(|_| anyhow!("Could not read the saved EasyTier network secret"))
    }

    fn reserve_process(self, secret: &[u8]) -> ResultType<Arc<Process>> {
        // Saving the same secret yields different ciphertext. Keep a keyed tag
        // in memory so matching routes can share the core without retaining plaintext.
        let tag_key = PROCESS_SECRET_KEY.get_or_init(|| auth::Key(rand::random()));
        let secret_tag = auth::authenticate(secret, tag_key);
        let mut running = RUNNING.lock().unwrap();
        running.retain(|candidate| candidate.strong_count() != 0);
        for candidate in running.iter().filter_map(Weak::upgrade) {
            let same_settings = self.executable == candidate.settings.executable
                && self.peer == candidate.settings.peer
                && self.network == candidate.settings.network
                && self.ipv4 == candidate.settings.ipv4
                && secret_tag == candidate.secret_tag;
            let same_ip = self.ipv4.is_some()
                && self.ipv4 == candidate.settings.ipv4
                && self.network == candidate.settings.network;
            if !same_settings && !same_ip {
                continue;
            }
            if let Some(core) = candidate.core.get() {
                if core.status()?.is_some() {
                    continue;
                }
            }
            if same_settings {
                return Ok(candidate);
            }
            bail!("Close the active EasyTier connections before reusing their virtual IP");
        }
        let process = Arc::new(Process {
            settings: self,
            secret_tag,
            core: OnceCell::new(),
        });
        running.push(Arc::downgrade(&process));
        Ok(process)
    }
}

pub(super) struct Process {
    settings: Settings,
    secret_tag: auth::Tag,
    core: OnceCell<RunningCore>,
}

impl Process {
    fn core(&self) -> ResultType<&RunningCore> {
        self.core
            .get()
            .context("EasyTier has not finished starting")
    }

    pub(super) fn endpoint(&self) -> ResultType<SocketAddrV4> {
        Ok(self.core()?.endpoint)
    }

    pub(super) fn running(&self) -> ResultType<bool> {
        Ok(self.core()?.status()?.is_none())
    }

    pub(super) async fn restart(&self) -> ResultType<Arc<Self>> {
        self.settings.clone().activate().await
    }
}

struct RunningCore {
    endpoint: SocketAddrV4,
    child: Mutex<Child>,
    #[cfg(unix)]
    _supervisor_pipe: hbb_common::tokio::process::ChildStdin,
    #[cfg(windows)]
    _job: std::os::windows::io::OwnedHandle,
}

impl RunningCore {
    fn status(&self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.lock().unwrap().try_wait()
    }

    async fn start(settings: &Settings, secret: &[u8]) -> ResultType<Self> {
        let reservation = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let endpoint = SocketAddrV4::new(Ipv4Addr::LOCALHOST, reservation.local_addr()?.port());
        // EasyTier interprets RPC port zero as a preference for its shared default port.
        let rpc_reservation = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let rpc_address = rpc_reservation.local_addr()?.to_string();
        let config = ConfigFile::create(endpoint)?;
        let mut command = core_command(&settings.executable);
        for (key, _) in std::env::vars_os().filter(|(key, _)| {
            key.to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("ET_")
        }) {
            command.env_remove(key);
        }
        command
            .env("ET_NETWORK_SECRET", std::str::from_utf8(secret)?)
            .arg("--config-file")
            .arg(&config.0)
            .args([
                "--network-name",
                &settings.network,
                "--peers",
                &settings.peer,
            ])
            .args([
                "--no-tun",
                "--no-listener",
                "--disable-upnp",
                "--disable-ipv6",
            ])
            .args([
                "--rpc-portal",
                &rpc_address,
                "--stun-servers",
                "--stun-servers-v6",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(ip) = settings.ipv4 {
            command.arg("--ipv4").arg(ip.to_string());
        } else {
            command.arg("--dhcp");
        }
        drop(reservation);
        drop(rpc_reservation);
        let mut child = command
            .spawn()
            .context("Could not start the EasyTier core")?;
        let process = Self {
            endpoint,
            #[cfg(unix)]
            _supervisor_pipe: child
                .stdin
                .take()
                .ok_or_else(|| anyhow!("Could not monitor the EasyTier core"))?,
            #[cfg(windows)]
            _job: child_job(&child).context("Could not monitor the EasyTier core")?,
            child: Mutex::new(child),
        };
        loop {
            if let Some(status) = process.status()? {
                bail!(
                    "EasyTier exited during startup ({status}). Check the chosen core and network settings."
                );
            }
            if time::timeout(Duration::from_millis(200), check_socks5(endpoint))
                .await
                .is_ok_and(|result| result.is_ok())
            {
                return Ok(process);
            }
            time::sleep(Duration::from_millis(50)).await;
        }
    }
}

async fn check_socks5(endpoint: SocketAddrV4) -> ResultType<()> {
    let mut stream = TcpStream::connect(endpoint).await?;
    stream.write_all(&[5, 1, 0]).await?;
    let mut response = [0; 2];
    stream.read_exact(&mut response).await?;
    if response != [5, 0] {
        bail!("The EasyTier listener did not accept SOCKS5 connections");
    }
    Ok(())
}

struct ConfigFile(PathBuf);

impl ConfigFile {
    fn create(address: SocketAddrV4) -> ResultType<Self> {
        let cache = hbb_common::app_paths::get()
            .map(|paths| paths.cache())
            .unwrap_or_else(std::env::temp_dir);
        let path = cache.join(format!(
            "subnetdesk-easytier-{:016x}.toml",
            rand::random::<u64>()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        let config = Self(path);
        writeln!(file, "socks5_proxy = \"socks5://{address}\"")?;
        Ok(config)
    }
}

impl Drop for ConfigFile {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.0) {
            hbb_common::log::warn!("Could not remove temporary EasyTier config: {err}");
        }
    }
}

#[cfg(unix)]
fn core_command(executable: &Path) -> Command {
    // The pipe closes on both normal application shutdown and crashes.
    const SUPERVISOR: &str = r#"
exec 3<&0
"$@" </dev/null 3<&- &
core=$!
( IFS= read -r ignored <&3; kill "$core" 2>/dev/null ) &
watcher=$!
wait "$core"
status=$?
kill "$watcher" 2>/dev/null
wait "$watcher" 2>/dev/null
exit "$status"
"#;
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", SUPERVISOR, "subnetdesk-easytier"])
        .arg(executable)
        .stdin(Stdio::piped());
    command
}

#[cfg(windows)]
fn core_command(executable: &Path) -> Command {
    use winapi::um::winbase::CREATE_NO_WINDOW;

    let mut command = Command::new(executable);
    if let Some(directory) = executable.parent() {
        command.current_dir(directory);
    }
    command
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true);
    command
}

#[cfg(windows)]
fn child_job(child: &Child) -> ResultType<std::os::windows::io::OwnedHandle> {
    use std::{
        io, mem,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr,
    };
    use winapi::um::{
        jobapi2::{AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject},
        winnt::{
            JobObjectExtendedLimitInformation, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
    };
    let job = unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(job as _) };
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let process = child
        .raw_handle()
        .ok_or_else(|| anyhow!("EasyTier exited during startup"))?;
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle() as _,
            JobObjectExtendedLimitInformation,
            &mut limits as *mut _ as _,
            mem::size_of_val(&limits) as _,
        ) == 0
            || AssignProcessToJobObject(job.as_raw_handle() as _, process as _) == 0
    } {
        return Err(io::Error::last_os_error().into());
    }
    Ok(job)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use hbb_common::tokio;

    #[test]
    fn managed_config_stays_in_the_desktop_profile_and_is_removed() {
        const PROFILE: &str = "SUBNETDESK_TEST_EASYTIER_PROFILE";
        if std::env::var_os(PROFILE).is_none() {
            let profile = std::env::temp_dir().join(hbb_common::uuid::Uuid::new_v4().to_string());
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lan_proxy::easytier::tests::managed_config_stays_in_the_desktop_profile_and_is_removed",
                ])
                .env("SUBNETDESK_DATA_DIR", &profile)
                .env(PROFILE, "1")
                .output()
                .unwrap();
            std::fs::remove_dir_all(profile).unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }

        let profile = hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        let config = ConfigFile::create(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1080)).unwrap();
        let path = config.0.clone();
        assert!(path.starts_with(profile.cache()));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "socks5_proxy = \"socks5://127.0.0.1:1080\"\n"
        );
        drop(config);
        assert!(!path.exists());
    }

    #[test]
    fn saved_secret_is_kept_only_for_the_same_network_and_peer() {
        let executable = std::env::current_exe().unwrap();
        let old = Settings {
            executable: executable.clone(),
            peer: "tcp://router.lan:11010".into(),
            network: "office".into(),
            ipv4: None,
            encrypted_secret: "stored-ciphertext".into(),
        };
        let update = |peer: &str, network: &str| {
            Settings::new(
                executable.to_string_lossy().into_owned(),
                peer.into(),
                network.into(),
                "10.238.83.2".into(),
                "",
                Some(old.clone()),
            )
        };
        let updated = update(&old.peer, &old.network).unwrap();
        assert_eq!(updated.encrypted_secret, old.encrypted_secret);
        assert_eq!(updated.summary()["ipv4"], "10.238.83.2");
        assert!(updated.summary().get("encrypted_secret").is_none());
        assert!(update("tcp://new-router.lan:11010", &old.network).is_err());
        assert!(update(&old.peer, "other-network").is_err());
        assert!(update("file:///tmp/easytier", &old.network).is_err());
    }

    #[test]
    fn reentering_an_easytier_secret_reuses_the_process() {
        hbb_common::sodiumoxide::init().unwrap();
        let executable = std::env::current_exe().unwrap();
        let network = hbb_common::uuid::Uuid::new_v4().to_string();
        for address in ["10.238.83.2", ""] {
            let settings = |secret| {
                Settings::new(
                    executable.to_string_lossy().into_owned(),
                    "tcp://127.0.0.1:11010".into(),
                    network.clone(),
                    address.into(),
                    secret,
                    None,
                )
                .unwrap()
            };
            let first = settings("same secret");
            let saved_again = settings("same secret");
            assert_ne!(first.encrypted_secret, saved_again.encrypted_secret);
            let reserve = |settings: Settings| {
                let secret = settings.open_secret().unwrap();
                settings.reserve_process(&secret)
            };
            let running = reserve(first).unwrap();
            let reused = reserve(saved_again).unwrap();
            assert!(Arc::ptr_eq(&running, &reused));

            let different_secret = reserve(settings("another secret"));
            if address.is_empty() {
                assert!(!Arc::ptr_eq(&running, &different_secret.unwrap()));
            } else {
                assert!(different_secret.is_err());
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_proxy_distinguishes_a_closed_handshake_from_core_shutdown() {
        use crate::lan_proxy::{ActiveProxy, Endpoint, ProxySettings, Stream};
        use hbb_common::sodiumoxide::{self, crypto::sign};

        sodiumoxide::init().unwrap();
        let (public, secret) = sign::gen_keypair();
        let expected = crate::lan_protocol::fingerprint(&public.0);
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let std::net::SocketAddr::V4(endpoint) = listener.local_addr().unwrap() else {
            unreachable!();
        };
        let mut child = Command::new("/bin/sleep")
            .arg("20")
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let process = Arc::new(Process {
            settings: Settings {
                executable: "/bin/sleep".into(),
                peer: String::new(),
                network: String::new(),
                ipv4: None,
                encrypted_secret: String::new(),
            },
            secret_tag: auth::authenticate(b"fixture", &auth::gen_key()),
            core: OnceCell::new_with(Some(RunningCore {
                endpoint,
                _supervisor_pipe: child.stdin.take().unwrap(),
                child: Mutex::new(child),
            })),
        });
        let mut route = ActiveProxy {
            settings: ProxySettings {
                endpoint: endpoint.to_string(),
                ..Default::default()
            },
            easytier: Some(process.clone()),
        };

        let service = tokio::spawn(async move {
            for attempt in 0..3 {
                let (mut socket, address) = listener.accept().await.unwrap();
                let mut greeting = [0; 3];
                socket.read_exact(&mut greeting).await.unwrap();
                assert_eq!(greeting, [5, 1, 0]);
                socket.write_all(&[5, 0]).await.unwrap();
                let mut request = [0; 10];
                socket.read_exact(&mut request).await.unwrap();
                assert_eq!(request, [5, 1, 0, 1, 192, 0, 2, 100, 82, 126]);
                socket
                    .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
                    .unwrap();
                if attempt == 2 {
                    crate::lan_protocol::refuse_source_network(socket, address, address.ip())
                        .await;
                    break;
                }
                let mut stream = Stream::from(socket, address);
                if attempt == 0 {
                    assert!(stream.next().await.unwrap().is_ok());
                    continue;
                }
                crate::lan_protocol::server_handshake_with_identity(&mut stream, &secret, &public)
                    .await
                    .unwrap();
            }
            assert!(time::timeout(Duration::from_millis(250), listener.accept()).await.is_err());
        });

        let target = Endpoint::parse("192.0.2.100:21118").unwrap();
        let (stream, identity) = ActiveProxy::connect_lan(Some(&mut route), &target, 2_000)
            .await
            .unwrap();
        assert!(stream.is_secured());
        assert_eq!(identity.fingerprint, expected);
        let error = ActiveProxy::connect_lan(Some(&mut route), &target, 2_000)
            .await
            .err()
            .unwrap();
        assert!(error.is::<crate::lan_protocol::SourceNetworkRejected>());
        assert!(Arc::ptr_eq(route.easytier.as_ref().unwrap(), &process));
        service.await.unwrap();

        // The SOCKS listener has closed, but the core is still shutting down.
        let stopping = process.clone();
        let stop = tokio::spawn(async move {
            time::sleep(Duration::from_millis(300)).await;
            stopping
                .core()
                .unwrap()
                .child
                .lock()
                .unwrap()
                .start_kill()
                .unwrap();
        });
        assert!(route
            .settings
            .connect_managed_lan(
                &process,
                &target,
                time::Instant::now() + Duration::from_secs(2)
            )
            .await
            .is_err());
        assert!(!process.running().unwrap());
        stop.await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stalled_start_does_not_block_an_independent_route() {
        use std::{fs, os::unix::fs::PermissionsExt};

        hbb_common::sodiumoxide::init().unwrap();
        let dir = std::env::temp_dir().join(hbb_common::uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let executable = dir.join("stalled-core");
        let marker = dir.join("stalled-core.started");
        fs::write(
            &executable,
            "#!/bin/sh\n: > \"$0.started\"\nexec /bin/sleep 20\n",
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let settings = Settings {
            executable,
            peer: "tcp://127.0.0.1:11010".into(),
            network: format!(
                "subnetdesk-qa-{}",
                dir.file_name().unwrap().to_string_lossy()
            ),
            ipv4: Some(Ipv4Addr::new(10, 251, 44, 2)),
            encrypted_secret: hex::encode(symmetric_crypt(b"local-test", true).unwrap()),
        };
        let slow = tokio::spawn(settings.clone().activate());
        let started = time::timeout(Duration::from_secs(3), async {
            while !marker.is_file() {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        let mut other = settings.clone();
        other.executable = dir.join("missing-core");
        let conflict = time::timeout(Duration::from_millis(800), other.clone().activate()).await;
        let mut independent = other.clone();
        independent.ipv4 = None;
        let separate = time::timeout(Duration::from_millis(800), independent.activate()).await;
        slow.abort();
        let _ = slow.await;
        let after_cancel = time::timeout(Duration::from_millis(800), other.activate()).await;
        fs::remove_dir_all(dir).unwrap();

        fn error(
            result: std::result::Result<ResultType<Arc<Process>>, time::error::Elapsed>,
        ) -> String {
            match result {
                Ok(Err(error)) => error.to_string(),
                Ok(Ok(_)) => panic!("unexpected EasyTier startup"),
                Err(_) => panic!("another EasyTier startup blocked this route"),
            }
        }
        started.unwrap();
        assert!(error(separate).contains("EasyTier exited during startup"));
        assert!(error(conflict).contains("before reusing their virtual IP"));
        assert!(error(after_cancel).contains("EasyTier exited during startup"));
    }
}
