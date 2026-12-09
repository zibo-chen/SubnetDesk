use std::{fs, io::ErrorKind, path::Path, time::Duration};

use crate::{
    config_file,
    lan_protocol::{client_handshake, LanPeerIdentity},
};
use base::config::keys::OPTION_LAN_SOCKS5_PROXY;
use hbb_common::{
    anyhow::{anyhow, bail, Context},
    config::{Config, LocalConfig},
    lan::Endpoint,
    password_security::symmetric_crypt,
    socket_client::connect_tcp_local,
    tokio, ResultType, Stream,
};
use serde::{Deserialize, Serialize};
use tokio_socks::tcp::Socks5Stream;
use url::Url;
use zeroize::Zeroizing;

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
mod easytier;

const ROUTE_FILE: &str = "lan-proxy.json";

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct ProxySettings {
    endpoint: String,
    username: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    encrypted_password: String,
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    easytier: Option<easytier::Settings>,
}

pub(crate) struct ActiveProxy {
    settings: ProxySettings,
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    easytier: Option<std::sync::Arc<easytier::Process>>,
}

impl ActiveProxy {
    pub(crate) fn transport(&self) -> &'static str {
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        if self.easytier.is_some() {
            return "EasyTier";
        }
        "SOCKS5"
    }

    pub(crate) async fn connect_lan(
        proxy: Option<&mut Self>,
        target: &Endpoint,
        timeout_ms: u64,
    ) -> ResultType<(Stream, LanPeerIdentity)> {
        // Name resolution, connecting, and the LAN handshake share one attempt budget.
        let attempt_budget = Duration::from_millis(timeout_ms);
        let deadline = tokio::time::Instant::now() + attempt_budget;
        let Some(proxy) = proxy else {
            return connect_direct_lan(target, deadline).await;
        };
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        if let Some(core) = &mut proxy.easytier {
            if core.running()? {
                let result = proxy.settings.connect_managed_lan(core, target, deadline).await;
                if result.is_ok() || core.running()? {
                    return result;
                }
            }

            // A replacement core gets the same startup window as a cold launch.
            let restarted = core
                .restart()
                .await
                .context("Restarting the EasyTier core")?;
            proxy.settings.endpoint = restarted.endpoint()?.to_string();
            *core = restarted;
            let deadline = tokio::time::Instant::now() + attempt_budget;
            return proxy.settings.connect_managed_lan(core, target, deadline).await;
        }
        proxy.settings.connect_external(target, deadline).await
    }
}

async fn connect_direct_lan(
    target: &Endpoint,
    deadline: tokio::time::Instant,
) -> ResultType<(Stream, LanPeerIdentity)> {
    let connect = || async {
        // The caller uses the OS error kind to retry a listener that comes back during discovery.
        let socket =
            tokio::time::timeout_at(deadline, tokio::net::TcpStream::connect(target.authority()))
                .await
                .with_context(|| format!("LAN connection to {target} timed out"))?
                .with_context(|| format!("LAN connection to {target} failed"))?;
        if let Err(error) = socket.set_nodelay(true) {
            hbb_common::log::debug!("Could not enable TCP_NODELAY for {target}: {error}");
        }
        let local = socket.local_addr()?;
        secure_lan_stream(Stream::from(socket, local), target, deadline).await
    };
    let result = connect().await;
    let interrupted = result.as_ref().err().is_some_and(|error| {
        error.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
            )
        })
    });
    let retry_at = tokio::time::Instant::now() + Duration::from_millis(250);
    // A socket can reset during a listener transition. Retry the handshake once
    // within the original budget. Protocol and source-network refusals propagate.
    if interrupted && retry_at < deadline {
        tokio::time::sleep_until(retry_at).await;
        connect().await
    } else {
        result
    }
}

async fn secure_lan_stream(
    mut stream: Stream,
    target: &Endpoint,
    deadline: tokio::time::Instant,
) -> ResultType<(Stream, LanPeerIdentity)> {
    let identity = tokio::time::timeout_at(deadline, client_handshake(&mut stream))
        .await
        .with_context(|| format!("LAN handshake with {target} timed out"))??;
    Ok((stream, identity))
}

fn is_proxy_transport_error(error: &hbb_common::anyhow::Error) -> bool {
    use tokio_socks::Error as SocksError;

    error.downcast_ref::<std::io::Error>().is_some_and(|error| {
        matches!(
            error.kind(),
            ErrorKind::BrokenPipe
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionReset
                | ErrorKind::NotConnected
                | ErrorKind::UnexpectedEof
        )
    }) || matches!(
        error.downcast_ref::<SocksError>(),
        Some(SocksError::Io(_) | SocksError::ProxyServerUnreachable)
    )
}

