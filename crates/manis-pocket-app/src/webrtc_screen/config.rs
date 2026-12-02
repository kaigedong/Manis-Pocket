//! WebRTC ICE (STUN / TURN) configuration helpers persisted in `Settings::extras`.
//!
//! On a local network (or ZeroTier/Tailscale overlay), WebRTC ICE automatically
//! selects local `host` candidates with zero relay servers. Optional STUN/TURN
//! servers can be configured in Settings (or via `MANIS_POCKET_ICE_SERVERS`) for
//! NAT traversal or relayed fallback across the public internet.

use serde::{Deserialize, Serialize};
use webrtc::ice_transport::ice_server::RTCIceServer;

use crate::settings::Settings;

/// Settings key in `Settings::extras` storing serialized [`ScreenShareIceConfig`].
pub(crate) const KEY_WEBRTC_ICE_CONFIG: &str = "screenShareIceConfig";

/// Optional environment variable override (`stun:...` or `turn:host:port?user=...&pass=...`, comma-separated).
const ENV_ICE_SERVERS: &str = "MANIS_POCKET_ICE_SERVERS";

/// User-configurable STUN / TURN settings for cross-NAT WebRTC screen sharing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScreenShareIceConfig {
    /// Optional STUN server URL (e.g. `stun:stun.l.google.com:19302`).
    #[serde(default)]
    pub(crate) stun_url: String,
    /// Optional TURN relay URL (e.g. `turn:relay.example.com:3478` or `turns:...`).
    #[serde(default)]
    pub(crate) turn_url: String,
    /// Optional TURN username.
    #[serde(default)]
    pub(crate) turn_username: String,
    /// Optional TURN credential / password.
    #[serde(default)]
    pub(crate) turn_credential: String,
}

impl ScreenShareIceConfig {
    /// Loads the persisted ICE server configuration from `settings.extras`, falling back to
    /// `MANIS_POCKET_ICE_SERVERS` when no explicit setting is saved.
    #[must_use]
    pub(crate) fn load(settings: &Settings) -> Self {
        if let Some(raw) = settings.extras.get(KEY_WEBRTC_ICE_CONFIG)
            && let Ok(parsed) = serde_json::from_str::<Self>(raw)
        {
            return parsed;
        }
        Self::from_env()
    }

    /// Saves this ICE server configuration into `settings.extras` and writes `settings.json`.
    pub(crate) fn save(&self, settings: &mut Settings, db_path: &str) {
        let normalized = Self {
            stun_url: self.stun_url.trim().to_string(),
            turn_url: self.turn_url.trim().to_string(),
            turn_username: self.turn_username.trim().to_string(),
            turn_credential: self.turn_credential.trim().to_string(),
        };
        if normalized.is_empty() {
            settings.extras.remove(KEY_WEBRTC_ICE_CONFIG);
        } else if let Ok(json) = serde_json::to_string(&normalized) {
            settings
                .extras
                .insert(KEY_WEBRTC_ICE_CONFIG.to_string(), json);
        }
        settings.save(db_path);
    }

    /// Returns `true` when neither a STUN nor a TURN server is configured (pure LAN P2P).
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.stun_url.trim().is_empty() && self.turn_url.trim().is_empty()
    }

    /// Builds the `webrtc` ICE server list.
    ///
    /// Returns an empty list for pure LAN direct mode (which still gathers all local
    /// `host` candidates across LAN and overlay VPN interfaces).
    #[must_use]
    pub(crate) fn to_webrtc_ice_servers(&self) -> Vec<RTCIceServer> {
        let mut servers = Vec::new();
        let stun = self.stun_url.trim();
        if !stun.is_empty() {
            servers.push(RTCIceServer {
                urls: split_urls(stun),
                ..Default::default()
            });
        }
        let turn = self.turn_url.trim();
        if !turn.is_empty() {
            servers.push(RTCIceServer {
                urls: split_urls(turn),
                username: self.turn_username.trim().to_string(),
                credential: self.turn_credential.trim().to_string(),
            });
        }
        servers
    }

    /// Human-readable summary of the active ICE relay setup for Settings UI.
    #[must_use]
    pub(crate) fn summary_label(&self) -> String {
        match (
            !self.stun_url.trim().is_empty(),
            !self.turn_url.trim().is_empty(),
        ) {
            (false, false) => "纯局域网直连（未配置中转）".to_string(),
            (true, false) => format!("局域网直连 + STUN ({})", self.stun_url.trim()),
            (false, true) => format!("局域网直连 + TURN 中转 ({})", self.turn_url.trim()),
            (true, true) => format!("局域网直连 + STUN / TURN ({})", self.turn_url.trim()),
        }
    }

    fn from_env() -> Self {
        let Ok(raw) = std::env::var(ENV_ICE_SERVERS) else {
            return Self::default();
        };
        Self::parse_env_spec(&raw)
    }

    fn parse_env_spec(raw: &str) -> Self {
        let mut cfg = Self::default();
        for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if entry.starts_with("stun:") || entry.starts_with("stuns:") {
                if !cfg.stun_url.is_empty() {
                    cfg.stun_url.push(',');
                }
                cfg.stun_url.push_str(entry);
            } else if entry.starts_with("turn:") || entry.starts_with("turns:") {
                if let Some((base, query)) = entry.split_once('?') {
                    cfg.turn_url = base.to_string();
                    for pair in query.split('&') {
                        if let Some((k, v)) = pair.split_once('=') {
                            match k {
                                "user" | "username" => cfg.turn_username = v.to_string(),
                                "pass" | "password" | "credential" => {
                                    cfg.turn_credential = v.to_string();
                                }
                                _ => {}
                            }
                        }
                    }
                } else {
                    cfg.turn_url = entry.to_string();
                }
            }
        }
        cfg
    }
}

fn split_urls(raw: &str) -> Vec<String> {
    raw.split([',', ';', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ice_config_round_trips_through_settings() {
        let dir =
            std::env::temp_dir().join(format!("manis-pocket-ice-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db = dir.join("manispocket.db").to_string_lossy().into_owned();

        let mut settings = Settings::default();
        assert!(ScreenShareIceConfig::load(&settings).is_empty());

        let cfg = ScreenShareIceConfig {
            stun_url: "stun:stun.cloudflare.com:3478".into(),
            turn_url: "turn:relay.example.com:3478?transport=udp".into(),
            turn_username: "alice".into(),
            turn_credential: "secret".into(),
        };
        cfg.save(&mut settings, &db);

        let reloaded = Settings::load(&db);
        let loaded = ScreenShareIceConfig::load(&reloaded);
        assert_eq!(loaded, cfg);

        let servers = loaded.to_webrtc_ice_servers();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].urls, vec!["stun:stun.cloudflare.com:3478"]);
        assert_eq!(
            servers[1].urls,
            vec!["turn:relay.example.com:3478?transport=udp"]
        );
        assert_eq!(servers[1].username, "alice");
        assert_eq!(servers[1].credential, "secret");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_spec_parses_stun_and_turn_credentials() {
        let cfg = ScreenShareIceConfig::parse_env_spec(
            "stun:stun.example.org:3478,turn:turn.example.org:3478?user=u1&pass=p2",
        );
        assert_eq!(cfg.stun_url, "stun:stun.example.org:3478");
        assert_eq!(cfg.turn_url, "turn:turn.example.org:3478");
        assert_eq!(cfg.turn_username, "u1");
        assert_eq!(cfg.turn_credential, "p2");
    }
}
