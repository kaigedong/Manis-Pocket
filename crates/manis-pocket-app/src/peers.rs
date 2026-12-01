//! Paired devices, as the settings window needs them.
//!
//! The core hands the list over as JSON strings so the platform layer does not
//! have to agree on a struct; this module turns each one into something a person
//! can read — a name, a short identifier and whether it is connected.

use manis_pocket_core::chat::TrustTier;

/// One paired device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PairedPeer {
    pub(crate) peer_id: String,
    pub(crate) display_name: String,
    pub(crate) is_online: bool,
    pub(crate) trust_tier: TrustTier,
    pub(crate) addresses: Vec<String>,
    pub(crate) last_good_addr: Option<String>,
    pub(crate) auto_connect: bool,
}

impl PairedPeer {
    /// Parses one line of the core's peer list. Unknown or malformed entries are
    /// dropped rather than shown as raw JSON.
    pub(crate) fn from_json(line: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        let peer_id = value.get("peerId")?.as_str()?.to_string();
        if peer_id.is_empty() {
            return None;
        }
        let trust_tier = value
            .get("trustTier")
            .and_then(|v| v.as_str())
            .map(TrustTier::parse)
            .unwrap_or(TrustTier::SelfDevice);
        let addresses = value
            .get("addresses")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let last_good_addr = value
            .get("lastGoodAddr")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let auto_connect = value
            .get("autoConnect")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        Some(Self {
            peer_id,
            display_name: value
                .get("displayName")
                .and_then(|name| name.as_str())
                .unwrap_or_default()
                .to_string(),
            is_online: value
                .get("isOnline")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            trust_tier,
            addresses,
            last_good_addr,
            auto_connect,
        })
    }

    /// What to put on the row: the device name, or the start of its id when the
    /// peer never told us one.
    pub(crate) fn label(&self) -> String {
        let name = self.display_name.trim();
        if name.is_empty() {
            short_peer_id(&self.peer_id)
        } else {
            name.to_string()
        }
    }

    /// Short Chinese label describing this peer's trust tier.
    pub(crate) fn trust_label(&self) -> &'static str {
        match self.trust_tier {
            TrustTier::SelfDevice => "自用设备",
            TrustTier::Friend => "好友",
        }
    }

    /// Extracts all unique IPv4/host strings from this peer's persisted multi-NIC route book,
    /// placing `last_good_addr` first.
    pub(crate) fn known_hosts(&self) -> Vec<String> {
        let mut hosts = Vec::new();
        for raw in self.last_good_addr.iter().chain(self.addresses.iter()) {
            if let Some(ip) = extract_ip_from_multiaddr(raw)
                && !hosts.contains(&ip)
            {
                hosts.push(ip);
            }
        }
        hosts
    }

    /// Best known reachable host (preferring `last_good_addr`, then saved multi-NICs).
    pub(crate) fn preferred_host(&self) -> Option<String> {
        self.known_hosts().into_iter().next()
    }

    /// The line under the name: connection state, active NIC IP, and NIC count.
    pub(crate) fn detail(&self) -> String {
        let state = if self.is_online {
            "已连接"
        } else {
            "未连接"
        };
        let hosts = self.known_hosts();
        match hosts.as_slice() {
            [] => format!("{state} · {}", short_peer_id(&self.peer_id)),
            [only] => format!("{state} · {only}"),
            [first, ..] => format!("{state} · {first} (+{} 网卡)", hosts.len() - 1),
        }
    }
}

/// Extracts an IPv4 or IPv6 host string from a libp2p multiaddr such as `/ip4/192.168.3.12/tcp/31774`.
pub(crate) fn extract_ip_from_multiaddr(addr: &str) -> Option<String> {
    let mut parts = addr.split('/').filter(|s| !s.is_empty());
    while let Some(seg) = parts.next() {
        if seg == "ip4" || seg == "ip6" || seg == "dns4" {
            let host = parts.next()?.trim();
            if !host.is_empty() && host != "0.0.0.0" && host != "::" {
                return Some(host.to_string());
            }
        }
    }
    None
}

/// The first and last few characters of a peer id: long enough to tell devices
/// apart, short enough to fit in a settings row.
pub(crate) fn short_peer_id(peer_id: &str) -> String {
    let id = peer_id.trim();
    if id.len() <= 12 {
        return id.to_string();
    }
    format!("{}…{}", &id[..6], &id[id.len() - 4..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(peer_id: &str, name: &str, online: bool) -> String {
        format!(
            r#"{{"peerId":"{peer_id}","displayName":"{name}","isAdmin":false,"isOnline":{online}}}"#
        )
    }

    #[test]
    fn a_peer_row_reads_as_a_device() {
        let peer = PairedPeer::from_json(&json("12D3KooWAbCdEfGhIjKlMnOp", "Mac mini", true))
            .expect("parse");
        assert_eq!(peer.label(), "Mac mini");
        assert_eq!(peer.detail(), "已连接 · 12D3Ko…MnOp");
        assert!(peer.auto_connect);
    }

    #[test]
    fn a_nameless_peer_falls_back_to_its_id() {
        let peer =
            PairedPeer::from_json(&json("12D3KooWAbCdEfGhIjKlMnOp", "", false)).expect("parse");
        assert_eq!(peer.label(), "12D3Ko…MnOp");
        assert!(peer.detail().starts_with("未连接"));
    }

    #[test]
    fn multi_nic_routes_and_auto_connect_round_trip() {
        let peer = PairedPeer::from_json(
            r#"{"peerId":"12D3KooWMultiNic","displayName":"Omarchy2","isAdmin":false,"isOnline":true,"trustTier":"self_device","lastGoodAddr":"/ip4/192.168.3.12/tcp/31774","addresses":["/ip4/192.168.3.12/tcp/31774","/ip4/10.147.20.140/tcp/31774"],"autoConnect":false}"#,
        )
        .expect("parse multi-nic");
        assert!(!peer.auto_connect);
        assert_eq!(peer.preferred_host().as_deref(), Some("192.168.3.12"));
        assert_eq!(peer.known_hosts(), vec!["192.168.3.12", "10.147.20.140"]);
        assert_eq!(peer.detail(), "已连接 · 192.168.3.12 (+1 网卡)");
    }

    #[test]
    fn malformed_peers_are_dropped_not_shown() {
        assert!(PairedPeer::from_json("not json").is_none());
        assert!(PairedPeer::from_json(r#"{"displayName":"x"}"#).is_none());
        assert!(PairedPeer::from_json(r#"{"peerId":""}"#).is_none());
    }

    #[test]
    fn short_ids_keep_short_ones_whole() {
        assert_eq!(short_peer_id("abc"), "abc");
        assert_eq!(short_peer_id("12D3KooWAbCdEfGhIjKlMnOp"), "12D3Ko…MnOp");
    }

    #[test]
    fn trust_tier_defaults_to_self_device_and_parses_friend() {
        let legacy = PairedPeer::from_json(&json("12D3KooWAbCdEfGhIjKlMnOp", "Mac", true))
            .expect("parse legacy");
        assert_eq!(legacy.trust_tier, TrustTier::SelfDevice);
        assert_eq!(legacy.trust_label(), "自用设备");

        let friend = PairedPeer::from_json(
            r#"{"peerId":"12D3KooWFriend","displayName":"同事","isAdmin":false,"isOnline":true,"trustTier":"friend"}"#,
        )
        .expect("parse friend");
        assert_eq!(friend.trust_tier, TrustTier::Friend);
        assert_eq!(friend.trust_label(), "好友");
    }
}