fn is_proxy_route_unreachable(error: &hbb_common::anyhow::Error) -> bool {
    use tokio_socks::Error as SocksError;

    matches!(
        error.downcast_ref::<SocksError>(),
        Some(SocksError::NetworkUnreachable | SocksError::HostUnreachable)
    )
}

fn is_retryable_external_proxy_error(error: &hbb_common::anyhow::Error) -> bool {
    is_proxy_transport_error(error) || is_proxy_route_unreachable(error)
}

pub(crate) fn is_proxy_authentication_error(error: &hbb_common::anyhow::Error) -> bool {
    use tokio_socks::Error as SocksError;

    matches!(
        error.downcast_ref::<SocksError>(),
        Some(
            SocksError::NoAcceptableAuthMethods
                | SocksError::UnknownAuthMethod
                | SocksError::AuthorizationRequired
                | SocksError::InvalidAuthValues(_)
                | SocksError::PasswordAuthFailure(_)
        )
    )
}

impl ProxySettings {
    async fn connect_external(
        &self,
        target: &Endpoint,
        deadline: tokio::time::Instant,
    ) -> ResultType<(Stream, LanPeerIdentity)> {
        let delay = Duration::from_millis(100);
        let mut retry_until = None;
        let mut pending_retry_at = Some(tokio::time::Instant::now() + Duration::from_secs(2));
        loop {
            let error = match self
                .connect_external_attempt(target, &mut pending_retry_at, deadline)
                .await
            {
                Ok(connected) => return Ok(connected),
                Err(error) => error,
            };
            if !is_retryable_external_proxy_error(&error) {
                return Err(error);
            }
            // A proxy can take time to report that an overlay route is unavailable.
            // Start the retry window at the first transient failure, within the original deadline.
            let now = tokio::time::Instant::now();
            let retry_until =
                *retry_until.get_or_insert(deadline.min(now + Duration::from_secs(1)));
            let retry_at = now + delay;
            if retry_at >= retry_until {
                return Err(error);
            }
            tokio::time::sleep_until(retry_at).await;
        }
    }

    async fn connect_external_attempt(
        &self,
        target: &Endpoint,
        pending_retry_at: &mut Option<tokio::time::Instant>,
        deadline: tokio::time::Instant,
    ) -> ResultType<(Stream, LanPeerIdentity)> {
        let connect = || async {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let stream = Self::connect(Some(self), target, remaining.as_millis() as u64).await?;
            secure_lan_stream(stream, target, deadline).await
        };
        let first = connect();
        let Some(retry_at) = *pending_retry_at else {
            return first.await;
        };
        if retry_at >= deadline || !self.username.is_empty() {
            return first.await;
        }
        tokio::pin!(first);
        tokio::select! {
            biased;
            result = &mut first => return result,
            _ = tokio::time::sleep_until(retry_at) => {}
        }

        // CONNECT may stall or succeed before the overlay can carry the LAN handshake.
        // Keep the first attempt alive until either one establishes the encrypted stream.
        *pending_retry_at = None;
        let retry = connect();
        tokio::pin!(retry);
        tokio::select! {
            result = &mut first => match result {
                Err(error) if is_retryable_external_proxy_error(&error)
                    || error.is::<tokio::time::error::Elapsed>() => retry.await,
                result => result,
            },
            result = &mut retry => match result {
                Ok(stream) => Ok(stream),
                Err(_) => first.await,
            },
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    async fn connect_managed_lan(
        &self,
        core: &easytier::Process,
        target: &Endpoint,
        deadline: tokio::time::Instant,
    ) -> ResultType<(Stream, LanPeerIdentity)> {
        let connect = || async {
            let stream = self.connect_easytier(target, deadline).await?;
            secure_lan_stream(stream, target, deadline).await
        };
        let result = connect().await;
        if !result.as_ref().is_err_and(is_proxy_transport_error) || !core.running()? {
            return result;
        }

        // A socket can close before the process reports exit, or while its
        // listener is still usable. Retry a transient error on the same core.
        let retry_at = tokio::time::Instant::now() + Duration::from_millis(100);
        tokio::time::sleep_until(deadline.min(retry_at)).await;
        if tokio::time::Instant::now() >= deadline || !core.running()? {
            return result;
        }

        let result = connect().await;
        if result.as_ref().is_err_and(is_proxy_transport_error) {
            // EasyTier can close its listener before the supervisor reports its
            // exit. Give shutdown time to finish without replacing a live core.
            let exit_deadline =
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(500));
            while tokio::time::Instant::now() < exit_deadline && core.running()? {
                let recheck = tokio::time::Instant::now() + Duration::from_millis(25);
                tokio::time::sleep_until(exit_deadline.min(recheck)).await;
            }
        }
        result
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    async fn connect_easytier(
        &self,
        target: &Endpoint,
        deadline: tokio::time::Instant,
    ) -> ResultType<Stream> {
        // The SOCKS5 listener can start before EasyTier has installed its peer routes.
        let delay = Duration::from_millis(200);
        let mut timed_out_attempts = 0;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            // Leave enough time for a slow connection after two stalled attempts.
            let attempt = if timed_out_attempts < 2 {
                remaining.min(Duration::from_secs(2))
            } else {
                remaining
            };
            let error = match Self::connect(Some(self), target, attempt.as_millis() as u64).await {
                Ok(stream) => return Ok(stream),
                Err(error) => error,
            };
            let timed_out = error.is::<tokio::time::error::Elapsed>();
            use tokio_socks::Error as SocksError;
            let route_unreachable = is_proxy_route_unreachable(&error)
                || matches!(
                    error.downcast_ref::<SocksError>(),
                    Some(SocksError::ConnectionRefused | SocksError::GeneralSocksServerFailure)
                );
            if !(route_unreachable || timed_out)
                || deadline.saturating_duration_since(tokio::time::Instant::now()) <= delay
            {
                return Err(error);
            }
            timed_out_attempts += u32::from(timed_out);
            tokio::time::sleep(delay).await;
        }
    }

    fn read_file(path: &Path) -> ResultType<Option<Self>> {
        match fs::read(path) {
            Ok(data) => Ok(Some(
                serde_json::from_slice(&data).context("Invalid saved connection route")?,
            )),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).context("Reading the connection route"),
        }
    }

