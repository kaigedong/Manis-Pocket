//! Phase 4 collaborative sidecar orchestrator:
//! - Software KVM (`lan-mouse` daemon child process + screen-edge layout TOML generation)
//! - One-click screen sharing / remote desktop (`RustDesk` / `Moonlight` / native `VNC`)
//!
//! Security & licensing boundary:
//! - Sidecar engines run as isolated child processes (GPL/AGPL license isolation + crash isolation).
//! - Only `TrustTier::SelfDevice` paired peers are eligible for KVM and screen control;
//!   `TrustTier::Friend` peers are strictly excluded.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::settings::Settings;

/// Default UDP/TCP port used by `lan-mouse`.
pub(crate) const DEFAULT_KVM_PORT: u16 = 4242;

const KEY_KVM_EDGES: &str = "collabKvmEdges";
const KEY_KVM_PORT: &str = "collabKvmPort";
const KEY_SCREEN_ENGINE: &str = "collabScreenEngine";

/// Relative edge of a remote `SelfDevice` display around this device's screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum KvmEdge {
    #[default]
    Disabled,
    Left,
    Right,
    Top,
    Bottom,
}

impl KvmEdge {
    pub(crate) const ALL: [Self; 5] = [
        Self::Disabled,
        Self::Left,
        Self::Right,
        Self::Top,
        Self::Bottom,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Disabled => "关",
            Self::Left => "← 左",
            Self::Right => "→ 右",
            Self::Top => "↑ 上",
            Self::Bottom => "↓ 下",
        }
    }

    pub(crate) fn lan_mouse_position(self) -> Option<&'static str> {
        match self {
            Self::Disabled => None,
            Self::Left => Some("left"),
            Self::Right => Some("right"),
            Self::Top => Some("top"),
            Self::Bottom => Some("bottom"),
        }
    }
}

/// Preferred screen-sharing / remote desktop client engine.
///
/// Defaults to [`ScreenShareEngine::NativeP2p`] — Manis Pocket's built-in
/// serverless direct P2P screen viewer (zero intermediate rendezvous/relay server).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ScreenShareEngine {
    #[default]
    NativeP2p,
    Vnc,
    Moonlight,
    RustDesk,
}

impl ScreenShareEngine {
    pub(crate) const ALL: [Self; 4] = [Self::NativeP2p, Self::Vnc, Self::Moonlight, Self::RustDesk];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NativeP2p => "native_p2p",
            Self::Vnc => "vnc",
            Self::Moonlight => "moonlight",
            Self::RustDesk => "rustdesk",
        }
    }

    pub(crate) fn parse(raw: &str) -> Self {
        match raw.trim() {
            "vnc" => Self::Vnc,
            "moonlight" => Self::Moonlight,
            "rustdesk" => Self::RustDesk,
            _ => Self::NativeP2p,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::NativeP2p => "内置直连",
            Self::Vnc => "VNC",
            Self::Moonlight => "Moonlight",
            Self::RustDesk => "RustDesk(直连)",
        }
    }
}

/// Detected sidecar engines available on this machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CollabCapabilities {
    pub(crate) lan_mouse_bin: Option<PathBuf>,
    pub(crate) rustdesk_bin: Option<PathBuf>,
    pub(crate) moonlight_bin: Option<PathBuf>,
    pub(crate) vnc_supported: bool,
}

impl CollabCapabilities {
    /// Probes standard system paths and macOS `/Applications` bundles.
    pub(crate) fn detect() -> Self {
        Self {
            lan_mouse_bin: find_executable("lan-mouse", &[]),
            rustdesk_bin: find_executable(
                "rustdesk",
                &[
                    "/Applications/RustDesk.app/Contents/MacOS/RustDesk",
                    r"C:\Program Files\RustDesk\rustdesk.exe",
                ],
            ),
            moonlight_bin: find_executable(
                "moonlight",
                &[
                    "/Applications/Moonlight.app/Contents/MacOS/Moonlight",
                    r"C:\Program Files\Moonlight Game Streaming\Moonlight.exe",
                ],
            ),
            vnc_supported: cfg!(any(
                target_os = "macos",
                target_os = "linux",
                target_os = "windows"
            )),
        }
    }

    /// Returns whether `engine` is usable on this host.
    pub(crate) fn is_available(&self, engine: ScreenShareEngine) -> bool {
        match engine {
            ScreenShareEngine::NativeP2p => true,
            ScreenShareEngine::Vnc => self.vnc_supported,
            ScreenShareEngine::Moonlight => self.moonlight_bin.is_some(),
            ScreenShareEngine::RustDesk => self.rustdesk_bin.is_some(),
        }
    }
}

