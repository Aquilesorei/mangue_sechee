//! Persistent configuration loaded from `~/.config/manguesechee/config.toml`.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

fn default_theme() -> String {
    "dark".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub device: DeviceConfig,
    pub network: NetworkConfig,
    pub input: InputConfig,
    pub hotkeys: HotkeyConfig,
    pub clipboard: ClipboardConfig,
    pub screen: ScreenConfig,
    pub peers: Vec<PeerConfig>,
    #[serde(default = "default_theme")]
    pub theme: String,
}

/// Placeholder identities created by the UI before a peer was authenticated.
fn is_provisional(id: &str) -> bool {
    id == "primary-peer" || id.starts_with("peer-")
}

/// First unused grid cell, preferring the direct neighbours of this machine.
pub fn free_cell(used: &[(i32, i32)]) -> (i32, i32) {
    (1..)
        .flat_map(|n| [(n, 0), (-n, 0), (0, n), (0, -n)])
        .find(|cell| !used.contains(cell))
        .unwrap_or((1, 0))
}

pub fn position_for_cell((x, y): (i32, i32)) -> &'static str {
    match (x, y) {
        (0, 1) => "above",
        (0, -1) => "below",
        (x, _) if x > 0 => "right",
        (x, _) if x < 0 => "left",
        (_, y) if y > 0 => "above",
        _ => "below",
    }
}

fn same_address(saved: Option<&str>, address: &str) -> bool {
    saved.is_some_and(|saved| {
        saved == address || crate::files::normalized(saved).is_some_and(|saved| saved == address)
    })
}

impl Config {
    /// Record an authenticated peer under its verified identity. A provisional
    /// entry for the same address keeps its grid cell and adopts the identity.
    pub fn upsert_peer(
        &mut self,
        id: &str,
        address: &str,
        display_name: &str,
        cell: (i32, i32),
        replace_address: bool,
    ) {
        if !self.peers.iter().any(|p| p.id == id) {
            if let Some(p) = self
                .peers
                .iter_mut()
                .find(|p| is_provisional(&p.id) && same_address(p.address.as_deref(), address))
            {
                p.id = id.into();
                p.display_name = Some(display_name.into());
            }
        }
        if let Some(saved) = self.peers.iter_mut().find(|p| p.id == id) {
            let stale = saved
                .address
                .as_deref()
                .is_none_or(|a| crate::files::normalized(a).is_none());
            if stale || (replace_address && !same_address(saved.address.as_deref(), address)) {
                saved.address = Some(address.into());
            }
        } else if !self
            .peers
            .iter()
            .any(|p| same_address(p.address.as_deref(), address))
        {
            let used: Vec<_> = self.peers.iter().map(PeerConfig::coordinates).collect();
            let cell = if used.contains(&cell) {
                free_cell(&used)
            } else {
                cell
            };
            let mut peer = PeerConfig::with_coords(id, Some(address.into()), cell.0, cell.1);
            peer.display_name = Some(display_name.into());
            self.peers.push(peer);
        }
    }

    /// Put the peer reached at `address` on `cell`, before it is paired if
    /// needed. A peer already there takes a free cell.
    pub fn place_peer(&mut self, address: &str, cell: (i32, i32)) {
        let index = self
            .peers
            .iter()
            .position(|p| same_address(p.address.as_deref(), address));
        let index = index.unwrap_or_else(|| {
            let id = format!("peer-{}", address.replace(':', "_"));
            self.peers
                .push(PeerConfig::with_coords(id, Some(address.into()), 0, 0));
            self.peers.len() - 1
        });
        let mut used: Vec<_> = self.peers.iter().map(PeerConfig::coordinates).collect();
        used.push(cell);
        for (i, p) in self.peers.iter_mut().enumerate() {
            let to = if i == index {
                cell
            } else if p.coordinates() == cell {
                let free = free_cell(&used);
                used.push(free);
                free
            } else {
                continue;
            };
            p.position = position_for_cell(to).into();
            (p.grid_x, p.grid_y) = (Some(to.0), Some(to.1));
        }
    }

