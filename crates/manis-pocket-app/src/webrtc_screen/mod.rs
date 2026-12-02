//! Built-in WebRTC high-FPS (60 FPS) screen-sharing subsystem.
//!
//! Architecture:
//! 1. **Signaling**: Exchanged directly over the authenticated Ed25519 libp2p
//!    connection (`ScreenShareSignal`), requiring zero signaling servers.
//! 2. **Transport**: `webrtc` (ICE + DTLS + SRTP + H.264 RTP + RTCP PLI + DataChannel).
//!    On a LAN or overlay VPN, ICE connects directly via `host` candidates (~15–40 ms).
//!    Optional STUN/TURN servers can be configured in Settings for cross-NAT traversal
//!    and relay fallback.
//! 3. **Media pipeline**:
//!    - macOS host: `ScreenCaptureKit` GPU-scaled `NV12` → `VideoToolbox` hardware H.264.
//!    - Linux/Windows host: X11/Wayland/GDI → SIMD `yuvutils-rs` → `openh264` H.264.
//!    - All desktop viewers: `openh264` H.264 decode → SIMD `yuvutils-rs` → `BGRA`
//!      `RenderImage` (matching GPUI's native `BGRA8Unorm` texture layout directly).

pub(crate) mod capture;
pub(crate) mod codec;
pub(crate) mod config;
pub(crate) mod session;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use manis_pocket_core::history::HistoryManager;

pub(crate) use config::ScreenShareIceConfig;
pub(crate) use session::{
    SIGNAL_ERROR, SIGNAL_ICE_CANDIDATE, SIGNAL_OFFER, SignalSender, ViewerEvent, WebRtcHostSession,
    WebRtcViewerSession,
};

struct ActiveHostEntry {
    session: Arc<WebRtcHostSession>,
}

struct ActiveViewerEntry {
    session: Arc<WebRtcViewerSession>,
    signal_out: SignalSender,
    event_tx: futures::channel::mpsc::UnboundedSender<ViewerEvent>,
}

#[derive(Default)]
struct ScreenHubState {
    hosts: HashMap<String, ActiveHostEntry>,
    viewers: HashMap<String, ActiveViewerEntry>,
    /// Signals that arrived for a viewer session before `register_viewer` ran.
    orphaned_viewer_signals: HashMap<String, Vec<(String, String)>>,
}

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static HUB: OnceLock<Mutex<ScreenHubState>> = OnceLock::new();

fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("manis-webrtc")
            .build()
            .expect("failed to build WebRTC tokio runtime")
    })
}

fn hub() -> &'static Mutex<ScreenHubState> {
    HUB.get_or_init(|| Mutex::new(ScreenHubState::default()))
}

/// Starts a WebRTC Host session in response to a `SelfDevice` `ScreenShareRequested` event.
pub(crate) fn start_host_session(
    history: Arc<HistoryManager>,
    peer_id: String,
    session_id: String,
    ice_config: ScreenShareIceConfig,
) {
    // Stop any previous host session with the same ID first.
    stop_session(&session_id);

    let signal_out: SignalSender = {
        let hist = history.clone();
        let peer = peer_id.clone();
        let sid = session_id.clone();
        Arc::new(move |kind, payload| {
            hist.send_screen_share_signal(&peer, &sid, kind, payload);
        })
    };

    runtime().spawn(async move {
        match WebRtcHostSession::start(&ice_config, signal_out.clone()).await {
            Ok(host) => {
                let host = Arc::new(host);
                if let Ok(mut guard) = hub().lock() {
                    guard
                        .hosts
                        .insert(session_id, ActiveHostEntry { session: host });
                }
            }
            Err(err) => {
                log::warn!("WebRTC host start failed for {session_id}: {err}");
                signal_out(SIGNAL_ERROR, &err);
            }
        }
    });
}