    fn read_legacy() -> ResultType<Option<Self>> {
        let data = LocalConfig::get_option_from_file(OPTION_LAN_SOCKS5_PROXY);
        if data.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            serde_json::from_str(&data).context("Invalid saved SOCKS5 proxy settings")?,
        ))
    }

    pub(crate) fn load() -> ResultType<Option<Self>> {
        let path = Config::path(ROUTE_FILE);
        let settings = match Self::read_file(&path)? {
            Some(settings) => settings,
            None => {
                let Some(legacy) = Self::read_legacy()? else {
                    return Ok(None);
                };
                let _lock = config_file::lock(&path.with_extension("lock"))?;
                match Self::read_file(&path)? {
                    Some(settings) => settings,
                    None => {
                        config_file::replace(&path, &serde_json::to_vec(&legacy)?)?;
                        legacy
                    }
                }
            }
        };
        if settings.endpoint.is_empty() {
            #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
            if settings.easytier.is_some() {
                return Ok(Some(settings));
            }
            return Ok(None);
        }
        Ok(Some(settings))
    }

    #[cfg(feature = "flutter")]
    fn write(update: impl FnOnce(&Path) -> ResultType<Self>) -> ResultType<()> {
        let path = Config::path(ROUTE_FILE);
        let _lock = config_file::lock(&path.with_extension("lock"))?;
        let settings = update(&path)?;
        // Store Direct explicitly so an old preferences snapshot cannot restore a proxy.
        config_file::replace(&path, &serde_json::to_vec(&settings)?)
            .context("Saving the connection route")
    }

    #[cfg(feature = "flutter")]
    fn existing(path: &Path) -> ResultType<Option<Self>> {
        match Self::read_file(path)? {
            Some(settings) => Ok(Some(settings)),
            None => Self::read_legacy(),
        }
    }

    pub(crate) async fn activate(mut self) -> ResultType<ActiveProxy> {
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        let easytier = if let Some(settings) = self.easytier.take() {
            let process = settings.activate().await?;
            self = Self {
                endpoint: process.endpoint()?.to_string(),
                ..Default::default()
            };
            Some(process)
        } else {
            None
        };
        Ok(ActiveProxy {
            settings: self,
            #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
            easytier,
        })
    }

    #[cfg(feature = "flutter")]
    pub(crate) fn summary() -> ResultType<serde_json::Value> {
        let settings = Self::load()?.unwrap_or_default();
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        if let Some(easytier) = settings.easytier {
            return Ok(serde_json::json!({ "easytier": easytier.summary() }));
        }
        Ok(serde_json::json!({
            "endpoint": settings.endpoint,
            "username": settings.username,
        }))
    }

    #[cfg(feature = "flutter")]
    pub(crate) fn save(endpoint: &str, username: &str, password: &str) -> ResultType<()> {
        let endpoint = endpoint.trim();
        if endpoint.is_empty() {
            return Self::write(|_| Ok(Self::default()));
        }
        let endpoint = parse_proxy_endpoint(endpoint)?.authority().to_owned();
        let username = username.trim();
        if username.len() > 255 || password.len() > 255 {
            bail!("SOCKS5 username and password must each be at most 255 bytes");
        }
        Self::write(|path| {
            let encrypted_password = if username.is_empty() {
                if !password.is_empty() {
                    bail!("Enter the SOCKS5 username when using a password");
                }
                String::new()
            } else if password.is_empty() {
                Self::existing(path)?
                    .filter(|previous| {
                        previous.endpoint == endpoint && previous.username == username
                    })
                    .map(|previous| previous.encrypted_password)
                    .filter(|previous| !previous.is_empty())
                    .ok_or_else(|| anyhow!("Enter the SOCKS5 proxy password"))?
            } else {
                hex::encode(
                    symmetric_crypt(password.as_bytes(), true)
                        .map_err(|_| anyhow!("Could not protect the SOCKS5 proxy password"))?,
                )
            };
            Ok(Self {
                endpoint,
                username: username.to_owned(),
                encrypted_password,
                ..Default::default()
            })
        })
    }

    #[cfg(all(
        feature = "flutter",
        any(target_os = "windows", target_os = "macos", target_os = "linux")
    ))]
    pub(crate) fn save_easytier(
        executable: String,
        peer: String,
        network: String,
        ipv4: String,
        secret: &str,
    ) -> ResultType<()> {
        Self::write(|path| {
            let previous = if secret.is_empty() {
                Self::existing(path)?.and_then(|settings| settings.easytier)
            } else {
                None
            };
            Ok(Self {
                easytier: Some(easytier::Settings::new(
                    executable, peer, network, ipv4, secret, previous,
                )?),
                ..Default::default()
            })
        })
    }

    pub(crate) async fn connect(
        proxy: Option<&Self>,
        target: &Endpoint,
        timeout_ms: u64,
    ) -> ResultType<Stream> {
        let Some(proxy) = proxy else {
            return connect_tcp_local(target.authority(), None, timeout_ms).await;
        };
        let endpoint = parse_proxy_endpoint(&proxy.endpoint)?;
        let destination = (target.host(), target.port());
        let socket = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
            if proxy.username.is_empty() {
                return Ok(Socks5Stream::connect(endpoint.authority(), destination).await?);
            }
            let ciphertext = hex::decode(&proxy.encrypted_password)
                .map_err(|_| anyhow!("Could not read the saved SOCKS5 proxy password"))?;
            let password = Zeroizing::new(
                symmetric_crypt(&ciphertext, false)
                    .map_err(|_| anyhow!("Could not read the saved SOCKS5 proxy password"))?,
            );
            Ok::<_, hbb_common::anyhow::Error>(
                Socks5Stream::connect_with_password(
                    endpoint.authority(),
                    destination,
                    &proxy.username,
                    std::str::from_utf8(&password)?,
                )
                .await?,
            )
        })
        .await
        .with_context(|| format!("SOCKS5 proxy {endpoint} timed out"))?
        .with_context(|| format!("SOCKS5 proxy {endpoint} could not connect: {target}"))?
        .into_inner();
        socket.set_nodelay(true).ok();
        let local_addr = socket.local_addr()?;
        Ok(Stream::from(socket, local_addr))
    }
}