/// One candidate peer row used to synthesize a `lan-mouse.toml` configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KvmPeerEntry {
    pub(crate) display_name: String,
    pub(crate) host: Option<String>,
    pub(crate) edge: KvmEdge,
    pub(crate) is_self_device: bool,
}

/// Runtime status snapshot of the managed `lan-mouse` daemon child.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct KvmRuntimeStatus {
    pub(crate) running: bool,
    pub(crate) pid: Option<u32>,
    pub(crate) active_clients: usize,
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) last_error: Option<String>,
}

struct KvmSidecarState {
    child: Option<Child>,
    active_clients: usize,
    config_path: Option<PathBuf>,
    last_error: Option<String>,
}

impl KvmSidecarState {
    const fn empty() -> Self {
        Self {
            child: None,
            active_clients: 0,
            config_path: None,
            last_error: None,
        }
    }
}

static KVM_SIDECAR: Mutex<KvmSidecarState> = Mutex::new(KvmSidecarState::empty());

/// Returns the current crash-isolated status of the managed `lan-mouse` sidecar.
pub(crate) fn kvm_status() -> KvmRuntimeStatus {
    let Ok(mut guard) = KVM_SIDECAR.lock() else {
        return KvmRuntimeStatus::default();
    };
    if let Some(child) = guard.child.as_mut() {
        match child.try_wait() {
            Ok(Some(status)) => {
                guard.child = None;
                guard.active_clients = 0;
                guard.last_error = Some(format!("lan-mouse 已退出 ({status})"));
            }
            Ok(None) => {
                return KvmRuntimeStatus {
                    running: true,
                    pid: Some(child.id()),
                    active_clients: guard.active_clients,
                    config_path: guard.config_path.clone(),
                    last_error: guard.last_error.clone(),
                };
            }
            Err(err) => {
                guard.child = None;
                guard.active_clients = 0;
                guard.last_error = Some(format!("检测 lan-mouse 状态失败：{err}"));
            }
        }
    }
    KvmRuntimeStatus {
        running: false,
        pid: None,
        active_clients: 0,
        config_path: guard.config_path.clone(),
        last_error: guard.last_error.clone(),
    }
}

/// Generates a `lan-mouse` 0.11+ TOML config (`[left]` / `[right]` / `[top]` / `[bottom]`)
/// for all enabled `SelfDevice` peers with a known LAN IP.
///
/// `Friend` peers are strictly ignored regardless of edge selection.
pub(crate) fn build_lan_mouse_config(port: u16, entries: &[KvmPeerEntry]) -> (String, usize) {
    let mut toml = format!(
        "# Managed by Manis Pocket (Phase 4 KVM Sidecar)\n\
         port = {port}\n\
         release_bind = [\"KeyLeftCtrl\", \"KeyLeftShift\", \"KeyLeftMeta\", \"KeyLeftAlt\"]\n"
    );
    let mut used_positions = std::collections::HashSet::new();
    let mut active = 0usize;
    for entry in entries {
        if !entry.is_self_device {
            continue;
        }
        let Some(pos) = entry.edge.lan_mouse_position() else {
            continue;
        };
        if !used_positions.insert(pos) {
            continue;
        }
        let Some(host) = entry
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
        else {
            continue;
        };
        let safe_host = host.replace('"', "");
        let safe_comment = entry.display_name.replace(['\r', '\n'], " ");
        toml.push_str(&format!(
            "\n# {safe_comment}\n\
             [{pos}]\n\
             hostname = \"{safe_host}\"\n\
             port = {port}\n\
             activate_on_startup = true\n"
        ));
        active += 1;
    }
    (toml, active)
}

/// Writes `lan-mouse.toml` next to `db_path` and starts (or restarts) the `lan-mouse` daemon.
pub(crate) fn start_kvm(
    db_path: &str,
    port: u16,
    entries: &[KvmPeerEntry],
    caps: &CollabCapabilities,
) -> Result<PathBuf, String> {
    let Some(bin) = caps.lan_mouse_bin.as_ref() else {
        return Err(format!("未检测到 lan-mouse，{}", kvm_install_hint()));
    };

    let (toml, active_clients) = build_lan_mouse_config(port, entries);
    let config_dir = Path::new(db_path)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("collab");
    std::fs::create_dir_all(&config_dir).map_err(|e| format!("创建 KVM 配置目录失败：{e}"))?;
    let config_path = config_dir.join("lan-mouse.toml");
    std::fs::write(&config_path, &toml).map_err(|e| format!("写入 lan-mouse.toml 失败：{e}"))?;

    stop_kvm();

    let child = Command::new(bin)
        .arg("--config")
        .arg(&config_path)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动 lan-mouse 失败：{e}"))?;

    if let Ok(mut guard) = KVM_SIDECAR.lock() {
        guard.child = Some(child);
        guard.active_clients = active_clients;
        guard.config_path = Some(config_path.clone());
        guard.last_error = None;
    }
    Ok(config_path)
}