/// Starts a WebRTC Viewer session and attaches it to receive signals for `session_id`.
pub(crate) fn start_viewer_session(
    history: Arc<HistoryManager>,
    peer_id: String,
    session_id: String,
    ice_config: ScreenShareIceConfig,
    paused_flag: Arc<std::sync::atomic::AtomicBool>,
    event_tx: futures::channel::mpsc::UnboundedSender<ViewerEvent>,
) {
    stop_viewer(&session_id);

    let signal_out: SignalSender = {
        let hist = history.clone();
        let peer = peer_id.clone();
        let sid = session_id.clone();
        Arc::new(move |kind, payload| {
            hist.send_screen_share_signal(&peer, &sid, kind, payload);
        })
    };

    runtime().spawn(async move {
        match WebRtcViewerSession::new(
            &ice_config,
            signal_out.clone(),
            paused_flag,
            event_tx.clone(),
        )
        .await
        {
            Ok(viewer) => {
                let viewer = Arc::new(viewer);
                let early = if let Ok(mut guard) = hub().lock() {
                    let buffered = guard
                        .orphaned_viewer_signals
                        .remove(&session_id)
                        .unwrap_or_default();
                    guard.viewers.insert(
                        session_id.clone(),
                        ActiveViewerEntry {
                            session: viewer.clone(),
                            signal_out: signal_out.clone(),
                            event_tx: event_tx.clone(),
                        },
                    );
                    buffered
                } else {
                    Vec::new()
                };

                for (kind, payload) in early {
                    viewer
                        .handle_signal(&kind, &payload, &signal_out, &event_tx)
                        .await;
                }
            }
            Err(err) => {
                let _ = event_tx
                    .unbounded_send(ViewerEvent::Status(format!("WebRTC 初始化失败：{err}")));
            }
        }
    });
}

/// Routes an incoming libp2p `ScreenShareSignal` to the matching Host or Viewer WebRTC session.
pub(crate) fn handle_incoming_signal(session_id: &str, kind: &str, payload: &str) {
    let kind_owned = kind.to_string();
    let payload_owned = payload.to_string();
    let sid = session_id.to_string();

    // Offer and host errors are always aimed at the viewer; Answer is always aimed at the host;
    // ICE candidates are routed to whichever side owns `session_id` on this device.
    let (host_target, viewer_target) = if let Ok(mut guard) = hub().lock() {
        let host = if kind != SIGNAL_OFFER && kind != SIGNAL_ERROR {
            guard.hosts.get(&sid).map(|e| e.session.clone())
        } else {
            None
        };
        let viewer = if kind != session::SIGNAL_ANSWER {
            guard
                .viewers
                .get(&sid)
                .map(|e| (e.session.clone(), e.signal_out.clone(), e.event_tx.clone()))
        } else {
            None
        };

        // If `webrtc_offer` or an early `ice_candidate` arrives before `screen_window::open`
        // finishes creating the viewer, buffer it briefly so nothing is dropped.
        if host.is_none()
            && viewer.is_none()
            && (kind == SIGNAL_OFFER || kind == SIGNAL_ICE_CANDIDATE || kind == SIGNAL_ERROR)
        {
            let queue = guard
                .orphaned_viewer_signals
                .entry(sid.clone())
                .or_default();
            if queue.len() < 64 {
                queue.push((kind_owned.clone(), payload_owned.clone()));
            }
        }
        (host, viewer)
    } else {
        (None, None)
    };

    if let Some(host) = host_target {
        let k = kind_owned.clone();
        let p = payload_owned.clone();
        runtime().spawn(async move {
            host.handle_signal(&k, &p).await;
        });
    }
    if let Some((viewer, sig, tx)) = viewer_target {
        let k = kind_owned;
        let p = payload_owned;
        runtime().spawn(async move {
            viewer.handle_signal(&k, &p, &sig, &tx).await;
        });
    }
}

/// Stops any active Host or Viewer WebRTC session associated with `session_id`.
pub(crate) fn stop_session(session_id: &str) {
    let (host, viewer) = if let Ok(mut guard) = hub().lock() {
        guard.orphaned_viewer_signals.remove(session_id);
        let h = guard.hosts.remove(session_id).map(|e| e.session);
        let v = guard.viewers.remove(session_id).map(|e| e.session);
        (h, v)
    } else {
        (None, None)
    };
    if let Some(h) = host {
        runtime().spawn(async move {
            h.close().await;
        });
    }
    if let Some(v) = viewer {
        runtime().spawn(async move {
            v.close().await;
        });
    }
}

/// Stops only the active Viewer WebRTC session for `session_id`.
pub(crate) fn stop_viewer(session_id: &str) {
    let viewer = if let Ok(mut guard) = hub().lock() {
        guard.viewers.remove(session_id).map(|e| e.session)
    } else {
        None
    };
    if let Some(v) = viewer {
        runtime().spawn(async move {
            v.close().await;
        });
    }
}