    pub fn update_primary_peer(&mut self, address: &str, position: &str) {
        if address.is_empty() {
            return;
        }
        if self.peers.is_empty() {
            self.peers.push(PeerConfig::new(
                "primary-peer",
                Some(address.to_owned()),
                position,
            ));
            return;
        }
        let index = self
            .peers
            .iter()
            .position(|p| p.address.as_deref() == Some(address))
            .unwrap_or(0);
        let peer = &mut self.peers[index];
        peer.address = Some(address.to_owned());
        if peer.position != position {
            peer.position = position.into();
            let (x, y) = crate::protocol::Edge::from_str(position).delta();
            peer.grid_x = Some(x);
            peer.grid_y = Some(y);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mangue-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn provisional_entry_adopts_the_verified_identity() {
        let mut cfg = Config {
            peers: vec![PeerConfig::with_coords(
                "peer-1",
                Some("host:24800".into()),
                0,
                1,
            )],
            ..Default::default()
        };
        cfg.upsert_peer("real", "host:24800", "Desk", (1, 0), true);
        cfg.upsert_peer("real", "10.0.0.2:24800", "Desk", (1, 0), true);
        assert_eq!(cfg.peers.len(), 1);
        assert_eq!(cfg.peers[0].id, "real");
        assert_eq!(cfg.peers[0].coordinates(), (0, 1));
        assert_eq!(cfg.peers[0].address.as_deref(), Some("10.0.0.2:24800"));
    }

    #[test]
    fn a_new_peer_never_shares_a_grid_cell() {
        let mut cfg = Config::default();
        cfg.upsert_peer("a", "a:1", "A", (1, 0), true);
        cfg.upsert_peer("b", "b:1", "B", (1, 0), true);
        assert_eq!(cfg.peers[1].coordinates(), (-1, 0));
    }

    #[test]
    fn placing_a_peer_moves_the_previous_occupant() {
        let mut cfg = Config::default();
        cfg.place_peer("a:1", (1, 0));
        cfg.place_peer("b:1", (1, 0));
        assert_eq!(cfg.peers[1].coordinates(), (1, 0));
        assert_ne!(cfg.peers[0].coordinates(), (1, 0));
    }

    #[test]
    fn invalid_toml_is_never_replaced() {
        let d = dir("invalid");
        let path = d.join("config.toml");
        std::fs::write(&path, "[device]\nid = \"keep").unwrap();
        assert!(load_from(&path).is_err());
        assert!(update_at(&path, |c| c.theme = "light".into()).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[device]\nid = \"keep"
        );
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn failed_write_keeps_the_previous_file() {
        let d = dir("readonly");
        let path = d.join("config.toml");
        update_at(&path, |c| c.theme = "light".into()).unwrap();
        let before = std::fs::read(&path).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o500)).unwrap();
        assert!(update_at(&path, |c| c.theme = "dark".into()).is_err());
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn installer_template_gets_one_stable_identity_and_a_backup() {
        let d = dir("template");
        let path = d.join("config.toml");
        let template = "[device]\nname = \"host\"\n[clipboard]\nenabled = true\npeers = []\n";
        std::fs::write(&path, template).unwrap();
        let first = load_from(&path).unwrap();
        let second = load_from(&path).unwrap();
        assert!(!first.device.id.is_empty());
        assert_eq!(first.device.id, second.device.id);
        assert_eq!(first.device.display_name, second.device.display_name);
        assert_eq!(
            std::fs::read_to_string(d.join("config.toml.bak")).unwrap(),
            template
        );
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn concurrent_updates_are_all_kept() {
        let d = dir("concurrent");
        let path = d.join("config.toml");
        std::thread::scope(|scope| {
            for i in 0..8 {
                let path = &path;
                scope.spawn(move || {
                    update_at(path, |c| {
                        c.peers
                            .push(PeerConfig::new(format!("p{i}"), None, "right"))
                    })
                    .unwrap()
                });
            }
        });
        assert_eq!(load_from(&path).unwrap().peers.len(), 8);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn unrelated_settings_preserve_peer_grid_and_identity() {
        let mut cfg = Config::default();
        cfg.peers = vec![
            PeerConfig::with_coords("b", Some("host-b".into()), 1, 1),
            PeerConfig::with_coords("c", Some("host-c".into()), 2, 1),
        ];
        cfg.update_primary_peer("host-b", "right");
        let saved: Config = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(saved.peers.len(), 2);
        assert_eq!(
            (&saved.peers[0].id, saved.peers[0].coordinates()),
            (&"b".into(), (1, 1))
        );
        assert_eq!(
            (&saved.peers[1].id, saved.peers[1].coordinates()),
            (&"c".into(), (2, 1))
        );
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            device: DeviceConfig::default(),
            network: NetworkConfig::default(),
            input: InputConfig::default(),
            hotkeys: HotkeyConfig::default(),
            clipboard: ClipboardConfig::default(),
            screen: ScreenConfig::default(),
            peers: Vec::new(),
            theme: "dark".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceConfig {
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    // Field-level default: a missing ID must stay empty so `load` persists one,
    // instead of inventing a different random UUID on every read.
    #[serde(default)]
    pub id: String,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            name: hostname(),
            display_name: String::new(),
            id: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkConfig {
    pub discovery: bool,
    pub port: u16,
    pub tls: bool,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            discovery: true,
            port: 24800,
            tls: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InputConfig {
    pub enabled: bool,
    pub mouse_device: Option<String>,
    pub keyboard_device: Option<String>,
    pub switch_delay_ms: u32,
    pub corner_deadzone_px: u32,
    pub cursor_locked: bool,
    pub edge_velocity_threshold: u32,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mouse_device: None,
            keyboard_device: None,
            switch_delay_ms: 0,
            corner_deadzone_px: 50,
            cursor_locked: false,
            edge_velocity_threshold: 20,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HotkeyConfig {
    pub enabled: bool,
    pub toggle_cursor_lock: String,
    pub switch_screen: String,
    pub emergency_escape: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            toggle_cursor_lock: "ScrollLock".to_string(),
            switch_screen: "Ctrl+Alt+Tab".to_string(),
            emergency_escape: "Ctrl+Alt+Escape".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardConfig {
    pub enabled: bool,
    pub files_enabled: bool,
    pub fast_limit_mb: u32,
    pub background_limit_mb: u32,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            files_enabled: true,
            fast_limit_mb: 15,
            background_limit_mb: 500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenConfig {
    pub width: u32,
    pub height: u32,
}

impl Default for ScreenConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeAlignment {
    Center,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeerConfig {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    pub address: Option<String>, // host:port — optional if using discovery
    pub position: String,        // "left" | "right" | "above" | "below"
    #[serde(default)]
    pub grid_x: Option<i32>,
    #[serde(default)]
    pub grid_y: Option<i32>,
    #[serde(default)]
    pub alignment: Option<String>, // "center" | "top" | "bottom"
}

impl PeerConfig {
    pub fn new(
        id: impl Into<String>,
        address: Option<String>,
        position: impl Into<String>,
    ) -> Self {
        let id_str = id.into();
        let disp = crate::names::format_display_name(None, &id_str);
        let pos = position.into();
        let (gx, gy) = match pos.trim().to_lowercase().as_str() {
            "left" => (-1, 0),
            "above" | "top" => (0, 1),
            "below" | "bottom" => (0, -1),
            _ => (1, 0),
        };
        Self {
            id: id_str,
            name: None,
            display_name: Some(disp),
            address,
            position: pos,
            grid_x: Some(gx),
            grid_y: Some(gy),
            alignment: None,
        }
    }

    pub fn with_coords(
        id: impl Into<String>,
        address: Option<String>,
        grid_x: i32,
        grid_y: i32,
    ) -> Self {
        let id_str = id.into();
        let disp = crate::names::format_display_name(None, &id_str);
        let position = match (grid_x, grid_y) {
            (-1, 0) => "left".to_string(),
            (1, 0) => "right".to_string(),
            (0, 1) => "above".to_string(),
            (0, -1) => "below".to_string(),
            (x, _) if x > 0 => "right".to_string(),
            (x, _) if x < 0 => "left".to_string(),
            (_, y) if y > 0 => "above".to_string(),
            _ => "below".to_string(),
        };
        Self {
            id: id_str,
            name: None,
            display_name: Some(disp),
            address,
            position,
            grid_x: Some(grid_x),
            grid_y: Some(grid_y),
            alignment: None,
        }
    }

    pub fn with_display_name(mut self, display_name: Option<String>) -> Self {
        self.display_name = display_name;
        self
    }

    pub fn effective_display_name(&self) -> String {
        crate::names::format_display_name(
            self.display_name.as_deref().or(self.name.as_deref()),
            &self.id,
        )
    }

    pub fn with_alignment(mut self, alignment: Option<String>) -> Self {
        self.alignment = alignment;
        self
    }

    pub fn coordinates(&self) -> (i32, i32) {
        if let (Some(x), Some(y)) = (self.grid_x, self.grid_y) {
            return (x, y);
        }
        match self.position.trim().to_lowercase().as_str() {
            "left" => (-1, 0),
            "above" | "top" => (0, 1),
            "below" | "bottom" => (0, -1),
            _ => (1, 0),
        }
    }

    pub fn edge_alignment(&self) -> EdgeAlignment {
        match self
            .alignment
            .as_deref()
            .unwrap_or("center")
            .trim()
            .to_lowercase()
            .as_str()
        {
            "top" | "start" => EdgeAlignment::Top,
            "bottom" | "end" => EdgeAlignment::Bottom,
            _ => EdgeAlignment::Center,
        }
    }
}

pub fn config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("manguesechee")
        .join("config.toml")
}

/// Load the configuration. A missing file yields defaults; an unreadable or
/// invalid file is an error and is never replaced.
pub fn load() -> anyhow::Result<Config> {
    load_from(&config_path())
}

pub fn load_from(path: &Path) -> anyhow::Result<Config> {
    match read(path)? {
        None => Ok(Config::default()),
        Some((mut cfg, _)) => {
            if !migrate(&mut cfg) {
                return Ok(cfg);
            }
            // Persist the migration under the lock, from a fresh read.
            update_at(path, |cfg| cfg.clone())
        }
    }
}

/// Apply one change to the configuration. Readers and writers in every
/// Manguesechee process are serialized, so independent changes are not lost.
pub fn update<T>(change: impl FnOnce(&mut Config) -> T) -> anyhow::Result<T> {
    update_at(&config_path(), change)
}

pub fn update_at<T>(path: &Path, change: impl FnOnce(&mut Config) -> T) -> anyhow::Result<T> {
    let _lock = lock(path)?;
    let existing = read(path)?;
    let (mut cfg, original) = match existing {
        Some((cfg, text)) => (cfg, Some(text)),
        None => (Config::default(), None),
    };
    let before = toml::to_string_pretty(&cfg).context("serialize config")?;
    if migrate(&mut cfg) {
        if let Some(text) = &original {
            atomic_write(&sibling(path, ".bak"), text.as_bytes())?;
        }
    }
    let result = change(&mut cfg);
    let after = toml::to_string_pretty(&cfg).context("serialize config")?;
    if original.is_none() || before != after {
        atomic_write(path, after.as_bytes())?;
    }
    Ok(result)
}

/// Write a default config file if none exists yet.
pub fn ensure_default() -> anyhow::Result<Config> {
    let path = config_path();
    if path.exists() {
        load_from(&path)
    } else {
        update_at(&path, |cfg| cfg.clone())
    }
}

fn read(path: &Path) -> anyhow::Result<Option<(Config, String)>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let cfg = toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some((cfg, text)))
}

/// Fill values that must be stable across restarts. Returns true if changed.
fn migrate(cfg: &mut Config) -> bool {
    let mut modified = false;
    if cfg.device.id.trim().is_empty() {
        cfg.device.id = uuid::Uuid::new_v4().to_string();
        modified = true;
    }
    if cfg.device.display_name.trim().is_empty()
        || crate::names::is_raw_uuid(&cfg.device.display_name)
    {
        cfg.device.display_name = crate::names::generate_random_name();
        modified = true;
    }
    for p in &mut cfg.peers {
        if p.display_name
            .as_deref()
            .map(|d| d.trim().is_empty() || crate::names::is_raw_uuid(d))
            .unwrap_or(true)
        {
            let name = p.effective_display_name();
            if p.display_name.as_deref() != Some(&name) {
                p.display_name = Some(name);
                modified = true;
            }
        }
    }
    modified
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn lock(path: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("create config dir")?;
    }
    let lock_path = sibling(path, ".lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    // Released when the file is closed.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error()).context("lock config");
    }
    Ok(file)
}

/// Replace `path` so that readers see either the old or the new content.
fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    // Keep a user's symlinked dotfile: replace its target, not the link.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let parent = path.parent().context("config path has no parent")?;
    let temp = sibling(&path, &format!(".{}.tmp", uuid::Uuid::new_v4()));
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        if let Ok(meta) = std::fs::metadata(&path) {
            file.set_permissions(std::fs::Permissions::from_mode(meta.permissions().mode()))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, &path)?;
        std::fs::File::open(parent)?.sync_all()
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written.with_context(|| format!("write {}", path.display()))
}

fn hostname() -> String {
    if let Ok(s) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(name) = std::env::var("HOSTNAME") {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let mut buf = [0u8; 256];
    let res = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if res == 0 {
        if let Ok(cstr) = std::ffi::CStr::from_bytes_until_nul(&buf) {
            if let Ok(s) = cstr.to_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
    }
    "manguesechee-device".to_string()
}