/// Stops any managed `lan-mouse` child process cleanly without affecting other processes.
pub(crate) fn stop_kvm() {
    if let Ok(mut guard) = KVM_SIDECAR.lock()
        && let Some(mut child) = guard.child.take()
    {
        let _ = child.kill();
        let _ = child.wait();
        guard.active_clients = 0;
    }
}

/// Launches the resolved screen-sharing client targeting `host`.
pub(crate) fn launch_screen_share(
    host: &str,
    preferred: ScreenShareEngine,
    caps: &CollabCapabilities,
) -> Result<String, String> {
    let clean_host = host.trim();
    if clean_host.is_empty() {
        return Err("尚未获取到该设备的局域网 IP，请先确保设备在线".to_string());
    }
    match preferred {
        ScreenShareEngine::NativeP2p => {
            Err("内置直连引擎由 P2P 屏幕窗口直接处理（无需外部客户端或中转服务器）".to_string())
        }
        ScreenShareEngine::RustDesk => {
            let Some(bin) = caps.rustdesk_bin.as_ref() else {
                return Err(
                    "未安装 RustDesk，请使用「内置直连」或切换为 VNC / Moonlight".to_string(),
                );
            };
            Command::new(bin)
                .arg("--connect")
                .arg(clean_host)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("拉起 RustDesk 直连失败：{e}"))?;
            Ok(format!("已通过 RustDesk 直连 IP {clean_host}"))
        }
        ScreenShareEngine::Moonlight => {
            let Some(bin) = caps.moonlight_bin.as_ref() else {
                return Err("未安装 Moonlight，请使用「内置直连」或切换为 VNC".to_string());
            };
            #[cfg(target_os = "macos")]
            {
                let _ = bin;
                Command::new("open")
                    .arg("-a")
                    .arg("Moonlight")
                    .spawn()
                    .map_err(|e| format!("拉起 Moonlight 失败：{e}"))?;
            }
            #[cfg(not(target_os = "macos"))]
            {
                Command::new(bin)
                    .arg("stream")
                    .arg(clean_host)
                    .arg("Desktop")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("拉起 Moonlight 失败：{e}"))?;
            }
            Ok(format!("已拉起 Moonlight（目标 {clean_host}）"))
        }
        ScreenShareEngine::Vnc => {
            let vnc_url = format!("vnc://{clean_host}");
            #[cfg(target_os = "macos")]
            {
                Command::new("open")
                    .arg(&vnc_url)
                    .spawn()
                    .map_err(|e| format!("打开系统屏幕共享失败：{e}"))?;
            }
            #[cfg(target_os = "linux")]
            {
                Command::new("xdg-open")
                    .arg(&vnc_url)
                    .spawn()
                    .map_err(|e| format!("打开 VNC 链接失败：{e}"))?;
            }
            #[cfg(target_os = "windows")]
            {
                Command::new("cmd")
                    .args(["/C", "start", "", &vnc_url])
                    .spawn()
                    .map_err(|e| format!("打开 VNC 链接失败：{e}"))?;
            }
            Ok(format!("已通过 VNC 连接 {clean_host}"))
        }
    }
}

/// Platform-appropriate one-line install hint when `lan-mouse` is missing.
pub(crate) fn kvm_install_hint() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "可执行 `cargo install lan-mouse` 或从 GitHub Releases 安装"
    }
    #[cfg(target_os = "windows")]
    {
        "可执行 `cargo install lan-mouse` 或从 GitHub Releases 下载 Windows 版"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "可执行 `pacman -S lan-mouse` 或 `cargo install lan-mouse` 安装"
    }
}

/// Loads persisted `peer_id -> KvmEdge` map from `Settings::extras`.
pub(crate) fn load_kvm_edges(settings: &Settings) -> BTreeMap<String, KvmEdge> {
    settings
        .extras
        .get(KEY_KVM_EDGES)
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default()
}

/// Updates and saves one peer's KVM edge inside `Settings::extras`.
pub(crate) fn save_kvm_edge(settings: &mut Settings, db_path: &str, peer_id: &str, edge: KvmEdge) {
    let mut map = load_kvm_edges(settings);
    if edge == KvmEdge::Disabled {
        map.remove(peer_id);
    } else {
        map.insert(peer_id.to_string(), edge);
    }
    if let Ok(json) = serde_json::to_string(&map) {
        settings.extras.insert(KEY_KVM_EDGES.to_string(), json);
        settings.save(db_path);
    }
}

