//! Built-in collaborative KVM & P2P screen-sharing state and settings helpers.
//!
//! All collaboration capabilities run natively inside Manis Pocket with zero
//! third-party external downloads or sidecar binaries:
//! - Built-in P2P Software KVM (`crate::kvm`) restricted strictly to paired
//!   `TrustTier::SelfDevice` peers (`TrustTier::Friend` peers are excluded).
//! - Built-in serverless P2P screen sharing over libp2p (`manis-pocket-sync`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::settings::Settings;

pub(crate) use crate::kvm::KvmRuntimeStatus;

/// Default UDP port used by the built-in P2P KVM engine.
pub(crate) const DEFAULT_KVM_PORT: u16 = 4242;

const KEY_KVM_EDGES: &str = "collabKvmEdges";
const KEY_KVM_PORT: &str = "collabKvmPort";

/// Relative edge of a remote `SelfDevice` display around this device's screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
}

/// One candidate peer row used to build the built-in KVM screen-edge topology.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KvmPeerEntry {
    pub(crate) display_name: String,
    pub(crate) host: Option<String>,
    pub(crate) edge: KvmEdge,
    pub(crate) is_self_device: bool,
}

/// Returns the live status snapshot of the built-in P2P KVM engine.
pub(crate) fn kvm_status() -> KvmRuntimeStatus {
    crate::kvm::status()
}

/// Starts (or reloads) the built-in P2P KVM engine on `port` for `SelfDevice` peers.
pub(crate) fn start_kvm(port: u16, entries: &[KvmPeerEntry]) -> Result<KvmRuntimeStatus, String> {
    crate::kvm::start(port, entries)
}

/// Stops the built-in P2P KVM engine cleanly.
pub(crate) fn stop_kvm() {
    crate::kvm::stop();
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

/// Loads persisted built-in KVM UDP port (defaults to `4242`).
pub(crate) fn load_kvm_port(settings: &Settings) -> u16 {
    settings
        .extras
        .get(KEY_KVM_PORT)
        .and_then(|raw| raw.parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(DEFAULT_KVM_PORT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kvm_edges_round_trip_through_settings_extras() {
        let dir =
            std::env::temp_dir().join(format!("manis-pocket-collab-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("manispocket.db").to_string_lossy().into_owned();

        let mut settings = Settings::default();
        assert!(load_kvm_edges(&settings).is_empty());
        assert_eq!(load_kvm_port(&settings), DEFAULT_KVM_PORT);

        save_kvm_edge(&mut settings, &db, "peer-a", KvmEdge::Right);
        save_kvm_edge(&mut settings, &db, "peer-b", KvmEdge::Left);

        let reloaded = Settings::load(&db);
        let edges = load_kvm_edges(&reloaded);
        assert_eq!(edges.get("peer-a"), Some(&KvmEdge::Right));
        assert_eq!(edges.get("peer-b"), Some(&KvmEdge::Left));

        save_kvm_edge(&mut settings, &db, "peer-a", KvmEdge::Disabled);
        let reloaded = Settings::load(&db);
        let edges = load_kvm_edges(&reloaded);
        assert!(!edges.contains_key("peer-a"));
        assert_eq!(edges.get("peer-b"), Some(&KvmEdge::Left));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kvm_status_reports_native_backend_without_external_tools() {
        let st = kvm_status();
        assert!(!st.backend_label.is_empty());
    }
}