fn parse_proxy_endpoint(value: &str) -> ResultType<Endpoint> {
    let invalid = || anyhow!("Enter a SOCKS5 proxy address such as 192.168.1.10:1080");
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid());
    }
    let address = value.strip_prefix("socks5://").unwrap_or(value);
    let url = Url::parse(&format!("socks5://{address}")).map_err(|_| invalid())?;
    if address.contains('@')
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    let host = url.host_str().ok_or_else(invalid)?;
    Endpoint::parse(&format!("{host}:{}", url.port().unwrap_or(1080))).map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::sodiumoxide::{self, crypto::sign};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    #[cfg(feature = "flutter")]
    #[test]
    fn saved_proxy_route_survives_a_stale_preferences_write() {
        const PHASE: &str = "SUBNETDESK_TEST_PROXY_PREFERENCES_PHASE";
        let Some(phase) = std::env::var_os(PHASE) else {
            use std::io::{BufRead, BufReader};
            use std::process::{Command, Stdio};

            let profile = std::env::temp_dir().join(hbb_common::uuid::Uuid::new_v4().to_string());
            let executable = std::env::current_exe().unwrap();
            let child = |phase: &str| {
                let mut command = Command::new(&executable);
                command
                    .args([
                        "--exact",
                        "lan_proxy::tests::saved_proxy_route_survives_a_stale_preferences_write",
                        "--nocapture",
                    ])
                    .env("SUBNETDESK_DATA_DIR", &profile)
                    .env(PHASE, phase);
                command
            };
            let mut stale = child("stale")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let stdin = stale.stdin.take().unwrap();
            let mut stdout = BufReader::new(stale.stdout.take().unwrap());
            assert!(stdout
                .by_ref()
                .lines()
                .any(|line| line.unwrap().trim() == "profile-loaded"));
            let saved = child("save").output().unwrap();
            drop(stdin);
            assert!(stale.wait().unwrap().success());
            let checked = child("check").output().unwrap();
            let migrated = child("migrate")
                .env("SUBNETDESK_DATA_DIR", profile.join("legacy"))
                .output()
                .unwrap();
            std::fs::remove_dir_all(profile).unwrap();
            for output in [saved, checked, migrated] {
                assert!(
                    output.status.success(),
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };

        use std::io::{Read, Write};
        sodiumoxide::init().unwrap();
        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        match phase.to_str().unwrap() {
            "stale" => {
                assert!(LocalConfig::get_option(OPTION_LAN_SOCKS5_PROXY).is_empty());
                println!("profile-loaded");
                std::io::stdout().flush().unwrap();
                std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
                LocalConfig::set_remote_id("192.0.2.1:21118");
            }
            "save" => {
                ProxySettings::save("127.0.0.1:1088", "fixture", "test password").unwrap();
            }
            "check" => {
                let settings = ProxySettings::load().unwrap().expect("saved proxy route");
                assert_eq!(settings.endpoint, "127.0.0.1:1088");
                assert_eq!(settings.username, "fixture");
                assert!(!settings.encrypted_password.is_empty());
                ProxySettings::save("127.0.0.1:1088", "fixture", "").unwrap();
                let kept = ProxySettings::load().unwrap().unwrap();
                assert_eq!(kept.encrypted_password, settings.encrypted_password);
                ProxySettings::save("", "", "").unwrap();
                LocalConfig::set_option(
                    OPTION_LAN_SOCKS5_PROXY.into(),
                    serde_json::to_string(&settings).unwrap(),
                );
                assert!(ProxySettings::load().unwrap().is_none());
            }
            "migrate" => {
                LocalConfig::set_option(
                    OPTION_LAN_SOCKS5_PROXY.into(),
                    r#"{"endpoint":"127.0.0.1:1088","username":""}"#.into(),
                );
                let settings = ProxySettings::load().unwrap().unwrap();
                assert_eq!(settings.endpoint, "127.0.0.1:1088");
                LocalConfig::set_option(OPTION_LAN_SOCKS5_PROXY.into(), String::new());
                assert_eq!(
                    ProxySettings::load().unwrap().unwrap().endpoint,
                    settings.endpoint
                );
            }
            _ => panic!("Unrecognized proxy fixture phase"),
        }
    }

    #[test]
    fn validates_proxy_authorities_and_supplies_the_socks_port() {
        for (input, expected) in [
            ("127.0.0.1", "127.0.0.1:1080"),
            ("socks5://router.lan:1081", "router.lan:1081"),
            ("[fd00::10]", "[fd00::10]:1080"),
        ] {
            assert_eq!(parse_proxy_endpoint(input).unwrap().authority(), expected);
        }
        for input in [
            "",
            "https://router.lan",
            "name:password@router.lan",
            "router.lan:0",
            "router.lan/path",
            "router.lan?query",
            "router.\nlan",
        ] {
            assert!(parse_proxy_endpoint(input).is_err());
        }
    }

    #[tokio::test]
    async fn direct_connection_preserves_the_tcp_refusal() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let target = Endpoint::parse(&address.to_string()).unwrap();

        let error = ActiveProxy::connect_lan(None, &target, 3_000)
            .await
            .err()
            .unwrap();
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(ErrorKind::ConnectionRefused),
            "{error:#}",
        );
    }

    #[tokio::test]
    async fn direct_connection_recovers_after_a_single_handshake_reset() {
        sodiumoxide::init().unwrap();
        let (public, secret) = sign::gen_keypair();
        let fingerprint = crate::lan_protocol::fingerprint(&public.0);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Endpoint::parse(&listener.local_addr().unwrap().to_string()).unwrap();
        let server = tokio::spawn(async move {
            let (mut interrupted, _) = listener.accept().await.unwrap();
            interrupted.read_exact(&mut [0; 1]).await.unwrap();
            socket2::SockRef::from(&interrupted)
                .set_linger(Some(Duration::ZERO))
                .unwrap();
            drop(interrupted);

            let (socket, _) = listener.accept().await.unwrap();
            let local_addr = socket.local_addr().unwrap();
            let mut stream = Stream::from(socket, local_addr);
            crate::lan_protocol::server_handshake_with_identity(&mut stream, &secret, &public)
                .await
                .unwrap();
            assert!(stream.is_secured());
        });

        let (stream, identity) = ActiveProxy::connect_lan(None, &target, 2_000).await.unwrap();
        assert!(stream.is_secured());
        assert_eq!(identity.fingerprint, fingerprint);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn direct_connection_does_not_retry_a_source_network_refusal() {
        sodiumoxide::init().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let target = Endpoint::parse(&address.to_string()).unwrap();
        let server = tokio::spawn(async move {
            let (socket, source) = listener.accept().await.unwrap();
            crate::lan_protocol::refuse_source_network(socket, address, source.ip()).await;
            assert!(tokio::time::timeout(Duration::from_millis(500), listener.accept())
                .await
                .is_err());
        });

        let error = ActiveProxy::connect_lan(None, &target, 2_000).await.err().unwrap();
        assert!(error.is::<crate::lan_protocol::SourceNetworkRejected>());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn socks5_limits_the_stalled_handshake_and_authenticates_the_next_address() {
        sodiumoxide::init().unwrap();
        let (public, secret) = sign::gen_keypair();
        let expected_fingerprint = crate::lan_protocol::fingerprint(&public.0);
        let host = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host_addr = host.local_addr().unwrap();
        let host_task = tokio::spawn(async move {
            let (socket, addr) = host.accept().await.unwrap();
            let mut stream = Stream::from(socket, addr);
            crate::lan_protocol::server_handshake_with_identity(&mut stream, &secret, &public)
                .await
                .unwrap();
            assert!(stream.is_secured());
            assert_eq!(&stream.next().await.unwrap().unwrap()[..], b"test input");
        });

        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = ProxySettings {
            endpoint: proxy.local_addr().unwrap().to_string(),
            ..Default::default()
        };
        let proxy_task = tokio::spawn(async move {
            let (mut stale_socket, _) = proxy.accept().await.unwrap();
            let mut greeting = [0; 3];
            stale_socket.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            stale_socket.write_all(&[5, 0]).await.unwrap();
            let mut request = [0; 10];
            stale_socket.read_exact(&mut request).await.unwrap();
            assert_eq!(request, [5, 1, 0, 1, 192, 0, 2, 100, 82, 126]);
            stale_socket
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            let mut lan_hello = [0; 1];
            stale_socket.read_exact(&mut lan_hello).await.unwrap();

            let (mut socket, _) = proxy.accept().await.unwrap();
            let mut greeting = [0; 3];
            socket.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            socket.write_all(&[5, 0]).await.unwrap();
            let mut header = [0; 5];
            socket.read_exact(&mut header).await.unwrap();
            assert_eq!(&header[..4], &[5, 1, 0, 3]);
            let mut name = vec![0; header[4] as usize];
            socket.read_exact(&mut name).await.unwrap();
            assert_eq!(name, b"peer.invalid");
            assert_eq!(socket.read_u16().await.unwrap(), host_addr.port());
            let mut upstream = TcpStream::connect(host_addr).await.unwrap();
            socket
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            tokio::io::copy_bidirectional(&mut socket, &mut upstream)
                .await
                .unwrap();
        });

        let stale = Endpoint::parse("192.0.2.100:21118").unwrap();
        let mut route = settings.activate().await.unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            ActiveProxy::connect_lan(Some(&mut route), &stale, 300),
        )
        .await
        .expect("The stale address held up the next connection attempt")
        .err()
        .unwrap();
        assert!(error.to_string().contains("LAN handshake"), "{error:#}");

        let peer = Endpoint::parse(&format!("peer.invalid:{}", host_addr.port())).unwrap();
        let (mut stream, identity) = ActiveProxy::connect_lan(Some(&mut route), &peer, 2_000)
            .await
            .unwrap();
        assert!(stream.is_secured());
        assert_eq!(identity.fingerprint, expected_fingerprint);
        stream.send_raw(b"test input".to_vec()).await.unwrap();
        drop(stream);
        host_task.await.unwrap();
        proxy_task.await.unwrap();
    }

    #[tokio::test]
    async fn external_proxy_recovers_from_transient_route_and_handshake_failures() {
        sodiumoxide::init().unwrap();
        let (public, secret) = sign::gen_keypair();
        let expected_fingerprint = crate::lan_protocol::fingerprint(&public.0);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = ProxySettings {
            endpoint: listener.local_addr().unwrap().to_string(),
            ..Default::default()
        };
        let proxy = tokio::spawn(async move {
            let (mut interrupted, _) = listener.accept().await.unwrap();
            let mut greeting = [0; 3];
            interrupted.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            drop(interrupted);

            for (reply, interrupted) in [(3, false), (4, false), (0, true), (0, false)] {
                let (mut socket, addr) = listener.accept().await.unwrap();
                socket.read_exact(&mut greeting).await.unwrap();
                assert_eq!(greeting, [5, 1, 0]);
                socket.write_all(&[5, 0]).await.unwrap();
                let mut request = [0; 10];
                socket.read_exact(&mut request).await.unwrap();
                assert_eq!(request, [5, 1, 0, 1, 192, 0, 2, 100, 82, 126]);
                socket
                    .write_all(&[5, reply, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
                    .unwrap();

                if reply != 0 {
                    continue;
                }

                let mut stream = Stream::from(socket, addr);
                if interrupted {
                    let hello = stream.next().await.unwrap().unwrap();
                    assert!(!hello.is_empty());
                    continue;
                }
                crate::lan_protocol::server_handshake_with_identity(&mut stream, &secret, &public)
                    .await
                    .unwrap();
            }
        });

        let target = Endpoint::parse("192.0.2.100:21118").unwrap();
        let mut route = settings.activate().await.unwrap();
        let (stream, identity) = ActiveProxy::connect_lan(Some(&mut route), &target, 2_000)
            .await
            .unwrap();
        assert!(stream.is_secured());
        assert_eq!(identity.fingerprint, expected_fingerprint);
        proxy.await.unwrap();
    }

    async fn accept_connect(listener: &TcpListener) -> (TcpStream, std::net::SocketAddr) {
        let (mut socket, addr) = listener.accept().await.unwrap();
        let mut greeting = [0; 3];
        socket.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 1, 0]);
        socket.write_all(&[5, 0]).await.unwrap();
        let mut request = [0; 10];
        socket.read_exact(&mut request).await.unwrap();
        assert_eq!(request, [5, 1, 0, 1, 192, 0, 2, 100, 82, 126]);
        (socket, addr)
    }

    #[tokio::test]
    async fn external_proxy_retries_a_delayed_route_failure() {
        sodiumoxide::init().unwrap();
        let (public, secret) = sign::gen_keypair();
        let expected_fingerprint = crate::lan_protocol::fingerprint(&public.0);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = ProxySettings {
            endpoint: listener.local_addr().unwrap().to_string(),
            ..Default::default()
        };
        let proxy = tokio::spawn(async move {
            let (mut first, _) = accept_connect(&listener).await;
            tokio::time::sleep(Duration::from_millis(1_250)).await;
            first
                .write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            drop(first);

            let (mut socket, addr) = accept_connect(&listener).await;
            socket
                .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            let mut stream = Stream::from(socket, addr);
            crate::lan_protocol::server_handshake_with_identity(&mut stream, &secret, &public)
                .await
                .unwrap();
        });

        let target = Endpoint::parse("192.0.2.100:21118").unwrap();
        let mut route = settings.activate().await.unwrap();
        let (stream, identity) = ActiveProxy::connect_lan(Some(&mut route), &target, 3_000)
            .await
            .unwrap();
        assert!(stream.is_secured());
        assert_eq!(identity.fingerprint, expected_fingerprint);
        proxy.await.unwrap();
    }

    #[tokio::test]
    async fn external_proxy_retries_a_pending_connect_without_discarding_it() {
        sodiumoxide::init().unwrap();
        for original_succeeds in [false, true] {
            let (public, secret) = sign::gen_keypair();
            let expected_fingerprint = crate::lan_protocol::fingerprint(&public.0);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let settings = ProxySettings {
                endpoint: listener.local_addr().unwrap().to_string(),
                ..Default::default()
            };
            let proxy = tokio::spawn(async move {
                let (first, first_addr) = accept_connect(&listener).await;
                let (mut retry, retry_addr) = accept_connect(&listener).await;
                let (mut socket, addr, mut unused) = if original_succeeds {
                    retry
                        .write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0])
                        .await
                        .unwrap();
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    (first, first_addr, retry)
                } else {
                    (retry, retry_addr, first)
                };
                socket
                    .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
                    .unwrap();
                let mut stream = Stream::from(socket, addr);
                crate::lan_protocol::server_handshake_with_identity(&mut stream, &secret, &public)
                    .await
                    .unwrap();
                match tokio::time::timeout(Duration::from_millis(500), unused.read(&mut [0; 1]))
                    .await
                    .unwrap()
                {
                    Ok(0) => {}
                    Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
                    result => panic!("The unused SOCKS socket should close: {result:?}"),
                }
            });

            let target = Endpoint::parse("192.0.2.100:21118").unwrap();
            let mut route = settings.activate().await.unwrap();
            let (stream, identity) = ActiveProxy::connect_lan(Some(&mut route), &target, 3_000)
                .await
                .unwrap();
            assert!(stream.is_secured());
            assert_eq!(identity.fingerprint, expected_fingerprint);
            proxy.await.unwrap();
        }
    }

    #[tokio::test]
    async fn external_proxy_retries_after_socks_connect_succeeds_but_lan_handshake_stalls() {
        sodiumoxide::init().unwrap();
        let (public, secret) = sign::gen_keypair();
        let expected_fingerprint = crate::lan_protocol::fingerprint(&public.0);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = ProxySettings {
            endpoint: listener.local_addr().unwrap().to_string(),
            ..Default::default()
        };
        let proxy = tokio::spawn(async move {
            let connected = [5, 0, 0, 1, 0, 0, 0, 0, 0, 0];
            let (mut stalled, address) = accept_connect(&listener).await;
            stalled.write_all(&connected).await.unwrap();
            let mut stalled = Stream::from(stalled, address);
            assert!(stalled.next().await.unwrap().is_ok());

            let (mut retry, address) = accept_connect(&listener).await;
            retry.write_all(&connected).await.unwrap();
            let mut retry = Stream::from(retry, address);
            crate::lan_protocol::server_handshake_with_identity(&mut retry, &secret, &public)
                .await
                .unwrap();
            match tokio::time::timeout(Duration::from_millis(500), stalled.next())
                .await
                .unwrap()
            {
                None => {}
                Some(Err(error)) if error.kind() == ErrorKind::ConnectionReset => {}
                result => panic!("The stalled LAN handshake should close: {result:?}"),
            }
        });

        let target = Endpoint::parse("192.0.2.100:21118").unwrap();
        let mut route = settings.activate().await.unwrap();
        let (stream, identity) = ActiveProxy::connect_lan(Some(&mut route), &target, 3_000)
            .await
            .unwrap();
        assert!(stream.is_secured());
        assert_eq!(identity.fingerprint, expected_fingerprint);
        proxy.await.unwrap();
    }

    #[tokio::test]
    async fn proxy_authentication_failure_does_not_dial_the_peer_directly() {
        sodiumoxide::init().unwrap();
        let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint::parse(&peer.local_addr().unwrap().to_string()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = ProxySettings {
            endpoint: listener.local_addr().unwrap().to_string(),
            username: "lan".to_owned(),
            encrypted_password: hex::encode(symmetric_crypt(b"test", true).unwrap()),
            ..Default::default()
        };
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut greeting = [0; 4];
            socket.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 2, 0, 2]);
            socket.write_all(&[5, 2]).await.unwrap();
            let mut credentials = [0; 10];
            socket.read_exact(&mut credentials).await.unwrap();
            assert_eq!(&credentials, b"\x01\x03lan\x04test");
            socket.write_all(&[1, 1]).await.unwrap();
        });

        let result = ProxySettings::connect(Some(&settings), &endpoint, 2_000).await;
        assert!(result.is_err());
        server.await.unwrap();
        let accepted = tokio::time::timeout(Duration::from_millis(50), peer.accept()).await;
        assert!(accepted.is_err());
    }

    #[test]
    fn proxy_transport_errors_are_distinct_from_socks_replies() {
        use tokio_socks::Error as SocksError;

        let closed =
            hbb_common::anyhow::Error::from(std::io::Error::from(ErrorKind::UnexpectedEof));
        assert!(is_proxy_transport_error(&closed));
        assert!(!is_proxy_transport_error(
            &std::io::Error::from(ErrorKind::InvalidData).into()
        ));
        for wrapped in [
            SocksError::Io(std::io::Error::from(ErrorKind::ConnectionReset)),
            SocksError::ProxyServerUnreachable,
        ] {
            let error =
                hbb_common::anyhow::Error::from(wrapped).context("SOCKS5 connection failed");
            assert!(is_proxy_transport_error(&error));
        }
        for reply in [SocksError::NetworkUnreachable, SocksError::HostUnreachable] {
            let error = hbb_common::anyhow::Error::from(reply);
            assert!(is_proxy_route_unreachable(&error));
            assert!(!is_proxy_transport_error(&error));
        }
        for reply in [
            SocksError::ConnectionRefused,
            SocksError::ConnectionNotAllowedByRuleset,
            SocksError::PasswordAuthFailure(1),
        ] {
            let error = hbb_common::anyhow::Error::from(reply);
            assert!(!is_proxy_route_unreachable(&error));
            assert!(!is_proxy_transport_error(&error));
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn managed_proxy_waits_for_a_route_after_immediate_refusals() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = ProxySettings {
            endpoint: listener.local_addr().unwrap().to_string(),
            ..Default::default()
        };
        let target = Endpoint::parse("10.50.0.5:21118").unwrap();
        let server = tokio::spawn(async move {
            for reply in [4, 4, 5, 4, 0, 2] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut greeting = [0; 3];
                socket.read_exact(&mut greeting).await.unwrap();
                assert_eq!(greeting, [5, 1, 0]);
                socket.write_all(&[5, 0]).await.unwrap();
                let mut request = [0; 10];
                socket.read_exact(&mut request).await.unwrap();
                assert_eq!(&request[..8], &[5, 1, 0, 1, 10, 50, 0, 5]);
                assert_eq!(u16::from_be_bytes([request[8], request[9]]), 21118);
                socket
                    .write_all(&[5, reply, 0, 1, 127, 0, 0, 1, 0, 0])
                    .await
                    .unwrap();
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(400), listener.accept())
                    .await
                    .is_err()
            );
        });

        let deadline = || tokio::time::Instant::now() + Duration::from_secs(2);
        assert!(settings.connect_easytier(&target, deadline()).await.is_ok());
        let error = settings
            .connect_easytier(&target, deadline())
            .await
            .err()
            .unwrap();
        assert!(matches!(
            error.downcast_ref::<tokio_socks::Error>(),
            Some(tokio_socks::Error::ConnectionNotAllowedByRuleset)
        ));
        server.await.unwrap();
    }
}