/// Loads persisted `lan-mouse` port (defaults to `4242`).
pub(crate) fn load_kvm_port(settings: &Settings) -> u16 {
    settings
        .extras
        .get(KEY_KVM_PORT)
        .and_then(|raw| raw.parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(DEFAULT_KVM_PORT)
}

/// Loads persisted preferred screen-sharing engine (defaults to `Auto`).
pub(crate) fn load_screen_engine(settings: &Settings) -> ScreenShareEngine {
    settings
        .extras
        .get(KEY_SCREEN_ENGINE)
        .map(|raw| ScreenShareEngine::parse(raw))
        .unwrap_or_default()
}

/// Persists the preferred screen-sharing engine into `Settings::extras`.
pub(crate) fn save_screen_engine(
    settings: &mut Settings,
    db_path: &str,
    engine: ScreenShareEngine,
) {
    settings
        .extras
        .insert(KEY_SCREEN_ENGINE.to_string(), engine.as_str().to_string());
    settings.save(db_path);
}

fn find_executable(name: &str, extra_candidates: &[&str]) -> Option<PathBuf> {
    for candidate in extra_candidates {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    #[cfg(target_os = "windows")]
    let bin_name = if name.ends_with(".exe") {
        name.to_string()
    } else {
        format!("{name}.exe")
    };
    #[cfg(not(target_os = "windows"))]
    let bin_name = name.to_string();

    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let full = dir.join(&bin_name);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        let full = Path::new(dir).join(&bin_name);
        if full.is_file() {
            return Some(full);
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let cargo_bin = Path::new(&home).join(".cargo").join("bin").join(&bin_name);
        if cargo_bin.is_file() {
            return Some(cargo_bin);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_mouse_config_includes_only_enabled_self_devices_with_hosts() {
        let entries = vec![
            KvmPeerEntry {
                display_name: "LinuxDesktop".into(),
                host: Some("192.168.1.10".into()),
                edge: KvmEdge::Right,
                is_self_device: true,
            },
            KvmPeerEntry {
                display_name: "Friend Laptop".into(),
                host: Some("192.168.1.20".into()),
                edge: KvmEdge::Left,
                // Friend peers MUST NEVER be granted KVM control!
                is_self_device: false,
            },
            KvmPeerEntry {
                display_name: "Offline Mac".into(),
                host: None,
                edge: KvmEdge::Top,
                is_self_device: true,
            },
            KvmPeerEntry {
                display_name: "Disabled Mac".into(),
                host: Some("192.168.1.30".into()),
                edge: KvmEdge::Disabled,
                is_self_device: true,
            },
        ];

        let (toml, count) = build_lan_mouse_config(4242, &entries);
        assert_eq!(count, 1);
        assert!(toml.contains("port = 4242"));
        assert!(toml.contains("KeyLeftCtrl"));
        assert!(toml.contains("[right]"));
        assert!(toml.contains("hostname = \"192.168.1.10\""));
        assert!(
            !toml.contains("192.168.1.20"),
            "Friend peer leaked into KVM config"
        );
        assert!(
            !toml.contains("192.168.1.30"),
            "Disabled peer leaked into KVM config"
        );
    }

    #[test]
    fn screen_engine_defaults_to_serverless_native_p2p() {
        assert_eq!(ScreenShareEngine::default(), ScreenShareEngine::NativeP2p);
        assert_eq!(
            ScreenShareEngine::parse("auto"),
            ScreenShareEngine::NativeP2p
        );
        assert_eq!(
            ScreenShareEngine::parse("native_p2p"),
            ScreenShareEngine::NativeP2p
        );
        assert_eq!(ScreenShareEngine::parse("vnc"), ScreenShareEngine::Vnc);
        assert_eq!(
            ScreenShareEngine::parse("moonlight"),
            ScreenShareEngine::Moonlight
        );
        assert_eq!(
            ScreenShareEngine::parse("rustdesk"),
            ScreenShareEngine::RustDesk
        );

        let minimal_caps = CollabCapabilities {
            lan_mouse_bin: None,
            rustdesk_bin: None,
            moonlight_bin: None,
            vnc_supported: true,
        };
        assert!(minimal_caps.is_available(ScreenShareEngine::NativeP2p));
        assert!(minimal_caps.is_available(ScreenShareEngine::Vnc));
        assert!(!minimal_caps.is_available(ScreenShareEngine::RustDesk));
    }
}
