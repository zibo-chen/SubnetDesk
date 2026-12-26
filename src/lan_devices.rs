//! Saved devices are keyed exclusively by their public-key fingerprint.
//! Endpoints and names are mutable attributes, never device identities.
use base::config::keys::OPTION_LAN_DEVICE_ADDRESSES;
use hbb_common::{
    anyhow::{anyhow, bail},
    config::{Config, DiscoveryPeer, LocalConfig, PeerConfig, RecentLanEndpoint},
    lan::Endpoint,
    log, ResultType,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, ErrorKind},
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Mutex,
};

use crate::config_file;

const REGISTRY_FILE: &str = "lan-devices.json";
static LAST_COMMITTED_REGISTRY: Mutex<Option<(PathBuf, Registry)>> = Mutex::new(None);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SavedDevice {
    pub endpoint: String,
    #[serde(default)]
    pub legacy_ids: Vec<String>,
    pub peer: RecentLanEndpoint,
    pub automatic: bool,
    pub source: String,
    pub revision: i64,
    pub manual_since: i64,
    #[serde(rename = "address_changed_at")]
    pub address_observed_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct Registry {
    #[serde(default)]
    devices: BTreeMap<String, SavedDevice>,
    #[serde(default)]
    favorites: Vec<String>,
    #[serde(default)]
    aliases: BTreeMap<String, String>,
}

pub(crate) fn valid_fingerprint(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn normalize_address(value: &str) -> ResultType<String> {
    let endpoint = crate::lan::parse_endpoint(value.trim()).map_err(|_| anyhow!("invalid_address"))?;
    canonical_address(&endpoint)
}

// Old favorites stored bare hosts with the original port. Preserve their owner.
fn legacy_address(value: &str) -> ResultType<String> {
    canonical_address(&Endpoint::parse(value.trim())?)
}

fn canonical_address(endpoint: &Endpoint) -> ResultType<String> {
    let host = endpoint.host();
    let host = if let Ok(ip) = host.parse::<IpAddr>() {
        ip.to_string()
    } else {
        if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            bail!("invalid_address");
        }
        host.to_ascii_lowercase()
    };
    Ok(if host.contains(':') {
        format!("[{host}]:{}", endpoint.port())
    } else {
        format!("{host}:{}", endpoint.port())
    })
}

pub(crate) fn toggle_favorite(id: String) -> ResultType<bool> {
    update_favorite(id, None)
}

pub(crate) fn set_favorite(id: String, favorite: bool) -> ResultType<bool> {
    update_favorite(id, Some(favorite))
}

fn update_favorite(id: String, favorite: Option<bool>) -> ResultType<bool> {
    Registry::access(|registry| registry.update_favorite(id, favorite))
}

#[cfg(test)]
pub(crate) fn favorites() -> ResultType<Vec<String>> {
    Registry::access(|registry| Ok(registry.favorites.clone()))
}

pub(crate) fn favorites_for_ui() -> Vec<String> {
    read_only_registry(&[], hbb_common::get_time()).favorites
}

pub(crate) fn alias(id: &str) -> Option<String> {
    let registry = read_only_registry(&[], hbb_common::get_time());
    let stable_id = if valid_fingerprint(id) {
        Some(id.to_ascii_lowercase())
    } else {
        registry.legacy_owner(id)
    };
    stable_id
        .and_then(|stable_id| registry.aliases.get(&stable_id))
        .or_else(|| registry.aliases.get(id))
        .cloned()
}

pub(crate) fn set_alias(id: &str, alias: String) -> ResultType<()> {
    Registry::access(|registry| {
        let key = if valid_fingerprint(id) {
            id.to_ascii_lowercase()
        } else {
            registry.unique_legacy_owner(id)?.unwrap_or(id).to_owned()
        };
        registry.aliases.insert(key, alias);
        Ok(())
    })
}

pub(crate) fn preserve_legacy_favorites(endpoint: &str, previous_fingerprint: &str) -> ResultType<()> {
    let endpoint = normalize_address(endpoint)?;
    Registry::access(|registry| {
        if registry.favorites.iter().any(|id| {
            !valid_fingerprint(id) && legacy_address(id).ok().as_deref() == Some(&endpoint)
        }) {
            synchronize(registry, &[], hbb_common::get_time(), |address| {
                if address == endpoint {
                    Some(previous_fingerprint.to_owned())
                } else {
                    Config::get_trusted_lan_fingerprint(address)
                }
            });
        }
        Ok(())
    })
}

pub(crate) fn replace_favorites(favorites: Vec<String>) -> ResultType<()> {
    Registry::access(|registry| {
        let mut seen = HashSet::new();
        let previous = &registry.favorites;
        registry.favorites = favorites
            .into_iter()
            .filter_map(|id| {
                if valid_fingerprint(&id) {
                    Some(id.to_ascii_lowercase())
                } else if previous.contains(&id) {
                    Some(id)
                } else {
                    log::warn!("Cannot favorite a device without a fingerprint");
                    None
                }
            })
            .filter(|id| seen.insert(id.clone()))
            .collect();
        Ok(())
    })
}

pub(crate) fn recent() -> ResultType<Vec<RecentLanEndpoint>> {
    Registry::access(|registry| Ok(registry.recent()))
}

pub(crate) fn remove_recent(id: &str) -> ResultType<String> {
    Registry::access(|registry| {
        // Resolve pending favorites and preserve their aliases before the
        // caller deletes the recent device's peer config.
        synchronize(
            registry,
            &[],
            hbb_common::get_time(),
            Config::get_trusted_lan_fingerprint,
        );
        let stable_id = if valid_fingerprint(id) {
            id.to_ascii_lowercase()
        } else {
            registry
                .legacy_owner(id)
                .ok_or_else(|| anyhow!("Could not identify the device to remove"))?
        };
        if !registry.favorites.contains(&stable_id) {
            registry.aliases.insert(stable_id.clone(), String::new());
        }
        if let Some(saved) = registry.devices.get_mut(&stable_id) {
            saved.peer.last_connected_at = 0;
        }
        Ok(stable_id)
    })
}

fn change_favorite(
    favorites: &mut Vec<String>,
    id: String,
    favorite: Option<bool>,
) -> ResultType<bool> {
    let verified = valid_fingerprint(&id);
    let id = if verified {
        id.to_ascii_lowercase()
    } else {
        id
    };
    let matches = |saved: &String| {
        if verified {
            saved.eq_ignore_ascii_case(&id)
        } else {
            saved == &id
        }
    };
    let present = favorites.iter().any(matches);
    let selected = favorite.unwrap_or(!present);
    if !selected {
        favorites.retain(|saved| !matches(saved));
        return Ok(false);
    }
    if present {
        return Ok(true);
    }
    if !verified {
        bail!("unverified_device");
    }
    favorites.push(id);
    Ok(true)
}

impl Registry {
    // Other desktop processes can write preferences using an older LocalConfig
    // snapshot. Keep the device records and their lists in one transaction.
    fn access<T>(action: impl FnOnce(&mut Self) -> ResultType<T>) -> ResultType<T> {
        Self::with_file(|path, mut registry, migrated| {
            let before = registry.clone();
            let value = action(&mut registry)?;
            registry.save_changes(path, &before, migrated)?;
            Ok(value)
        })
    }

    fn with_file<T>(
        action: impl FnOnce(&Path, Self, bool) -> ResultType<T>,
    ) -> ResultType<T> {
        let path = Config::path(REGISTRY_FILE);
        let _lock = config_file::lock(&path.with_extension("lock"))?;
        let (registry, migrated) = Self::load_file(&path)?;
        action(&path, registry, migrated)
    }

    fn load_file(path: &Path) -> ResultType<(Self, bool)> {
        match Self::read_committed(path) {
            Ok(registry) => Ok((registry, false)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok((Self::legacy(), true)),
            Err(error) => Err(error.into()),
        }
    }

    fn read_committed(path: &Path) -> io::Result<Self> {
        // Serialize snapshot updates with file reads and replacements, so a
        // delayed reader can't replace the snapshot of a newer commit.
        let mut last = LAST_COMMITTED_REGISTRY.lock().unwrap();
        let registry = config_file::read(path).and_then(|data| {
            serde_json::from_slice::<Self>(&data)
                .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
        });
        match &registry {
            Ok(registry) => *last = Some((path.to_owned(), registry.clone())),
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    && last
                        .as_ref()
                        .is_some_and(|(saved_path, _)| saved_path == path) =>
            {
                *last = None;
            }
            Err(_) => {}
        }
        registry
    }

    fn save_changes(&self, path: &Path, before: &Self, migrated: bool) -> ResultType<()> {
        if migrated || self != before {
            let data = serde_json::to_vec(self)?;
            let mut last = LAST_COMMITTED_REGISTRY.lock().unwrap();
            config_file::replace(path, &data)?;
            *last = Some((path.to_owned(), self.clone()));
        }
        Ok(())
    }

    fn legacy() -> Self {
        #[derive(Default, Deserialize)]
        struct LegacyAddresses {
            #[serde(default)]
            devices: BTreeMap<String, serde_json::Value>,
        }

        let json = LocalConfig::get_option_from_file(OPTION_LAN_DEVICE_ADDRESSES);
        let old = if json.is_empty() {
            LegacyAddresses::default()
        } else {
            serde_json::from_str::<LegacyAddresses>(&json).unwrap_or_else(|err| {
                log::warn!("Ignoring invalid legacy LAN device addresses: {err}");
                LegacyAddresses::default()
            })
        };
        let mut registry = Self::default();
        for (old_id, value) in old.devices {
            let mut saved = match serde_json::from_value::<SavedDevice>(value) {
                Ok(saved) => saved,
                Err(err) => {
                    log::warn!("Ignoring an invalid legacy LAN device record: {err}");
                    continue;
                }
            };
            if valid_fingerprint(&saved.peer.fingerprint) {
                // The old address cache could outlive the removed recent entry.
                saved.peer.last_connected_at = 0;
                if !valid_fingerprint(&old_id) && !saved.legacy_ids.contains(&old_id) {
                    saved.legacy_ids.push(old_id);
                }
                registry
                    .devices
                    .entry(saved.peer.fingerprint.to_ascii_lowercase())
                    .or_insert(saved);
            }
        }
        registry.with_legacy_recent()
    }

    fn with_legacy_recent(mut self) -> Self {
        let (favorites, recent) = LocalConfig::load_fav_with_recent_lan_endpoints();
        self.favorites = favorites;
        for peer in recent {
            self.register(peer);
        }
        self
    }

    fn recent(&self) -> Vec<RecentLanEndpoint> {
        let mut recent = self
            .devices
            .values()
            .filter(|saved| saved.peer.last_connected_at > 0)
            .map(|saved| saved.peer.clone())
            .collect::<Vec<_>>();
        recent.sort_by_key(|peer| std::cmp::Reverse(peer.last_connected_at));
        recent
    }

    fn legacy_owner(&self, legacy: &str) -> Option<String> {
        self.unique_legacy_owner(legacy).ok().flatten().map(str::to_owned)
    }

    fn unique_legacy_owner(&self, legacy: &str) -> ResultType<Option<&str>> {
        // An exact recorded spelling keeps its owner after an address is reused.
        if let Some(owner) = self.unique_legacy_owner_matching(|id| id == legacy)? {
            return Ok(Some(owner));
        }
        let Ok(endpoint) = legacy_address(legacy) else {
            return Ok(None);
        };
        self.unique_legacy_owner_matching(|id| {
            legacy_address(id).is_ok_and(|address| address == endpoint)
        })
    }

    fn unique_legacy_owner_matching(
        &self,
        matches: impl Fn(&str) -> bool,
    ) -> ResultType<Option<&str>> {
        let mut owners = self
            .devices
            .iter()
            .filter(|(_, saved)| saved.legacy_ids.iter().any(|id| matches(id)));
        let owner = owners.next().map(|(id, _)| id.as_str());
        if owners.next().is_some() {
            bail!("More than one saved device has used this address");
        }
        Ok(owner)
    }

    fn record_legacy_owner(&mut self, legacy: &str, endpoint: &str) -> bool {
        if self
            .devices
            .values()
            .any(|saved| saved.legacy_ids.iter().any(|id| id == legacy))
        {
            return true;
        }
        // A recorded endpoint can have multiple owners. Preserve that ambiguity
        // rather than assigning the favorite to the device that currently uses it.
        let mut owners = self.devices.values_mut().filter(|saved| {
            saved
                .legacy_ids
                .iter()
                .any(|id| legacy_address(id).is_ok_and(|address| address == endpoint))
        });
        let Some(owner) = owners.next() else {
            return false;
        };
        if owners.next().is_none() {
            owner.legacy_ids.push(legacy.to_owned());
        }
        true
    }

    fn update_favorite(&mut self, id: String, favorite: Option<bool>) -> ResultType<bool> {
        // Recognize already-owned legacy favorites even before a list refresh.
        for legacy in self.favorites.clone() {
            if valid_fingerprint(&legacy) {
                continue;
            }
            if let Ok(endpoint) = legacy_address(&legacy) {
                self.record_legacy_owner(&legacy, &endpoint);
            }
        }
        self.normalize_favorites();
        // An open menu can still supply an address after the list migrated it.
        let owner = if valid_fingerprint(&id) {
            None
        } else {
            self.legacy_owner(&id)
        };
        change_favorite(&mut self.favorites, owner.unwrap_or(id), favorite)
    }

    fn normalize_favorites(&mut self) {
        let mut seen = HashSet::new();
        self.favorites = self
            .favorites
            .iter()
            .map(|id| {
                if valid_fingerprint(id) {
                    id.to_ascii_lowercase()
                } else {
                    self.legacy_owner(id).unwrap_or_else(|| id.clone())
                }
            })
            .filter(|id| seen.insert(id.clone()))
            .collect();
    }

    fn id_for_peer(&self, peer: &RecentLanEndpoint) -> Option<String> {
        let id = peer.fingerprint.to_ascii_lowercase();
        (valid_fingerprint(&id) && self.devices.contains_key(&id)).then_some(id)
    }

    fn register(&mut self, mut peer: RecentLanEndpoint) -> Option<String> {
        if !valid_fingerprint(&peer.fingerprint) {
            return None;
        }
        peer.fingerprint = peer.fingerprint.to_ascii_lowercase();
        let id = peer.fingerprint.clone();
        if let Some(saved) = self.devices.get_mut(&id) {
            if peer.last_connected_at > 0 && !saved.legacy_ids.contains(&peer.endpoint) {
                saved.legacy_ids.push(peer.endpoint.clone());
            }
            if peer.last_connected_at >= saved.peer.last_connected_at {
                if peer.hostname.is_empty() {
                    peer.hostname = saved.peer.hostname.clone();
                }
                if peer.platform.is_empty() {
                    peer.platform = saved.peer.platform.clone();
                }
                if peer.device_type.is_empty() {
                    peer.device_type = saved.peer.device_type.clone();
                }
                saved.peer = peer;
            }
            return Some(id);
        }
        let endpoint = normalize_address(&peer.endpoint).ok()?;
        self.devices.insert(
            id.clone(),
            SavedDevice {
                legacy_ids: if peer.last_connected_at > 0 {
                    vec![peer.endpoint.clone()]
                } else {
                    vec![]
                },
                endpoint,
                peer,
                automatic: true,
                source: "saved".to_owned(),
                revision: 0,
                manual_since: 0,
                address_observed_at: 0,
            },
        );
        Some(id)
    }

    fn register_discovered(&mut self, peer: &DiscoveryPeer) {
        self.register(RecentLanEndpoint {
            endpoint: peer.endpoint.clone(),
            fingerprint: peer.fingerprint.clone(),
            hostname: peer.hostname.clone(),
            platform: peer.platform.clone(),
            device_type: peer.device_type.clone(),
            ..Default::default()
        });
    }

    fn take_connection(
        &mut self,
        id: &str,
        peers: &[DiscoveryPeer],
        now: i64,
    ) -> Option<SavedDevice> {
        let id = id.to_ascii_lowercase();
        if let Some(mut saved) = self.devices.remove(&id) {
            // Connection routing must see fresh discovery even before the UI
            // refreshes the registry or while another process holds its lock.
            Self::refresh_discovered_address(&mut saved, peers, now);
            return Some(saved);
        }
        let peer = peers
            .iter()
            .find(|peer| peer.fingerprint.eq_ignore_ascii_case(&id))?;
        self.register_discovered(peer);
        self.devices.remove(&id)
    }

    fn discover(&mut self, peers: &[DiscoveryPeer], now: i64) {
        for saved in self.devices.values_mut() {
            Self::refresh_discovered_address(saved, peers, now);
        }
    }

    fn refresh_discovered_address(saved: &mut SavedDevice, peers: &[DiscoveryPeer], now: i64) {
        if !saved.automatic || !valid_fingerprint(&saved.peer.fingerprint) {
            return;
        }
        let address_known_at = saved
            .manual_since
            .max(saved.address_observed_at)
            .max(saved.peer.last_connected_at);
        let fresh = peers
            .iter()
            .filter(|peer| {
                peer.fingerprint
                    .eq_ignore_ascii_case(&saved.peer.fingerprint)
                    && peer.last_seen > address_known_at
                    && peer.online_state(now) == Some(true)
            })
            .max_by_key(|peer| peer.last_seen);
        if let Some(peer) = fresh {
            if let Ok(endpoint) = normalize_address(&peer.endpoint) {
                // Seeing the same address also supersedes older scans.
                saved.address_observed_at = peer.last_seen;
                if saved.endpoint != endpoint {
                    saved.endpoint = endpoint;
                    saved.source = "discovery".to_owned();
                    saved.revision += 1;
                }
            }
        }
    }

    fn update(
        &mut self,
        id: &str,
        address: &str,
        automatic: bool,
        revision: i64,
        now: i64,
    ) -> ResultType<SavedDevice> {
        let endpoint = normalize_address(address)?;
        let saved = self.devices.get(id).ok_or_else(|| anyhow!("not_found"))?;
        if saved.revision != revision {
            bail!("stale_address");
        }
        // Cached addresses may be reassigned or swapped; identity is never
        // merged or rejected merely because another record has the same IP.
        let previous = saved.clone();
        let saved = self
            .devices
            .get_mut(id)
            .ok_or_else(|| anyhow!("not_found"))?;
        if saved.endpoint != endpoint {
            saved.source = "manual".to_owned();
            saved.address_observed_at = now;
        }
        saved.endpoint = endpoint;
        saved.automatic = automatic;
        saved.manual_since = now;
        saved.revision += 1;
        Ok(previous)
    }
}

fn registry_for_lists(discovered: &[DiscoveryPeer], now: i64) -> Registry {
    let path = Config::path(REGISTRY_FILE);
    let refreshed = (|| {
        let Some(_lock) = config_file::try_lock(&path.with_extension("lock"))? else {
            return Ok(read_only_registry(discovered, now));
        };
        let (mut registry, migrated) = Registry::load_file(&path)?;
        let before = registry.clone();
        synchronize(
            &mut registry,
            discovered,
            now,
            Config::get_trusted_lan_fingerprint,
        );
        if let Err(err) = registry.save_changes(&path, &before, migrated) {
            log::warn!("Could not refresh saved LAN device metadata: {err}");
            return Ok(before);
        }
        Ok::<_, hbb_common::anyhow::Error>(registry)
    })();
    refreshed.unwrap_or_else(|err| {
        log::warn!("Loading LAN device lists: {err}");
        read_only_registry(discovered, now)
    })
}

fn read_only_registry(discovered: &[DiscoveryPeer], now: i64) -> Registry {
    let path = Config::path(REGISTRY_FILE);
    if path.is_absolute() {
        // The writer replaces the whole file atomically. The committed snapshot
        // remains readable when the separate lock file is unavailable.
        match Registry::read_committed(&path) {
            Ok(registry) => return registry,
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                log::warn!("Reading saved LAN devices: {err}");
                // A sharing violation or malformed file can temporarily hide the full list.
                // Prefer the last valid registry over the legacy profile.
                if let Some((_, registry)) = LAST_COMMITTED_REGISTRY
                    .lock()
                    .unwrap()
                    .as_ref()
                    .filter(|(saved_path, _)| saved_path == &path)
                {
                    return registry.clone();
                }
            }
        }
    }
    let mut registry = Registry::legacy();
    synchronize(
        &mut registry,
        discovered,
        now,
        Config::get_trusted_lan_fingerprint,
    );
    registry
}

fn synchronize(
    registry: &mut Registry,
    discovered: &[DiscoveryPeer],
    now: i64,
    trusted_fingerprint: impl Fn(&str) -> Option<String>,
) {
    let recent = registry.recent();
    for legacy in registry.favorites.clone() {
        if valid_fingerprint(&legacy) {
            continue;
        }
        // Only a previously verified endpoint binding can recover a legacy identity.
        // A new advertisement at the same IP is not evidence of its previous owner.
        let endpoint = match legacy_address(&legacy) {
            Ok(value) => value,
            Err(_) => continue,
        };
        // Legacy favorites can omit a default port or use different casing.
        // Check recorded ownership of the equivalent address before current trust.
        if registry.record_legacy_owner(&legacy, &endpoint) {
            continue;
        }
        if let Some(fp) = trusted_fingerprint(&endpoint).filter(|fp| valid_fingerprint(fp)) {
            let peer = recent
                .iter()
                .find(|peer| peer.fingerprint.eq_ignore_ascii_case(&fp))
                .cloned()
                .unwrap_or_else(|| RecentLanEndpoint {
                    endpoint: endpoint.clone(),
                    fingerprint: fp.clone(),
                    ..Default::default()
                });
            if let Some(id) = registry.register(peer) {
                if let Some(saved) = registry.devices.get_mut(&id) {
                    if !saved.legacy_ids.contains(&legacy) {
                        saved.legacy_ids.push(legacy);
                    }
                }
            }
        }
    }
    for peer in discovered {
        registry.register_discovered(peer);
    }
    registry.discover(discovered, now);
    registry.normalize_favorites();
    // Carry pending renames and clear operations over once ownership is known.
    let pending_aliases = registry
        .aliases
        .keys()
        .filter(|key| !valid_fingerprint(key))
        .cloned()
        .collect::<Vec<_>>();
    for legacy in pending_aliases {
        // A rename can outlive its favorite. Resolve equivalent spellings
        // using the verified connection records even after it was unfavorited.
        if let Ok(endpoint) = legacy_address(&legacy) {
            registry.record_legacy_owner(&legacy, &endpoint);
        }
        if let Some(owner) = registry.legacy_owner(&legacy) {
            if let Some(alias) = registry.aliases.remove(&legacy) {
                registry.aliases.entry(owner).or_insert(alias);
            }
        }
    }
    // Session settings can be saved from stale snapshots. Migrate aliases once
    // into the registry, retaining an empty alias when the user clears it.
    for (id, saved) in &registry.devices {
        if registry.aliases.contains_key(id) {
            continue;
        }
        let alias = PeerConfig::load(id).options.remove("alias").or_else(|| {
            saved.legacy_ids.iter().find_map(|legacy| {
                if registry.legacy_owner(legacy).as_deref() != Some(id.as_str()) {
                    return None;
                }
                PeerConfig::load(legacy)
                    .options
                    .remove("alias")
                    .filter(|value| !value.is_empty())
            })
        });
        if let Some(alias) = alias {
            registry.aliases.insert(id.clone(), alias);
        }
    }
}

fn peer_json(
    registry: &Registry,
    id: &str,
    saved: &SavedDevice,
    discovered: &[DiscoveryPeer],
    now: i64,
) -> serde_json::Value {
    let alias = registry
        .aliases
        .get(id)
        .map(String::as_str)
        .unwrap_or_default();
    let presence =
        crate::lan::find_discovered_peer(discovered, &saved.peer.fingerprint, &saved.endpoint)
            .filter(|peer| {
                peer.last_seen >= saved.address_observed_at
                    && (normalize_address(&peer.endpoint).ok().as_deref() == Some(&saved.endpoint)
                        || Endpoint::parse(&saved.endpoint).is_ok_and(|endpoint| {
                            crate::lan::discovery_advertises_alternate_address(peer, &endpoint)
                        }))
            });
    serde_json::json!({
        "id": id, "address": saved.endpoint, "legacy_ids": saved.legacy_ids, "username": saved.peer.username,
        "hostname": saved.peer.hostname, "platform": saved.peer.platform,
        "device_type": presence.map(|p| p.device_type.as_str()).filter(|v| !v.is_empty()).unwrap_or(&saved.peer.device_type),
        "alias": alias, "fingerprint": saved.peer.fingerprint,
        "online": presence.and_then(|p| p.online_state(now)),
        "last_seen": presence.map(|p| p.last_seen).unwrap_or_default(),
        "last_checked": presence.map(|p| p.last_checked).unwrap_or_default(),
        "auto_update_address": saved.automatic, "address_source": saved.source, "address_revision": saved.revision,
    })
}

pub(crate) fn saved_peers(
    favorites_only: bool,
    discovered: &[DiscoveryPeer],
    now: i64,
) -> Vec<serde_json::Value> {
    let registry = registry_for_lists(discovered, now);
    let ids = if favorites_only {
        registry.favorites.clone()
    } else {
        registry
            .recent()
            .iter()
            .filter_map(|peer| registry.id_for_peer(peer))
            .collect()
    };
    let mut seen = HashSet::new();
    ids.into_iter()
        .filter(|id| seen.insert(id.clone()))
        .map(|id| {
            if let Some(saved) = registry.devices.get(&id) {
                let mut json = peer_json(&registry, &id, saved, discovered, now);
                json["legacy_ids"] = serde_json::json!(saved
                    .legacy_ids
                    .iter()
                    .filter(|legacy| registry.legacy_owner(legacy).as_deref() == Some(id.as_str()))
                    .collect::<Vec<_>>());
                return json;
            }
            // Legacy endpoints without a known identity stay pending until connected/discovered.
            let peer = RecentLanEndpoint {
                endpoint: id.clone(),
                ..Default::default()
            };
            let mut json = crate::lan_ui::recent_lan_endpoint_to_map(peer, &[], now);
            if let Some(alias) = registry.aliases.get(&id) {
                json["alias"] = serde_json::json!(alias);
            }
            json
        })
        .collect()
}

pub(crate) fn discovered_peers(
    peers: &[DiscoveryPeer],
    now: i64,
) -> Vec<serde_json::Value> {
    let mut registry = registry_for_lists(peers, now);
    peers
        .iter()
        .map(|peer| {
            let id = peer.fingerprint.to_ascii_lowercase();
            // Keep newly discovered devices selectable even if registration
            // could not be committed. Existing address settings stay intact.
            if !registry.devices.contains_key(&id) {
                registry.register_discovered(peer);
            }
            if let Some(saved) = registry.devices.get(&id) {
                peer_json(&registry, &id, saved, peers, now)
            } else {
                crate::ui_interface::discovery_peer_to_json(peer, now)
            }
        })
        .collect()
}

pub(crate) fn connection(id: &str) -> Option<SavedDevice> {
    if !valid_fingerprint(id) {
        return None;
    }
    let peers = crate::lan::load_discovered_peers();
    let now = hbb_common::get_time();
    read_only_registry(&[], now).take_connection(id, &peers, now)
}

pub(crate) fn connection_records(
    id: &str,
    peers: &[DiscoveryPeer],
) -> (Option<SavedDevice>, Vec<RecentLanEndpoint>) {
    let now = hbb_common::get_time();
    let mut registry = read_only_registry(&[], now);
    let recent = registry.recent();
    let saved = if valid_fingerprint(id) {
        registry.take_connection(id, peers, now)
    } else {
        None
    };
    (saved, recent)
}

pub(crate) fn update_address(
    id: String,
    address: String,
    automatic: bool,
    revision: i64,
) -> String {
    let result = Registry::access(|registry| {
        let previous =
            registry.update(&id, &address, automatic, revision, hbb_common::get_time())?;
        Ok(serde_json::json!({"id": id, "revision": previous.revision + 1, "previous": previous}))
    });
    match result {
        Ok(undo) => serde_json::json!({"undo": undo}).to_string(),
        Err(err) => serde_json::json!({"error": err.to_string()}).to_string(),
    }
}

pub(crate) fn restore_address(token: String) -> String {
    let result = (|| -> ResultType<()> {
        #[derive(Deserialize)]
        struct Undo {
            id: String,
            revision: i64,
            previous: SavedDevice,
        }
        let undo: Undo = serde_json::from_str(&token)?;
        if !valid_fingerprint(&undo.id)
            || !undo
                .previous
                .peer
                .fingerprint
                .eq_ignore_ascii_case(&undo.id)
        {
            bail!("invalid_undo");
        }
        normalize_address(&undo.previous.endpoint)?;
        Registry::access(|registry| {
            let current = registry
                .devices
                .get(&undo.id)
                .ok_or_else(|| anyhow!("not_found"))?;
            if current.revision != undo.revision {
                bail!("stale_address");
            }
            let mut previous = undo.previous;
            previous.revision = undo.revision + 1;
            previous.peer = current.peer.clone();
            previous.legacy_ids = current.legacy_ids.clone();
            registry.devices.insert(undo.id, previous);
            Ok(())
        })
    })();
    result.err().map(|err| err.to_string()).unwrap_or_default()
}

pub(crate) fn remember_connection(id: &str, peer: RecentLanEndpoint) -> ResultType<String> {
    Registry::access(|registry| registry.remember_connection(id, peer))
}

impl Registry {
    fn remember_connection(&mut self, id: &str, mut peer: RecentLanEndpoint) -> ResultType<String> {
        if !valid_fingerprint(&peer.fingerprint) {
            bail!("Invalid device fingerprint");
        }
        peer.fingerprint = peer.fingerprint.to_ascii_lowercase();
        let stable_id = peer.fingerprint.clone();
        let endpoint = normalize_address(&peer.endpoint)?;
        if let Some(saved) = self.devices.get_mut(&stable_id) {
            if !valid_fingerprint(id) && !saved.legacy_ids.iter().any(|legacy| legacy == id) {
                saved.legacy_ids.push(id.to_owned());
            }
            if peer.last_connected_at < saved.peer.last_connected_at {
                return Ok(stable_id);
            }
            // A delayed session may still enter history after the saved address changed.
            if saved.automatic
                && saved.endpoint != endpoint
                && peer.last_connected_at > saved.manual_since
                && peer.last_connected_at >= saved.address_observed_at
            {
                saved.endpoint = endpoint;
                saved.source = "saved".to_owned();
                saved.address_observed_at = peer.last_connected_at;
                saved.revision += 1;
            }
            saved.peer = peer;
        } else {
            self.devices.insert(
                stable_id.clone(),
                SavedDevice {
                    endpoint,
                    legacy_ids: if valid_fingerprint(id) {
                        vec![]
                    } else {
                        vec![id.to_owned()]
                    },
                    peer,
                    automatic: true,
                    source: "saved".to_owned(),
                    revision: 0,
                    manual_since: 0,
                    address_observed_at: 0,
                },
            );
        }
        Ok(stable_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favorite_changes_keep_other_devices_and_allow_legacy_removal() {
        let first = "a".repeat(64);
        let second = "b".repeat(64);
        let legacy = "workstation.lan:21118".to_owned();
        let mut favorites = vec![legacy.clone()];
        assert!(change_favorite(&mut favorites, first.clone(), None).unwrap());
        assert!(change_favorite(&mut favorites, second.clone(), Some(true)).unwrap());
        assert_eq!(
            favorites,
            vec![legacy.clone(), first.clone(), second.clone()]
        );
        assert!(!change_favorite(&mut favorites, first.to_ascii_uppercase(), None).unwrap());
        assert!(!change_favorite(&mut favorites, legacy.clone(), Some(false)).unwrap());
        assert!(change_favorite(&mut favorites, legacy, Some(true)).is_err());
        assert_eq!(favorites, vec![second]);
    }

    #[test]
    fn concurrent_favorites_survive_reopening_the_profile() {
        const PHASE: &str = "SUBNETDESK_TEST_LAN_FAVORITES_PHASE";
        let Some(phase) = std::env::var_os(PHASE) else {
            let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let executable = std::env::current_exe().unwrap();
            let name = "lan_devices::tests::concurrent_favorites_survive_reopening_the_profile";
            for phase in ["write", "read"] {
                let output = std::process::Command::new(&executable)
                    .args(["--exact", name, "--nocapture"])
                    .env("SUBNETDESK_DATA_DIR", &dir)
                    .env(PHASE, phase)
                    .output()
                    .unwrap();
                if !output.status.success() {
                    let _ = std::fs::remove_dir_all(&dir);
                    panic!(
                        "{}{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            }
            std::fs::remove_dir_all(dir).unwrap();
            return;
        };

        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        let first = peer("a", "127.0.0.1:21118");
        let second = peer("b", "127.0.0.1:21119");
        if phase == "write" {
            let simultaneous = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                for device in [&first, &second] {
                    let simultaneous = &simultaneous;
                    scope.spawn(move || {
                        simultaneous.wait();
                        LocalConfig::record_recent_lan_endpoint(
                            &device.endpoint,
                            "test-user",
                            &device.hostname,
                            "Windows",
                            &device.fingerprint,
                            "desktop",
                        )
                        .unwrap();
                        remember_connection(&device.endpoint, device.clone()).unwrap();
                        assert!(set_favorite(device.fingerprint.clone(), true).unwrap());
                        assert!(
                            set_favorite(device.fingerprint.to_ascii_uppercase(), true).unwrap()
                        );
                    });
                }
            });
        }

        let expected = HashSet::from([first.fingerprint, second.fingerprint]);
        for only_favorites in [true, false] {
            let saved = saved_peers(only_favorites, &[], hbb_common::get_time());
            let actual = saved
                .iter()
                .map(|row| row["id"].as_str().unwrap().to_owned())
                .collect::<HashSet<_>>();
            assert_eq!(saved.len(), 2);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn legacy_address_damage_does_not_block_saving_devices() {
        const CASE: &str = "SUBNETDESK_TEST_LEGACY_LAN_ADDRESS_DAMAGE";
        let Ok(case) = std::env::var(CASE) else {
            let executable = std::env::current_exe().unwrap();
            let name = "lan_devices::tests::legacy_address_damage_does_not_block_saving_devices";
            for case in ["malformed-option", "malformed-device"] {
                let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
                for phase in ["migration", "reopen"] {
                    let output = std::process::Command::new(&executable)
                        .args(["--exact", name, "--nocapture"])
                        .env("SUBNETDESK_DATA_DIR", &dir)
                        .env(CASE, case)
                        .output()
                        .unwrap();
                    if !output.status.success() {
                        let _ = fs::remove_dir_all(&dir);
                        panic!(
                            "{case} {phase}: {}{}",
                            String::from_utf8_lossy(&output.stdout),
                            String::from_utf8_lossy(&output.stderr)
                        );
                    }
                }
                fs::remove_dir_all(dir).unwrap();
            }
            return;
        };

        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        let shared_address = "127.0.0.1:21118";
        let pinned_address = "127.0.0.1:21119";
        let first = peer("a", shared_address);
        let second = peer("b", shared_address);
        let newcomer = peer("c", shared_address);
        let only_one_damaged = case == "malformed-device";
        let legacy_option = if only_one_damaged {
            serde_json::json!({
                "devices": {
                    (&first.fingerprint): SavedDevice {
                        endpoint: pinned_address.to_owned(),
                        legacy_ids: vec![shared_address.to_owned()],
                        peer: first.clone(),
                        automatic: false,
                        source: "manual".to_owned(),
                        revision: 1,
                        manual_since: 2,
                        address_observed_at: 2,
                    },
                    (&second.fingerprint): { "endpoint": 42 },
                },
            })
            .to_string()
        } else {
            "{invalid JSON".to_owned()
        };
        let path = Config::path(REGISTRY_FILE);
        if !path.exists() {
            LocalConfig::set_option(
                OPTION_LAN_DEVICE_ADDRESSES.to_owned(),
                legacy_option.clone(),
            );
            for device in [&first, &second] {
                LocalConfig::record_recent_lan_endpoint(
                    &device.endpoint,
                    "test-user",
                    &device.hostname,
                    "Linux",
                    &device.fingerprint,
                    "desktop",
                )
                .unwrap();
            }
            LocalConfig::set_fav(vec![first.fingerprint.clone(), second.fingerprint.clone()]);
            remember_connection(shared_address, newcomer.clone()).unwrap();
            assert!(set_favorite(newcomer.fingerprint.clone(), true).unwrap());
        }
        let registry = Registry::read_committed(&path).unwrap();
        assert_eq!(registry.devices.len(), 3);
        for favorites_only in [true, false] {
            let rows = crate::ui_interface::get_saved_lan_peers(favorites_only);
            assert_eq!(rows.len(), 3);
            for device in [&first, &second, &newcomer] {
                let row = rows
                    .iter()
                    .find(|row| row["id"] == device.fingerprint)
                    .unwrap();
                let pinned = only_one_damaged && device.fingerprint == first.fingerprint;
                let address = if pinned {
                    pinned_address
                } else {
                    shared_address
                };
                assert_eq!(row["address"], address);
                assert_eq!(row["auto_update_address"], !pinned);
                assert_eq!(row["hostname"], device.hostname);
            }
        }
        assert_eq!(
            LocalConfig::get_option_from_file(OPTION_LAN_DEVICE_ADDRESSES),
            legacy_option
        );
    }

    #[test]
    fn lan_lists_and_routes_survive_an_unavailable_registry_lock() {
        const PHASE: &str = "SUBNETDESK_TEST_LAN_REGISTRY_LOCK";
        let Ok(phase) = std::env::var(PHASE) else {
            let executable = std::env::current_exe().unwrap();
            let name = concat!(
                "lan_devices::tests::",
                "lan_lists_and_routes_survive_an_unavailable_registry_lock"
            );
            for phase in ["unusable", "held"] {
                let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
                let output = std::process::Command::new(&executable)
                    .args(["--exact", name, "--nocapture"])
                    .env("SUBNETDESK_DATA_DIR", &dir)
                    .env(PHASE, phase)
                    .output()
                    .unwrap();
                fs::remove_dir_all(dir).unwrap();
                assert!(
                    output.status.success(),
                    "{phase}: {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };

        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        let address = "127.0.0.1:21118";
        let manual_address = "127.0.0.1:21119";
        let refreshed_address = "127.0.0.1:21121";
        let first = peer("a", address);
        let second = peer("b", address);
        let third = peer("c", address);
        for device in [&first, &second] {
            remember_connection(address, device.clone()).unwrap();
            set_favorite(device.fingerprint.clone(), true).unwrap();
        }
        set_alias(&first.fingerprint, "Workstation".to_owned()).unwrap();
        assert!(update_address(
            first.fingerprint.clone(),
            manual_address.to_owned(),
            false,
            0,
        )
        .contains("\"undo\""));

        let now = hbb_common::get_time();
        let mut discovered: Vec<_> = [&first, &second, &third]
            .into_iter()
            .map(|device| {
                let mut observed = DiscoveryPeer::default();
                observed.id = if device.fingerprint == second.fingerprint {
                    refreshed_address.to_owned()
                } else {
                    address.to_owned()
                };
                observed.endpoint = observed.id.clone();
                observed.fingerprint = device.fingerprint.clone();
                observed.mark_seen(now);
                observed
            })
            .collect();
        let mut legacy = DiscoveryPeer::default();
        legacy.id = "127.0.0.1:21120".to_owned();
        legacy.endpoint = legacy.id.clone();
        discovered.push(legacy);
        hbb_common::config::LanPeers::store(&discovered);

        let path = Config::path(REGISTRY_FILE);
        let committed = fs::read(&path).unwrap();
        let lock_path = path.with_extension("lock");
        let lock = if phase == "held" {
            Some(config_file::lock(&lock_path).unwrap())
        } else {
            fs::remove_file(&lock_path).unwrap();
            fs::create_dir(&lock_path).unwrap();
            None
        };

        let (done, result) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let found = crate::ui_interface::get_lan_peers();
            let favorites = crate::ui_interface::get_saved_lan_peers(true);
            let favorite_ids = crate::ui_interface::get_fav();
            let routes = [&first, &second, &third].map(|device| {
                assert!(connection(&device.fingerprint).is_some());
                crate::lan::connection_candidates(&device.fingerprint)
            });
            let missing = "d".repeat(64);
            assert!(connection(&missing).is_none());
            let unavailable = crate::lan::connection_candidates(&missing);
            assert_eq!(unavailable.fingerprint.as_deref(), Some(missing.as_str()));
            assert!(unavailable.addresses.is_empty());
            assert!(!unavailable.allow_discovery);
            assert!(crate::lan::connection_candidates(address).allow_discovery);
            done.send((found, favorites, favorite_ids, routes)).unwrap();
        });
        let response = result.recv_timeout(std::time::Duration::from_secs(3));
        drop(lock);
        let (found, favorites, favorite_ids, routes) =
            response.expect("LAN list and route reads should finish while the registry lock is unavailable");
        reader.join().unwrap();
        let ids = ["a".repeat(64), "b".repeat(64), "c".repeat(64)];
        assert_eq!(found.len(), 4);
        for id in &ids {
            assert_eq!(found.iter().filter(|row| row["id"] == *id).count(), 1);
        }
        assert!(found.iter().any(|row| row["id"] == "127.0.0.1:21120"));
        let manual = found.iter().find(|row| row["id"] == ids[0]).unwrap();
        assert_eq!(manual["alias"], "Workstation");
        assert_eq!(manual["address"], manual_address);
        assert_eq!(favorites.len(), 2);
        assert_eq!(favorite_ids, ids[..2]);
        let expected: [&[&str]; 3] = [&[manual_address], &[refreshed_address, address], &[address]];
        for (index, route) in routes.iter().enumerate() {
            assert_eq!(route.fingerprint.as_deref(), Some(ids[index].as_str()));
            assert_eq!(route.addresses, expected[index]);
            assert_eq!(route.allow_discovery, index != 0);
        }
        assert_eq!(fs::read(path).unwrap(), committed);
    }

    #[test]
    fn another_process_saving_its_preferences_does_not_erase_saved_devices() {
        const PHASE: &str = "SUBNETDESK_TEST_STALE_LAN_PROFILE";
        let Some(phase) = std::env::var_os(PHASE) else {
            use std::io::{BufRead, BufReader, Read};
            use std::process::{Command, Stdio};
            let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let executable = std::env::current_exe().unwrap();
            let name = concat!(
                "lan_devices::tests::",
                "another_process_saving_its_preferences_does_not_erase_saved_devices"
            );
            let child = |phase: &str| {
                let mut command = Command::new(&executable);
                command
                    .args(["--exact", name, "--nocapture"])
                    .env("SUBNETDESK_DATA_DIR", &dir)
                    .env(PHASE, phase);
                command
            };
            let mut stale = child("stale")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let stdin = stale.stdin.take().unwrap();
            let mut output = BufReader::new(stale.stdout.take().unwrap());
            assert!(output
                .by_ref()
                .lines()
                .any(|line| line.unwrap().trim() == "profile-loaded"));
            let written = child("write").output().unwrap();
            drop(stdin);
            let stale_status = stale.wait().unwrap();
            let checked = child("read").output().unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            assert!(
                written.status.success(),
                "{}",
                String::from_utf8_lossy(&written.stdout)
            );
            assert!(stale_status.success());
            assert!(
                checked.status.success(),
                "{}{}",
                String::from_utf8_lossy(&checked.stdout),
                String::from_utf8_lossy(&checked.stderr)
            );
            return;
        };
        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        let devices = [peer("a", "127.0.0.1:21118"), peer("b", "127.0.0.1:21119")];
        if phase == "stale" {
            use std::io::{Read, Write};
            assert!(LocalConfig::get_fav().is_empty());
            let mut session_config = PeerConfig::load(&devices[1].fingerprint);
            println!("profile-loaded");
            std::io::stdout().flush().unwrap();
            std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
            LocalConfig::set_remote_id("192.0.2.1:21118");
            session_config
                .options
                .insert("view-style".to_owned(), "original".to_owned());
            session_config.store(&devices[1].fingerprint);
            return;
        }

        if phase == "write" {
            let mut previous = PeerConfig::load(&devices[0].endpoint);
            previous
                .options
                .insert("alias".to_owned(), "Older device name".to_owned());
            previous.store(&devices[0].endpoint);
            crate::ui_interface::set_peer_option(
                devices[1].fingerprint.to_ascii_uppercase(),
                "alias".to_owned(),
                "Renamed device".to_owned(),
            );
            for device in devices {
                LocalConfig::record_recent_lan_endpoint(
                    &device.endpoint,
                    "test-user",
                    &device.hostname,
                    "Windows",
                    &device.fingerprint,
                    "desktop",
                )
                .unwrap();
                remember_connection(&device.endpoint, device.clone()).unwrap();
                set_favorite(device.fingerprint, true).unwrap();
            }
            return;
        }
        let (old_favorites, old_recent) = LocalConfig::load_fav_with_recent_lan_endpoints();
        assert!(old_favorites.is_empty() && old_recent.is_empty());
        let expected: HashSet<_> = devices
            .iter()
            .map(|peer| peer.fingerprint.as_str())
            .collect();

        // A menu may still hold the old address after the registry migrates
        // the corresponding favorite to its verified device ID.
        let first = &devices[0];
        assert!(!set_favorite(first.endpoint.clone(), false).unwrap());
        assert_eq!(favorites().unwrap(), vec![devices[1].fingerprint.clone()]);
        assert!(toggle_favorite(first.endpoint.clone()).unwrap());
        assert_eq!(
            favorites().unwrap(),
            vec![devices[1].fingerprint.clone(), first.fingerprint.clone()]
        );

        let mut second = devices[1].clone();
        second.endpoint = devices[0].endpoint.clone();
        remember_connection(&second.fingerprint, second.clone()).unwrap();
        let cover = |favorites| {
            crate::ui_interface::get_saved_lan_peers(favorites)
                .into_iter()
                .map(|peer| {
                    assert_eq!(peer["address"], devices[0].endpoint);
                    if peer["id"] == second.fingerprint {
                        assert_eq!(peer["alias"], "Renamed device");
                    } else {
                        assert_eq!(peer["alias"], "Older device name");
                    }
                    peer["id"].as_str().unwrap().to_owned()
                })
                .collect::<HashSet<_>>()
        };
        assert_eq!(
            cover(true)
                .iter()
                .map(String::as_str)
                .collect::<HashSet<_>>(),
            expected
        );
        assert_eq!(
            cover(false)
                .iter()
                .map(String::as_str)
                .collect::<HashSet<_>>(),
            expected
        );

        // A discovery refresh may be unable to write while the saved registry
        // remains readable. Falling back to the old profile would hide a device.
        LocalConfig::set_fav(vec![first.endpoint.clone()]);
        LocalConfig::record_recent_lan_endpoint(
            &first.endpoint,
            "test-user",
            &first.hostname,
            "Windows",
            &first.fingerprint,
            "desktop",
        )
        .unwrap();
        hbb_common::config::LanPeers::store(&[discovered(
            "a",
            "127.0.0.1:21121",
            hbb_common::get_time(),
        )]);
        let blocked_write = Config::path("lan-devices.json").with_extension("tmp");
        fs::create_dir(&blocked_write).unwrap();
        assert!(set_favorite(first.fingerprint.clone(), false).is_err());
        #[cfg(feature = "flutter")]
        assert!(crate::flutter_ffi::main_set_peer_alias(
            second.fingerprint.clone(),
            "Rejected rename".to_owned(),
        )
        .is_err());
        for only_favorites in [true, false] {
            let saved = crate::ui_interface::get_saved_lan_peers(only_favorites);
            assert_eq!(saved.len(), 2, "only_favorites={only_favorites}: {saved:?}");
            assert_eq!(
                cover(only_favorites)
                    .iter()
                    .map(String::as_str)
                    .collect::<HashSet<_>>(),
                expected
            );
        }
        fs::remove_dir(blocked_write).unwrap();
        hbb_common::config::LanPeers::store(&[]);

        // The lock can be unavailable even though the last committed version
        // is still readable. The legacy config contains only the first device.
        let registry_path = Config::path("lan-devices.json");
        let lock_path = registry_path.with_extension("lock");
        fs::remove_file(&lock_path).unwrap();
        fs::create_dir(&lock_path).unwrap();
        assert_eq!(cover(true).len(), 2, "locked registry hid a favorite");
        assert_eq!(cover(false).len(), 2, "locked registry hid a recent device");
        assert_eq!(crate::ui_interface::get_fav().len(), 2);
        assert!(set_favorite(first.fingerprint.clone(), false).is_err());

        #[cfg(windows)]
        let cover_while_file_is_shared_exclusively = |favorites| {
            use std::{os::windows::fs::OpenOptionsExt, thread, time::Duration};
            let handle = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&registry_path)
                .unwrap();
            let rows = thread::scope(|scope| {
                scope.spawn(move || {
                    thread::sleep(Duration::from_millis(100));
                    drop(handle);
                });
                cover(favorites)
            });
            assert_eq!(rows.len(), 2, "sharing violation hid a committed device");
        };
        #[cfg(windows)]
        cover_while_file_is_shared_exclusively(true);
        fs::remove_dir(&lock_path).unwrap();
        #[cfg(windows)]
        cover_while_file_is_shared_exclusively(false);

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let handle = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&registry_path)
                .unwrap();
            assert_eq!(
                cover(false).len(),
                2,
                "unreadable registry hid a recent device"
            );
            assert_eq!(cover(true).len(), 2, "unreadable registry hid a favorite");
            assert_eq!(crate::ui_interface::get_fav().len(), 2);
            drop(handle);
        }

        let committed = fs::read(&registry_path).unwrap();
        let corrupt = b"invalid JSON";
        fs::write(&registry_path, corrupt).unwrap();
        for only_favorites in [true, false] {
            assert_eq!(
                crate::ui_interface::get_saved_lan_peers(only_favorites).len(),
                2,
                "a damaged registry hid a previously loaded device"
            );
        }
        assert_eq!(cover(true).len(), 2);
        assert!(set_favorite(first.fingerprint.clone(), false).is_err());
        assert_eq!(fs::read(&registry_path).unwrap(), corrupt);

        // A fresh reader still falls back to the legacy profile. Keep both
        // recorded fingerprints distinct and leave the address-only favorite pending.
        *LAST_COMMITTED_REGISTRY.lock().unwrap() = None;
        LocalConfig::record_recent_lan_endpoint(
            &second.endpoint,
            "test-user",
            &second.hostname,
            "Windows",
            &second.fingerprint,
            "desktop",
        )
        .unwrap();
        let favorites = vec![
            first.fingerprint.clone(),
            second.fingerprint.clone(),
            first.endpoint.clone(),
        ];
        LocalConfig::set_fav(favorites.clone());
        let recent_cards = crate::ui_interface::get_saved_lan_peers(false);
        assert_eq!(recent_cards.len(), 2);
        assert_eq!(
            recent_cards
                .iter()
                .map(|peer| peer["id"].as_str().unwrap())
                .collect::<HashSet<_>>(),
            expected
        );
        assert!(recent_cards
            .iter()
            .all(|peer| peer["address"] == first.endpoint));
        let favorite_cards = crate::ui_interface::get_saved_lan_peers(true);
        assert_eq!(
            favorite_cards
                .iter()
                .map(|peer| peer["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            favorites.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(favorite_cards[2]["fingerprint"], "");
        assert_eq!(crate::ui_interface::get_fav(), favorites);
        assert_eq!(fs::read(&registry_path).unwrap(), corrupt);
        fs::write(&registry_path, committed).unwrap();

        assert_eq!(
            crate::ui_interface::get_peer_option(
                second.fingerprint.to_ascii_uppercase(),
                "alias".to_owned(),
            ),
            "Renamed device"
        );

        // An old menu still holds the original device's address. Another
        // device now connects there, so deleting by endpoint would hide both.
        LocalConfig::record_recent_lan_endpoint(
            &second.endpoint,
            "test-user",
            &second.hostname,
            "Windows",
            &second.fingerprint,
            "desktop",
        )
        .unwrap();
        crate::ui_interface::remove_saved_peer(&first.endpoint).unwrap();
        assert_eq!(
            crate::ui_interface::get_saved_lan_peers(false)
                .iter()
                .map(|peer| peer["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![second.fingerprint.as_str()]
        );
        let legacy_recent = LocalConfig::get_recent_lan_endpoints();
        assert_eq!(legacy_recent.len(), 1);
        assert_eq!(legacy_recent[0].fingerprint, second.fingerprint);
        assert_eq!(cover(true).len(), 2);
        remember_connection(&first.fingerprint, first.clone()).unwrap();
        remember_connection(&first.endpoint, second.clone()).unwrap();
        assert!(crate::ui_interface::remove_saved_peer(&first.endpoint).is_err());
        assert_eq!(cover(false).len(), 2);

        #[cfg(feature = "flutter")]
        crate::flutter_ffi::main_remove_peer(second.fingerprint.to_ascii_uppercase()).unwrap();
        #[cfg(not(feature = "flutter"))]
        crate::ui_interface::remove_saved_peer(&second.fingerprint.to_ascii_uppercase()).unwrap();
        assert_eq!(
            crate::ui_interface::get_saved_lan_peers(false)
                .iter()
                .map(|peer| peer["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![devices[0].fingerprint.as_str()]
        );
        assert_eq!(
            cover(true)
                .iter()
                .map(String::as_str)
                .collect::<HashSet<_>>(),
            expected
        );
        #[cfg(feature = "flutter")]
        {
            crate::flutter_ffi::main_set_peer_alias(
                second.fingerprint.clone(),
                "Retried rename".to_owned(),
            )
            .unwrap();
            assert_eq!(
                alias(&second.fingerprint).as_deref(),
                Some("Retried rename")
            );
        }
        crate::ui_interface::set_peer_option(
            second.fingerprint.clone(),
            "alias".to_owned(),
            String::new(),
        );
        let mut stale = PeerConfig::load(&second.fingerprint);
        stale
            .options
            .insert("alias".to_owned(), "Old alias from a session".to_owned());
        stale.store(&second.fingerprint);
        assert!(crate::ui_interface::get_peer_option(
            second.fingerprint.clone(),
            "alias".to_owned(),
        ).is_empty());
        assert!(crate::ui_interface::get_saved_lan_peers(true)
            .iter()
            .any(|peer| peer["id"] == second.fingerprint && peer["alias"] == ""));
    }

    #[test]
    fn pending_favorite_aliases_survive_a_stale_peer_config_and_reopening() {
        const PHASE: &str = "SUBNETDESK_TEST_PENDING_FAVORITE_ALIASES";
        let Ok(phase) = std::env::var(PHASE) else {
            let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let executable = std::env::current_exe().unwrap();
            let results = ["write", "reopen"].map(|phase| {
                std::process::Command::new(&executable)
                    .args([
                        "--exact",
                        "lan_devices::tests::pending_favorite_aliases_survive_a_stale_peer_config_and_reopening",
                    ])
                    .env("SUBNETDESK_DATA_DIR", &dir)
                    .env(PHASE, phase)
                    .output()
                    .unwrap()
            });
            fs::remove_dir_all(dir).unwrap();
            for output in results {
                assert!(
                    output.status.success(),
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };

        hbb_common::app_paths::initialize("SubnetDesk", "com.zibochen").unwrap();
        let addresses = ["127.0.0.1:21118", "127.0.0.1:21119"];
        let names = ["Renamed workstation", ""];
        let legacy = "WORKSTATION.LAN";
        let renamed = "Spare workstation";
        if phase == "write" {
            LocalConfig::set_fav(
                addresses
                    .into_iter()
                    .chain([legacy])
                    .map(str::to_owned)
                    .collect(),
            );
            for (address, name) in addresses.into_iter().zip(names) {
                let mut stale = PeerConfig::load(address);
                stale
                    .options
                    .insert("alias".to_owned(), "Old name".to_owned());
                stale.store(address);
                crate::ui_interface::set_peer_alias(address.to_owned(), name.to_owned()).unwrap();
                stale
                    .options
                    .insert("view-style".to_owned(), "original".to_owned());
                stale.store(address);
            }
            crate::ui_interface::set_peer_alias(legacy.to_owned(), renamed.to_owned()).unwrap();
            return;
        }

        let pending = crate::ui_interface::get_saved_lan_peers(true);
        assert_eq!(pending.len(), 3);
        for ((card, address), name) in pending.iter().zip(addresses).zip(names) {
            assert_eq!(card["id"], address);
            assert_eq!(card["alias"], name);
            assert_eq!(
                crate::ui_interface::get_peer_option(address.to_owned(), "alias".to_owned()),
                name
            );
        }
        assert_eq!(pending[2]["alias"], renamed);
        assert!(!set_favorite(legacy.to_owned(), false).unwrap());

        let devices = [peer("a", addresses[0]), peer("b", addresses[1])];
        for device in &devices {
            remember_connection(&device.endpoint, device.clone()).unwrap();
        }
        let saved = crate::ui_interface::get_saved_lan_peers(true);
        assert_eq!(saved.len(), 2);
        for ((card, device), name) in saved.iter().zip(&devices).zip(names) {
            assert_eq!(card["id"], device.fingerprint);
            assert_eq!(card["alias"], name);
            assert_eq!(alias(&device.fingerprint).as_deref(), Some(name));
        }
        let spare = peer("c", "workstation.lan:21118");
        remember_connection(&spare.endpoint, spare.clone()).unwrap();
        let recent_cards = crate::ui_interface::get_saved_lan_peers(false);
        assert_eq!(recent_cards.len(), 3);
        let spare_card = recent_cards
            .iter()
            .find(|card| card["id"] == spare.fingerprint)
            .unwrap();
        assert_eq!(spare_card["address"], spare.endpoint);
        assert_eq!(spare_card["alias"], renamed);
        assert_eq!(crate::ui_interface::get_saved_lan_peers(true), saved);

        // A menu can retain a differently spelled address after migration.
        let stale_address = "Workstation.LAN";
        let new_name = "Renamed spare workstation";
        crate::ui_interface::set_peer_alias(stale_address.to_owned(), new_name.to_owned()).unwrap();
        assert_eq!(alias(&spare.fingerprint).as_deref(), Some(new_name));
        assert!(set_favorite(stale_address.to_owned(), true).unwrap());
        let updated = crate::ui_interface::get_saved_lan_peers(true);
        assert_eq!(&updated[..2], &saved);
        assert_eq!(updated[2]["id"], spare.fingerprint);
        assert_eq!(updated[2]["alias"], new_name);
        assert!(!set_favorite(stale_address.to_owned(), false).unwrap());
        assert_eq!(crate::ui_interface::get_saved_lan_peers(true), saved);

        // A connection can verify a legacy favorite before the lists refresh.
        for (legacy, device, name, old_profile) in [
            (
                "LAPTOP.LAN",
                peer("d", "laptop.lan:21118"),
                "Office laptop",
                false,
            ),
            (
                "DESKTOP.LAN",
                peer("e", "desktop.lan:21118"),
                "Office desktop",
                true,
            ),
        ] {
            Registry::access(|registry| {
                registry.favorites.push(legacy.to_owned());
                Ok(())
            })
            .unwrap();
            remember_connection(&device.endpoint, device.clone()).unwrap();
            if old_profile {
                let mut config = PeerConfig::load(&device.fingerprint);
                config.options.insert("alias".to_owned(), name.to_owned());
                config.store(&device.fingerprint);
            } else {
                crate::ui_interface::set_peer_alias(device.fingerprint.clone(), name.to_owned())
                    .unwrap();
            }
            crate::ui_interface::remove_saved_peer(&device.fingerprint).unwrap();
            assert_eq!(alias(&device.fingerprint).as_deref(), Some(name));
        }
        assert_eq!(recent().unwrap().len(), 3);
        let favorites = crate::ui_interface::get_saved_lan_peers(true);
        assert_eq!(favorites.len(), 4);
        assert_eq!(favorites[2]["id"], "d".repeat(64));
        assert_eq!(favorites[2]["alias"], "Office laptop");
        assert_eq!(favorites[3]["id"], "e".repeat(64));
        assert_eq!(favorites[3]["alias"], "Office desktop");
    }

    fn peer(fp: &str, endpoint: &str) -> RecentLanEndpoint {
        RecentLanEndpoint {
            fingerprint: fp.repeat(64),
            endpoint: endpoint.to_owned(),
            hostname: "old name".to_owned(),
            last_connected_at: 1,
            ..Default::default()
        }
    }
    fn discovered(fp: &str, endpoint: &str, now: i64) -> DiscoveryPeer {
        let mut peer = DiscoveryPeer {
            fingerprint: fp.repeat(64),
            endpoint: endpoint.to_owned(),
            ..Default::default()
        };
        peer.mark_seen(now);
        peer
    }
    #[test]
    fn fingerprint_is_the_only_record_key_when_names_and_addresses_change() {
        let mut registry = Registry::default();
        let id = registry.register(peer("a", "10.0.0.1:21118")).unwrap();
        let mut next = peer("a", "10.0.0.2:21118");
        next.hostname = "new name".to_owned();
        assert_eq!(registry.register(next).as_deref(), Some(id.as_str()));
        assert_eq!(registry.devices.len(), 1);
        assert_eq!(id, "a".repeat(64));
        assert_eq!(registry.devices[&id].legacy_ids.len(), 2);
        let serialized = serde_json::to_string(&registry).unwrap();
        let loaded: Registry = serde_json::from_str(&serialized).unwrap();
        assert_eq!(registry, loaded);
    }
    #[test]
    fn different_fingerprints_are_never_merged_by_ip_or_name() {
        let mut registry = Registry::default();
        registry.register(peer("a", "10.0.0.1:21118"));
        registry.register(peer("b", "10.0.0.1:21118"));
        assert_eq!(registry.devices.len(), 2);
        assert_eq!(registry.legacy_owner("10.0.0.1:21118"), None);
        assert!(registry
            .register(RecentLanEndpoint {
                endpoint: "unverified.local".into(),
                ..Default::default()
            })
            .is_none());
        assert!(registry.devices.keys().all(|key| valid_fingerprint(key)));
    }

    #[test]
    fn a_favorite_action_cannot_choose_between_devices_with_the_same_legacy_address() {
        let mut registry = Registry::default();
        let endpoint = "10.0.0.1:21118";
        let first = registry.register(peer("a", endpoint)).unwrap();
        let second = registry.register(peer("b", endpoint)).unwrap();
        registry.favorites = vec![first.clone(), second.clone(), endpoint.to_owned()];

        assert!(!registry
            .update_favorite(endpoint.to_owned(), Some(false))
            .unwrap());
        assert_eq!(registry.favorites, vec![first, second]);
        assert!(registry.update_favorite(endpoint.to_owned(), None).is_err());
        assert_eq!(registry.favorites.len(), 2);
    }

    #[test]
    fn toggling_a_verified_favorite_removes_its_legacy_entry_before_list_refresh() {
        for legacy in ["workstation.lan:21118", "WORKSTATION.LAN"] {
            let mut registry = Registry::default();
            let first = registry.register(peer("a", "workstation.lan:21118")).unwrap();
            let second = registry.register(peer("b", "workstation.lan:22118")).unwrap();
            registry.favorites = vec![legacy.to_owned(), second.clone()];

            assert!(!registry.update_favorite(first.clone(), None).unwrap());
            synchronize(&mut registry, &[], 100_000, |_| Some(first.clone()));

            assert_eq!(registry.favorites, [second]);
            assert_eq!(registry.recent().len(), 2);
        }
    }

    #[test]
    fn discovery_does_not_claim_legacy_address_ownership() {
        let mut registry = Registry::default();
        let mut advertisement = peer("a", "10.0.0.1:21118");
        advertisement.last_connected_at = 0;
        registry.register(advertisement);
        assert_eq!(registry.legacy_owner("10.0.0.1:21118"), None);
        registry.register(peer("b", "10.0.0.1:21118"));
        assert_eq!(
            registry.legacy_owner("10.0.0.1:21118"),
            Some("b".repeat(64))
        );
        assert_eq!(registry.devices.len(), 2);
    }

    #[test]
    fn legacy_favorite_uses_the_recorded_owner_of_an_equivalent_address() {
        let mut registry = Registry::default();
        let first = registry.register(peer("a", "workstation.lan:21118")).unwrap();
        let second = registry.register(peer("b", "workstation.lan:22118")).unwrap();
        registry.favorites = vec!["WORKSTATION.LAN".to_owned(), second.clone()];

        synchronize(&mut registry, &[], 100_000, |endpoint| {
            assert_eq!(endpoint, "workstation.lan:21118");
            Some(second.clone())
        });

        assert_eq!(registry.favorites, [first.clone(), second]);
        assert_eq!(registry.legacy_owner("WORKSTATION.LAN"), Some(first));
    }

    #[test]
    fn legacy_favorite_stays_pending_when_equivalent_addresses_have_two_owners() {
        let mut registry = Registry::default();
        registry.register(peer("a", "workstation.lan:21118")).unwrap();
        let second = registry.register(peer("b", "workstation.lan:21118")).unwrap();
        let legacy = "WORKSTATION.LAN".to_owned();
        registry.favorites = vec![legacy.clone(), second.clone()];

        synchronize(&mut registry, &[], 100_000, |_| Some(second.clone()));

        assert_eq!(registry.favorites, [legacy.clone(), second]);
        assert_eq!(registry.legacy_owner(&legacy), None);
        assert!(registry.unique_legacy_owner("Workstation.LAN").is_err());
    }

    #[test]
    fn a_favorite_with_a_fingerprint_can_use_discovery_before_a_connection() {
        let mut registry = Registry::default();
        let now = 100_000;
        let peer = discovered("a", "workstation.lan:21118", now);
        registry.favorites.push(peer.fingerprint.clone());
        synchronize(&mut registry, std::slice::from_ref(&peer), now, |_| None);

        let id = &registry.favorites[0];
        let card = peer_json(&registry, id, &registry.devices[id], &[peer], now);
        assert_eq!(card["id"], "a".repeat(64));
        assert_eq!(card["address"], "workstation.lan:21118");
        assert_eq!(card["online"], true);
        assert!(registry.recent().is_empty());
    }

    #[test]
    fn a_favorite_is_reachable_on_an_advertised_alternate_address() {
        let mut registry = Registry::default();
        let address = "10.0.0.2:21118";
        let id = registry.register(peer("a", "10.0.0.1:21118")).unwrap();
        registry.favorites.push(id.clone());
        registry.update(&id, address, false, 0, 100_000).unwrap();
        let mut alternate = discovered("a", "10.0.0.3:21118", 101_000);
        alternate.ip_mac.insert("10.0.0.2".into(), String::new());
        let card = |peer| peer_json(&registry, &id, &registry.devices[&id], &[peer], 101_001);
        let matching = card(alternate.clone());
        assert_eq!(matching["online"], true);
        assert_eq!(matching["address"], address);

        let mut stale = alternate.clone();
        stale.mark_seen(99_999);
        assert!(card(stale)["online"].is_null());

        let mut wrong_port = alternate.clone();
        wrong_port.endpoint = "10.0.0.3:21119".to_owned();
        assert!(card(wrong_port)["online"].is_null());

        alternate.fingerprint = "b".repeat(64);
        assert!(card(alternate)["online"].is_null());
    }

    #[test]
    fn manual_updates_preserve_identity_and_require_a_fresh_scan_to_replace_them() {
        let mut registry = Registry::default();
        let id = registry.register(peer("a", "10.0.0.1:21118")).unwrap();
        let previous = registry.update(&id, "10.0.0.2", true, 0, 100_000).unwrap();
        assert_eq!(previous.endpoint, "10.0.0.1:21118");
        registry.discover(&[discovered("a", "10.0.0.1:21118", 99_999)], 100_000);
        assert_eq!(registry.devices[&id].endpoint, "10.0.0.2:22118");
        registry.discover(&[discovered("a", "10.0.0.3:21118", 101_000)], 101_000);
        assert_eq!(registry.devices[&id].endpoint, "10.0.0.3:21118");
        assert_eq!(registry.devices[&id].source, "discovery");
        assert!(registry
            .update(&id, "10.0.0.4", true, 1, 102_000)
            .unwrap_err()
            .to_string()
            .contains("stale_address"));
    }
    #[test]
    fn pinned_addresses_ignore_mdns_and_other_devices_cannot_redirect_a_record() {
        let mut registry = Registry::default();
        let id = registry.register(peer("a", "10.0.0.1:21118")).unwrap();
        registry.update(&id, "10.0.0.2", false, 0, 100_000).unwrap();
        registry.discover(&[discovered("a", "10.0.0.3:21118", 101_000)], 101_000);
        assert_eq!(registry.devices[&id].endpoint, "10.0.0.2:22118");
        registry.update(&id, "10.0.0.2", true, 1, 102_000).unwrap();
        registry.discover(&[discovered("b", "10.0.0.4:21118", 103_000)], 103_000);
        assert_eq!(registry.devices[&id].endpoint, "10.0.0.2:22118");
    }

    #[test]
    fn a_later_connection_does_not_overwrite_a_pinned_address() {
        let mut registry = Registry::default();
        let previous = peer("a", "10.0.0.1:21118");
        let id = registry.register(previous.clone()).unwrap();
        registry.update(&id, "10.0.0.2", false, 0, 100_000).unwrap();
        let pinned = registry.devices[&id].clone();
        let mut connected = previous;
        connected.last_connected_at = 101_000;
        registry
            .remember_connection(&connected.endpoint, connected.clone())
            .unwrap();
        let saved = &registry.devices[&id];
        assert_eq!(saved.peer, connected);
        assert_eq!(saved.endpoint, pinned.endpoint);
        assert_eq!(saved.revision, pinned.revision);
        assert_eq!(saved.address_observed_at, pinned.address_observed_at);
        assert!(!saved.automatic);
    }

    #[test]
    fn saved_address_ignores_discovery_older_than_the_current_address() {
        let mut registry = Registry::default();
        let old = "10.0.0.1:21118";
        let mut connected = peer("a", "10.0.0.2:21118");
        let id = registry.register(peer("a", old)).unwrap();
        registry.favorites.push(id.clone());
        connected.last_connected_at = 100_000;
        registry.remember_connection(old, connected).unwrap();

        let stale = discovered("a", old, 99_999);
        synchronize(&mut registry, std::slice::from_ref(&stale), 100_000, |_| None);
        assert_eq!(registry.devices[&id].endpoint, "10.0.0.2:21118");
        assert_eq!(registry.devices[&id].revision, 1);

        let fresh = discovered("a", "10.0.0.3:21118", 101_000);
        registry.discover(std::slice::from_ref(&fresh), 101_000);
        registry.discover(&[discovered("a", old, 100_500)], 101_001);
        assert_eq!(registry.devices[&id].endpoint, fresh.endpoint);
        assert_eq!(registry.devices[&id].revision, 2);

        let mut delayed = peer("a", old);
        delayed.last_connected_at = 100_750;
        registry.remember_connection(old, delayed.clone()).unwrap();
        assert_eq!(registry.devices[&id].endpoint, fresh.endpoint);
        assert_eq!(registry.devices[&id].revision, 2);
        assert_eq!(registry.recent(), [delayed]);
        assert_eq!(registry.favorites, [id]);
    }

    #[test]
    fn delayed_connection_cannot_overwrite_newer_recent_metadata() {
        let mut registry = Registry::default();
        let mut newer = peer("a", "10.0.0.2:21118");
        newer.last_connected_at = 101_000;
        newer.hostname = "new hostname".to_owned();
        let id = registry
            .remember_connection(&newer.endpoint, newer.clone())
            .unwrap();
        let mut older = peer("a", "10.0.0.1:21118");
        older.last_connected_at = 100_000;
        registry
            .remember_connection(&older.endpoint, older.clone())
            .unwrap();

        let saved = &registry.devices[&id];
        assert_eq!(saved.endpoint, newer.endpoint);
        assert_eq!(saved.revision, 0);
        assert_eq!(saved.peer, newer);
        assert!(saved.legacy_ids.contains(&older.endpoint));
    }

    #[test]
    fn same_address_observation_prevents_a_stale_snapshot_from_moving_the_device() {
        let mut registry = Registry::default();
        let original = "192.0.2.20:21118";
        let moved = "192.0.2.21:21118";
        let other = "192.0.2.22:21118";
        let id = registry.register(peer("a", original)).unwrap();
        let other_id = registry.register(peer("b", other)).unwrap();
        registry.favorites = vec![id.clone(), other_id.clone()];
        registry.discover(&[discovered("a", original, 110_000)], 110_000);

        let data = serde_json::to_vec(&registry).unwrap();
        let mut registry: Registry = serde_json::from_slice(&data).unwrap();
        registry.discover(&[discovered("a", moved, 105_000)], 111_000);
        assert_eq!(registry.devices[&id].endpoint, original);
        assert_eq!(registry.devices[&id].revision, 0);

        registry.discover(&[discovered("a", moved, 115_000)], 115_000);
        assert_eq!(registry.devices[&id].endpoint, moved);
        assert_eq!(registry.devices[&id].revision, 1);
        assert_eq!(registry.devices[&other_id].endpoint, other);
        assert_eq!(registry.favorites, [id, other_id]);
    }

    #[test]
    fn reassigned_addresses_stay_separate_and_invalid_updates_do_not_change_records() {
        let mut registry = Registry::default();
        let id = registry.register(peer("a", "10.0.0.1:21118")).unwrap();
        registry.register(peer("b", "10.0.0.2:22118"));
        registry.update(&id, "10.0.0.2", true, 0, 1).unwrap();
        assert_eq!(registry.devices.len(), 2);
        assert_eq!(
            registry.devices[&id].endpoint,
            registry.devices[&"b".repeat(64)].endpoint
        );
        let before = registry.clone();
        assert!(registry.update(&id, "999.1.1.1", true, 1, 1).is_err());
        assert_eq!(before, registry);
        assert_eq!(
            normalize_address("[2001:0db8::1]:22000").unwrap(),
            "[2001:db8::1]:22000"
        );
        assert_eq!(normalize_address("HOST.local").unwrap(), "host.local:22118");
    }
}
