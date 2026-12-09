use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
};

use hbb_common::{
    anyhow::Context,
    config::{Config, DiscoveryPeer, LanPeers, APP_NAME},
    log, toml, ResultType,
};

use crate::config_file;

type DiscoverySnapshot = Option<(PathBuf, Vec<DiscoveryPeer>)>;

static LAST_COMMITTED_DISCOVERY: Mutex<DiscoverySnapshot> = Mutex::new(None);

pub(crate) fn load() -> Vec<DiscoveryPeer> {
    let path = path();
    let mut last = LAST_COMMITTED_DISCOVERY.lock().unwrap();
    load_from(path, &mut last)
}

fn load_from(path: PathBuf, last: &mut DiscoverySnapshot) -> Vec<DiscoveryPeer> {
    match read(&path) {
        Ok(peers) => {
            *last = Some((path, peers.clone()));
            peers
        }
        Err(err) => {
            log::warn!("Could not read LAN discovery cache: {err:#}");
            last.as_ref()
                .filter(|(saved_path, _)| *saved_path == path)
                .map(|(_, peers)| peers.clone())
                .unwrap_or_default()
        }
    }
}

pub(crate) fn update(
    update: impl FnOnce(Vec<DiscoveryPeer>) -> Vec<DiscoveryPeer>,
) -> ResultType<()> {
    let _lock = config_file::lock(&Config::path("lan-peers.lock"))?;
    let path = path();
    // An unreadable cache may still contain devices from earlier scans.
    let peers = update(read(&path)?);
    let cache = LanPeers { peers };
    // Order disk replacements with loads so a delayed read cannot replace a newer snapshot.
    let mut last = LAST_COMMITTED_DISCOVERY.lock().unwrap();
    #[cfg(windows)]
    config_file::replace(&path, toml::to_string_pretty(&cache)?.as_bytes())?;
    #[cfg(not(windows))]
    hbb_common::config::store_path(path.clone(), &cache)?;
    *last = Some((path, cache.peers));
    Ok(())
}

fn path() -> PathBuf {
    let filename = format!("{}_lan_peers.toml", *APP_NAME.read().unwrap());
    Config::path(filename)
}

fn read(path: &Path) -> ResultType<Vec<DiscoveryPeer>> {
    let data = match config_file::read(path) {
        Ok(data) => data,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("Reading {}", path.display())),
    };
    // A damaged cache can be rebuilt from new discovery replies.
    let cache = std::str::from_utf8(&data)
        .context("Invalid UTF-8")
        .and_then(|data| toml::from_str::<LanPeers>(data).context("Invalid TOML"))
        .unwrap_or_else(|err| {
            log::warn!("Could not decode LAN discovery cache: {err:#}");
            LanPeers::default()
        });
    Ok(cache.peers)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{fs, os::windows::fs::OpenOptionsExt};

    #[test]
    fn exclusive_file_handle_keeps_last_discovery_list() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let path = dir.join("lan_peers.toml");
        let cache = LanPeers {
            peers: vec![DiscoveryPeer {
                id: "192.0.2.20:21118".into(),
                endpoint: "192.0.2.20:21118".into(),
                ..Default::default()
            }],
        };
        fs::write(&path, toml::to_string_pretty(&cache).unwrap()).unwrap();
        let mut last = None;
        assert_eq!(load_from(path.clone(), &mut last).len(), 1);

        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let locked = load_from(path.clone(), &mut last);
        drop(handle);
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(locked.len(), 1);
        assert_eq!(locked[0].endpoint, cache.peers[0].endpoint);
        assert!(load_from(path, &mut last).is_empty());
    }
}
