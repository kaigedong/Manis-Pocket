//! WebRTC Host & Viewer peer-connection engines for 60 FPS low-latency screen sharing.
//!
//! Signaling (`webrtc_offer`, `webrtc_answer`, `ice_candidate`) runs over the
//! authenticated Ed25519 libp2p channel (`ScreenShareSignal`), so LAN peers connect
//! directly via ICE `host` candidates with zero external servers, while cross-NAT
//! peers can seamlessly traverse NAT or relay via optional STUN/TURN servers.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use gpui_kit::RenderImage;
use tokio::sync::mpsc;
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_H264, MediaEngine};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtp::codecs::h264::H264Packet;
use webrtc::rtp::packetizer::Depacketizer as _;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::track::track_local::TrackLocal;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

use super::capture::{self, CaptureHandle, DEFAULT_MAX_WIDTH, DEFAULT_TARGET_FPS};
use super::codec::{EncodedVideoFrame, H264Decoder};
use super::config::ScreenShareIceConfig;

/// Signal kind constants exchanged over `ChatWireRequest::ScreenShareSignal`.
pub(crate) const SIGNAL_OFFER: &str = "webrtc_offer";
pub(crate) const SIGNAL_ANSWER: &str = "webrtc_answer";
pub(crate) const SIGNAL_ICE_CANDIDATE: &str = "ice_candidate";
pub(crate) const SIGNAL_ERROR: &str = "webrtc_error";

/// Callback used by Host/Viewer WebRTC sessions to send `(kind, payload)` over libp2p.
pub(crate) type SignalSender = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Events pushed from a running [`WebRtcViewerSession`] to the GPUI viewer window.
pub(crate) enum ViewerEvent {
    Frame {
        image: Arc<RenderImage>,
        width: u32,
        height: u32,
        fps: f32,
        rtt_ms: Option<u64>,
        decode_ms: u64,
        route_label: String,
    },
    Status(String),
    Stopped(String),
}

fn build_webrtc_api() -> Result<webrtc::api::API, String> {
    let mut media_engine = MediaEngine::default();
    media_engine
        .register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_H264.to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line:
                        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                            .to_owned(),
                    rtcp_feedback: vec![],
                },
                payload_type: 96,
                ..Default::default()
            },
            RTPCodecType::Video,
        )
        .map_err(|e| format!("failed to register H.264 codec: {e}"))?;

    let mut registry = Registry::new();
    registry = register_default_interceptors(registry, &mut media_engine)
        .map_err(|e| format!("failed to register WebRTC interceptors: {e}"))?;

    Ok(APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .build())
}

fn unix_micros_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

async fn resolve_route_label(pc: &RTCPeerConnection) -> String {
    let Some(pair) = pc
        .sctp()
        .transport()
        .ice_transport()
        .get_selected_candidate_pair()
        .await
    else {
        return "WebRTC 直连".to_string();
    };
    let local_ty = pair.local.typ;
    let remote_ty = pair.remote.typ;
    let remote_ip = &pair.remote.address;
    if local_ty == RTCIceCandidateType::Relay || remote_ty == RTCIceCandidateType::Relay {
        format!("WebRTC · TURN 中转 ({remote_ip})")
    } else if local_ty == RTCIceCandidateType::Srflx
        || remote_ty == RTCIceCandidateType::Srflx
        || local_ty == RTCIceCandidateType::Prflx
        || remote_ty == RTCIceCandidateType::Prflx
    {
        format!("WebRTC · STUN 穿透 ({remote_ip})")
    } else {
        format!("WebRTC · 局域网直连 ({remote_ip})")
    }
}

/// Outgoing WebRTC screen-sharing Host session (captures local display & streams H.264 RTP).
pub(crate) struct WebRtcHostSession {
    pc: Arc<RTCPeerConnection>,
    stop: Arc<AtomicBool>,
    remote_desc_set: Arc<AtomicBool>,
    pending_candidates: Arc<Mutex<Vec<RTCIceCandidateInit>>>,
    capture: Mutex<Option<CaptureHandle>>,
}

impl WebRtcHostSession {
    /// Starts a live WebRTC Host session streaming the local display to a paired `SelfDevice`.
    pub(crate) async fn start(
        ice_config: &ScreenShareIceConfig,
        signal_out: SignalSender,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let force_keyframe = Arc::new(AtomicBool::new(true));
        // Tight 2-frame buffer prevents stale encoded frames from adding latency.
        let (frame_tx, frame_rx) = mpsc::channel::<EncodedVideoFrame>(2);

        let capture = capture::start_encoded_capture(
            DEFAULT_TARGET_FPS,
            DEFAULT_MAX_WIDTH,
            force_keyframe.clone(),
            stop.clone(),
            frame_tx,
        )?;

        Self::start_with_frame_source(
            ice_config,
            signal_out,
            stop,
            force_keyframe,
            frame_rx,
            Some(capture),
        )
        .await
    }

    /// Starts a WebRTC Host session driven by an arbitrary encoded H.264 frame channel
    /// (used both by [`Self::start`] and loopback integration tests).
    pub(crate) async fn start_with_frame_source(
        ice_config: &ScreenShareIceConfig,
        signal_out: SignalSender,
        stop: Arc<AtomicBool>,
        force_keyframe: Arc<AtomicBool>,
        mut frame_rx: mpsc::Receiver<EncodedVideoFrame>,
        capture: Option<CaptureHandle>,
    ) -> Result<Self, String> {
        let api = build_webrtc_api()?;
        let config = RTCConfiguration {
            ice_servers: ice_config.to_webrtc_ice_servers(),
            ..Default::default()
        };
        let pc = Arc::new(
            api.new_peer_connection(config)
                .await
                .map_err(|e| format!("failed to create WebRTC host PeerConnection: {e}"))?,
        );

        let video_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_H264.to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line:
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                        .to_owned(),
                rtcp_feedback: vec![],
            },
            "manis-screen-video".to_owned(),
            "manis-pocket-screen".to_owned(),
        ));

        let rtp_sender = pc
            .add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .map_err(|e| format!("failed to add H.264 video track: {e}"))?;

        // Read RTCP feedback (PLI / FIR) so the encoder emits an instant IDR keyframe on loss.
        let kf_rtcp = force_keyframe.clone();
        let stop_rtcp = stop.clone();
        tokio::spawn(async move {
            let mut rtcp_buf = vec![0u8; 1500];
            while !stop_rtcp.load(Ordering::Acquire) {
                match rtp_sender.read(&mut rtcp_buf).await {
                    Ok((packets, _)) => {
                        for pkt in packets {
                            if pkt
                                .as_any()
                                .downcast_ref::<PictureLossIndication>()
                                .is_some()
                                || pkt.as_any().downcast_ref::<FullIntraRequest>().is_some()
                            {
                                kf_rtcp.store(true, Ordering::Release);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        // Create lightweight control DataChannel for real-time RTT ping/pong.
        if let Ok(dc) = pc.create_data_channel("control", None).await {
            let dc_reply = dc.clone();
            dc.on_message(Box::new(move |msg: DataChannelMessage| {
                let dc_inner = dc_reply.clone();
                Box::pin(async move {
                    if msg.is_string
                        && let Ok(text) = std::str::from_utf8(&msg.data)
                        && let Some(ts) = text.strip_prefix("ping:")
                    {
                        let _ = dc_inner.send_text(format!("pong:{ts}")).await;
                    }
                })
            }));
        }

        // Stream local ICE candidates via libp2p (Trickle ICE).
        let sig_ice = signal_out.clone();
        pc.on_ice_candidate(Box::new(move |candidate| {
            let sig = sig_ice.clone();
            Box::pin(async move {
                if let Some(cand) = candidate
                    && let Ok(init) = cand.to_json()
                    && let Ok(json) = serde_json::to_string(&init)
                {
                    sig(SIGNAL_ICE_CANDIDATE, &json);
                }
            })
        }));

        // Force an immediate keyframe as soon as ICE + DTLS reaches Connected.
        let connected = Arc::new(AtomicBool::new(false));
        let connected_cb = connected.clone();
        let kf_cb = force_keyframe.clone();
        let stop_state = stop.clone();
        pc.on_peer_connection_state_change(Box::new(move |state| {
            let connected_inner = connected_cb.clone();
            let kf_inner = kf_cb.clone();
            let stop_inner = stop_state.clone();
            Box::pin(async move {
                match state {
                    RTCPeerConnectionState::Connected => {
                        connected_inner.store(true, Ordering::Release);
                        kf_inner.store(true, Ordering::Release);
                    }
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        connected_inner.store(false, Ordering::Release);
                        stop_inner.store(true, Ordering::Release);
                    }
                    _ => {}
                }
            })
        }));

        // Create SDP Offer and send immediately over libp2p.
        let offer = pc
            .create_offer(None)
            .await
            .map_err(|e| format!("failed to create WebRTC offer: {e}"))?;
        pc.set_local_description(offer.clone())
            .await
            .map_err(|e| format!("failed to set host local description: {e}"))?;
        let offer_json = serde_json::to_string(&offer)
            .map_err(|e| format!("failed to serialize WebRTC offer: {e}"))?;
        signal_out(SIGNAL_OFFER, &offer_json);

        // Pump encoded H.264 frames directly into WebRTC SRTP/RTP once connected.
        let stop_pump = stop.clone();
        let connected_pump = connected.clone();
        let track_pump = video_track.clone();
        tokio::spawn(async move {
            let mut last_keyframe: Option<EncodedVideoFrame> = None;
            let mut sent_first_after_connect = false;
            while !stop_pump.load(Ordering::Acquire) {
                match tokio::time::timeout(Duration::from_millis(200), frame_rx.recv()).await {
                    Ok(Some(frame)) => {
                        if frame.is_keyframe {
                            last_keyframe = Some(frame.clone());
                        }
                        if !connected_pump.load(Ordering::Acquire) {
                            continue;
                        }
                        if !sent_first_after_connect
                            && !frame.is_keyframe
                            && let Some(kf) = last_keyframe.as_ref()
                        {
                            let _ = track_pump
                                .write_sample(&Sample {
                                    data: kf.data.clone(),
                                    duration: kf.duration,
                                    ..Default::default()
                                })
                                .await;
                            sent_first_after_connect = true;
                        }
                        if frame.is_keyframe {
                            sent_first_after_connect = true;
                        }
                        let _ = track_pump
                            .write_sample(&Sample {
                                data: frame.data,
                                duration: frame.duration,
                                ..Default::default()
                            })
                            .await;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        if connected_pump.load(Ordering::Acquire)
                            && !sent_first_after_connect
                            && let Some(kf) = last_keyframe.as_ref()
                        {
                            let _ = track_pump
                                .write_sample(&Sample {
                                    data: kf.data.clone(),
                                    duration: kf.duration,
                                    ..Default::default()
                                })
                                .await;
                            sent_first_after_connect = true;
                        }
                    }
                }
            }
        });

        Ok(Self {
            pc,
            stop,
            remote_desc_set: Arc::new(AtomicBool::new(false)),
            pending_candidates: Arc::new(Mutex::new(Vec::new())),
            capture: Mutex::new(capture),
        })
    }

    /// Handles an incoming WebRTC signaling envelope (`webrtc_answer` or `ice_candidate`).
    pub(crate) async fn handle_signal(&self, kind: &str, payload: &str) {
        match kind {
            SIGNAL_ANSWER => {
                if let Ok(answer) = serde_json::from_str::<RTCSessionDescription>(payload)
                    && self.pc.set_remote_description(answer).await.is_ok()
                {
                    self.remote_desc_set.store(true, Ordering::Release);
                    let queued: Vec<RTCIceCandidateInit> = self
                        .pending_candidates
                        .lock()
                        .map(|mut g| std::mem::take(&mut *g))
                        .unwrap_or_default();
                    for cand in queued {
                        let _ = self.pc.add_ice_candidate(cand).await;
                    }
                }
            }
            SIGNAL_ICE_CANDIDATE => {
                if let Ok(cand) = serde_json::from_str::<RTCIceCandidateInit>(payload) {
                    if self.remote_desc_set.load(Ordering::Acquire) {
                        let _ = self.pc.add_ice_candidate(cand).await;
                    } else if let Ok(mut guard) = self.pending_candidates.lock() {
                        guard.push(cand);
                    }
                }
            }
            _ => {}
        }
    }

    /// Gracefully stops capture and closes the WebRTC PeerConnection.
    pub(crate) async fn close(&self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut guard) = self.capture.lock() {
            let _ = guard.take();
        }
        let _ = self.pc.close().await;
    }
}

impl Drop for WebRtcHostSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Incoming WebRTC screen-sharing Viewer session (receives H.264 RTP, decodes to BGRA `RenderImage`).
pub(crate) struct WebRtcViewerSession {
    pc: Arc<RTCPeerConnection>,
    stop: Arc<AtomicBool>,
    remote_desc_set: Arc<AtomicBool>,
    pending_candidates: Arc<Mutex<Vec<RTCIceCandidateInit>>>,
}

impl WebRtcViewerSession {
    /// Creates a new Viewer session ready to accept `webrtc_offer` and `ice_candidate` signals.
    pub(crate) async fn new(
        ice_config: &ScreenShareIceConfig,
        signal_out: SignalSender,
        paused_flag: Arc<AtomicBool>,
        event_tx: futures::channel::mpsc::UnboundedSender<ViewerEvent>,
    ) -> Result<Self, String> {
        let api = build_webrtc_api()?;
        let config = RTCConfiguration {
            ice_servers: ice_config.to_webrtc_ice_servers(),
            ..Default::default()
        };
        let pc = Arc::new(
            api.new_peer_connection(config)
                .await
                .map_err(|e| format!("failed to create WebRTC viewer PeerConnection: {e}"))?,
        );
        let stop = Arc::new(AtomicBool::new(false));
        let rtt_ms = Arc::new(AtomicU64::new(u64::MAX));
        let route_label = Arc::new(Mutex::new("WebRTC 直连中".to_string()));

        // Stream local ICE candidates via libp2p (Trickle ICE).
        let sig_ice = signal_out.clone();
        pc.on_ice_candidate(Box::new(move |candidate| {
            let sig = sig_ice.clone();
            Box::pin(async move {
                if let Some(cand) = candidate
                    && let Ok(init) = cand.to_json()
                    && let Ok(json) = serde_json::to_string(&init)
                {
                    sig(SIGNAL_ICE_CANDIDATE, &json);
                }
            })
        }));

        // Track connection state & selected ICE candidate pair (LAN host vs STUN vs TURN).
        let pc_state = pc.clone();
        let route_state = route_label.clone();
        let tx_state = event_tx.clone();
        let stop_state = stop.clone();
        pc.on_peer_connection_state_change(Box::new(move |state| {
            let pc_inner = pc_state.clone();
            let route_inner = route_state.clone();
            let tx_inner = tx_state.clone();
            let stop_inner = stop_state.clone();
            Box::pin(async move {
                match state {
                    RTCPeerConnectionState::Connecting => {
                        let _ = tx_inner
                            .unbounded_send(ViewerEvent::Status("WebRTC ICE 握手中…".into()));
                    }
                    RTCPeerConnectionState::Connected => {
                        let label = resolve_route_label(&pc_inner).await;
                        if let Ok(mut g) = route_inner.lock() {
                            *g = label.clone();
                        }
                        let _ = tx_inner.unbounded_send(ViewerEvent::Status(label));
                    }
                    RTCPeerConnectionState::Failed => {
                        stop_inner.store(true, Ordering::Release);
                        let _ = tx_inner.unbounded_send(ViewerEvent::Status(
                            "WebRTC 连接失败（跨网请检查设置中的 STUN/TURN 中转）".into(),
                        ));
                    }
                    RTCPeerConnectionState::Closed => {
                        stop_inner.store(true, Ordering::Release);
                    }
                    _ => {}
                }
            })
        }));

        // Handle DataChannel ping/pong for accurate end-to-end RTT display.
        let rtt_dc = rtt_ms.clone();
        let stop_dc = stop.clone();
        pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
            let rtt_inner = rtt_dc.clone();
            let stop_inner = stop_dc.clone();
            Box::pin(async move {
                if dc.label() != "control" {
                    return;
                }
                let rtt_msg = rtt_inner.clone();
                dc.on_message(Box::new(move |msg: DataChannelMessage| {
                    let rtt_slot = rtt_msg.clone();
                    Box::pin(async move {
                        if msg.is_string
                            && let Ok(text) = std::str::from_utf8(&msg.data)
                            && let Some(raw_ts) = text.strip_prefix("pong:")
                            && let Ok(sent_us) = raw_ts.parse::<u64>()
                        {
                            let now_us = unix_micros_now();
                            let elapsed_ms = now_us.saturating_sub(sent_us) / 1000;
                            rtt_slot.store(elapsed_ms, Ordering::Relaxed);
                        }
                    })
                }));

                let dc_ping = dc.clone();
                let stop_ping = stop_inner.clone();
                dc.on_open(Box::new(move || {
                    let dc_loop = dc_ping.clone();
                    let stop_loop = stop_ping.clone();
                    Box::pin(async move {
                        while !stop_loop.load(Ordering::Acquire) {
                            let ts = unix_micros_now();
                            if dc_loop.send_text(format!("ping:{ts}")).await.is_err() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(300)).await;
                        }
                    })
                }));
            })
        }));

        // Handle incoming H.264 RTP video track.
        let pc_track = pc.clone();
        let stop_track = stop.clone();
        let rtt_track = rtt_ms.clone();
        let route_track = route_label.clone();
        let tx_track = event_tx.clone();
        let paused_track = paused_flag.clone();
        pc.on_track(Box::new(move |track, _, _| {
            let pc_inner = pc_track.clone();
            let stop_inner = stop_track.clone();
            let rtt_inner = rtt_track.clone();
            let route_inner = route_track.clone();
            let tx_inner = tx_track.clone();
            let paused_inner = paused_track.clone();
            Box::pin(async move {
                let ssrc = track.ssrc();
                // Keep decode queue bounded to 2 access units (~33ms max) so latency never drifts.
                let (au_tx, au_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(2);
                let (pli_tx, mut pli_rx) = mpsc::channel::<()>(4);

                // Dedicated blocking H.264 decode + SIMD BGRA thread (keeps Tokio free!).
                let stop_dec = stop_inner.clone();
                let rtt_dec = rtt_inner.clone();
                let route_dec = route_inner.clone();
                let tx_dec = tx_inner.clone();
                let paused_dec = paused_inner.clone();
                let pli_dec = pli_tx.clone();
                let _ = std::thread::Builder::new()
                    .name("manis-h264-decode".into())
                    .spawn(move || {
                        let Ok(mut decoder) = H264Decoder::new() else {
                            let _ = tx_dec.unbounded_send(ViewerEvent::Stopped(
                                "初始化 H.264 解码器失败".into(),
                            ));
                            return;
                        };
                        let mut window_started = Instant::now();
                        let mut window_frames = 0u32;
                        let mut measured_fps = 0.0f32;

                        while !stop_dec.load(Ordering::Acquire) {
                            let Ok(annexb) = au_rx.recv_timeout(Duration::from_millis(200)) else {
                                continue;
                            };
                            let decode_started = Instant::now();
                            match decoder.decode_annexb(&annexb) {
                                Ok(Some(frame)) => {
                                    window_frames += 1;
                                    let win_elapsed = window_started.elapsed();
                                    if win_elapsed >= Duration::from_millis(500) {
                                        measured_fps =
                                            window_frames as f32 / win_elapsed.as_secs_f32();
                                        window_frames = 0;
                                        window_started = Instant::now();
                                    }
                                    if paused_dec.load(Ordering::Relaxed) {
                                        continue;
                                    }
                                    let decode_ms = decode_started.elapsed().as_millis() as u64;
                                    if let Some(image) = crate::icons::bgra_to_render_image(
                                        frame.width,
                                        frame.height,
                                        frame.bgra,
                                    ) {
                                        let raw_rtt = rtt_dec.load(Ordering::Relaxed);
                                        let rtt = (raw_rtt != u64::MAX).then_some(raw_rtt);
                                        let route = route_dec
                                            .lock()
                                            .map(|g| g.clone())
                                            .unwrap_or_else(|_| "WebRTC 直连".into());
                                        if tx_dec
                                            .unbounded_send(ViewerEvent::Frame {
                                                image,
                                                width: frame.width,
                                                height: frame.height,
                                                fps: measured_fps,
                                                rtt_ms: rtt,
                                                decode_ms,
                                                route_label: route,
                                            })
                                            .is_err()
                                        {
                                            break;
                                        }
                                    }
                                }
                                Ok(None) => {}
                                Err(_) => {
                                    let _ = pli_dec.try_send(());
                                }
                            }
                        }
                    });

                // RTCP PLI sender task (initial keyframe request + throttled loss recovery).
                let pc_pli = pc_inner.clone();
                let stop_pli = stop_inner.clone();
                tokio::spawn(async move {
                    // Request an immediate IDR right when the video track attaches.
                    let _ = pc_pli
                        .write_rtcp(&[Box::new(PictureLossIndication {
                            sender_ssrc: 0,
                            media_ssrc: ssrc,
                        })])
                        .await;
                    let mut last_pli = Instant::now();
                    while !stop_pli.load(Ordering::Acquire) {
                        if pli_rx.recv().await.is_none() {
                            break;
                        }
                        if last_pli.elapsed() < Duration::from_millis(150) {
                            continue;
                        }
                        last_pli = Instant::now();
                        let _ = pc_pli
                            .write_rtcp(&[Box::new(PictureLossIndication {
                                sender_ssrc: 0,
                                media_ssrc: ssrc,
                            })])
                            .await;
                    }
                });

                // RTP packet reader -> H.264 depacketizer -> Annex-B access unit reassembler.
                let mut depacketizer = H264Packet::default();
                let mut au_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
                let mut current_ts: Option<u32> = None;
                let mut last_seq: Option<u16> = None;
                let mut corrupted = false;

                while !stop_inner.load(Ordering::Acquire) {
                    let Ok((pkt, _)) = track.read_rtp().await else {
                        break;
                    };
                    if pkt.payload.is_empty() {
                        continue;
                    }
                    let seq = pkt.header.sequence_number;
                    if let Some(prev) = last_seq
                        && seq != prev.wrapping_add(1)
                    {
                        corrupted = true;
                        au_buf.clear();
                        let _ = pli_tx.try_send(());
                    }
                    last_seq = Some(seq);

                    let ts = pkt.header.timestamp;
                    if let Some(prev_ts) = current_ts
                        && ts != prev_ts
                    {
                        if !corrupted && !au_buf.is_empty() {
                            let frame_bytes = std::mem::take(&mut au_buf);
                            let _ = au_tx.try_send(frame_bytes);
                        } else {
                            au_buf.clear();
                        }
                        corrupted = false;
                    }
                    current_ts = Some(ts);

                    match depacketizer.depacketize(&pkt.payload) {
                        Ok(nalu) if !nalu.is_empty() => {
                            if !corrupted {
                                au_buf.extend_from_slice(&nalu);
                            }
                        }
                        Ok(_) => {}
                        Err(_) => {
                            corrupted = true;
                            au_buf.clear();
                            let _ = pli_tx.try_send(());
                        }
                    }

                    if pkt.header.marker {
                        if !corrupted && !au_buf.is_empty() {
                            let frame_bytes = std::mem::take(&mut au_buf);
                            let _ = au_tx.try_send(frame_bytes);
                        } else {
                            au_buf.clear();
                        }
                        corrupted = false;
                        current_ts = None;
                    }
                }
            })
        }));

        Ok(Self {
            pc,
            stop,
            remote_desc_set: Arc::new(AtomicBool::new(false)),
            pending_candidates: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Handles an incoming WebRTC signaling message (`webrtc_offer`, `ice_candidate`, `webrtc_error`).
    pub(crate) async fn handle_signal(
        &self,
        kind: &str,
        payload: &str,
        signal_out: &SignalSender,
        event_tx: &futures::channel::mpsc::UnboundedSender<ViewerEvent>,
    ) {
        match kind {
            SIGNAL_OFFER => {
                let Ok(offer) = serde_json::from_str::<RTCSessionDescription>(payload) else {
                    return;
                };
                if let Err(err) = self.pc.set_remote_description(offer).await {
                    let _ = event_tx.unbounded_send(ViewerEvent::Status(format!(
                        "WebRTC 远端 SDP 解析失败：{err}"
                    )));
                    return;
                }
                self.remote_desc_set.store(true, Ordering::Release);
                let queued: Vec<RTCIceCandidateInit> = self
                    .pending_candidates
                    .lock()
                    .map(|mut g| std::mem::take(&mut *g))
                    .unwrap_or_default();
                for cand in queued {
                    let _ = self.pc.add_ice_candidate(cand).await;
                }
                let Ok(answer) = self.pc.create_answer(None).await else {
                    return;
                };
                if self.pc.set_local_description(answer.clone()).await.is_ok()
                    && let Ok(json) = serde_json::to_string(&answer)
                {
                    signal_out(SIGNAL_ANSWER, &json);
                }
            }
            SIGNAL_ICE_CANDIDATE => {
                if let Ok(cand) = serde_json::from_str::<RTCIceCandidateInit>(payload) {
                    if self.remote_desc_set.load(Ordering::Acquire) {
                        let _ = self.pc.add_ice_candidate(cand).await;
                    } else if let Ok(mut guard) = self.pending_candidates.lock() {
                        guard.push(cand);
                    }
                }
            }
            SIGNAL_ERROR => {
                let _ = event_tx.unbounded_send(ViewerEvent::Status(payload.to_string()));
            }
            _ => {}
        }
    }

    /// Stops decoding and closes the WebRTC PeerConnection.
    pub(crate) async fn close(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.pc.close().await;
    }
}

impl Drop for WebRtcViewerSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Converts a single `Bytes` slice safely in tests or helpers.
#[allow(dead_code)]
fn _assert_send_sync() {
    fn check<T: Send>() {}
    check::<WebRtcHostSession>();
    check::<WebRtcViewerSession>();
    let _ = Bytes::new();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webrtc_screen::codec::SoftwareH264Encoder;
    use futures::StreamExt as _;

    #[tokio::test]
    async fn webrtc_h264_loopback_transfers_frame_with_accurate_colors() {
        let ice = ScreenShareIceConfig::default();
        let (host_to_viewer_tx, mut host_to_viewer_rx) =
            mpsc::unbounded_channel::<(String, String)>();
        let (viewer_to_host_tx, mut viewer_to_host_rx) =
            mpsc::unbounded_channel::<(String, String)>();

        let host_sig: SignalSender = Arc::new(move |kind, payload| {
            let _ = host_to_viewer_tx.send((kind.to_string(), payload.to_string()));
        });
        let viewer_sig: SignalSender = Arc::new(move |kind, payload| {
            let _ = viewer_to_host_tx.send((kind.to_string(), payload.to_string()));
        });

        let (event_tx, mut event_rx) = futures::channel::mpsc::unbounded::<ViewerEvent>();
        let paused = Arc::new(AtomicBool::new(false));
        let viewer = Arc::new(
            WebRtcViewerSession::new(&ice, viewer_sig.clone(), paused, event_tx.clone())
                .await
                .expect("create viewer"),
        );

        let (frame_tx, frame_rx) = mpsc::channel::<EncodedVideoFrame>(8);
        let host_stop = Arc::new(AtomicBool::new(false));
        let force_kf = Arc::new(AtomicBool::new(true));
        let host = Arc::new(
            WebRtcHostSession::start_with_frame_source(
                &ice,
                host_sig,
                host_stop.clone(),
                force_kf,
                frame_rx,
                None,
            )
            .await
            .expect("create host"),
        );

        // Relay signaling in both directions (simulating libp2p).
        let viewer_rel = viewer.clone();
        let viewer_sig_rel = viewer_sig.clone();
        let event_tx_rel = event_tx.clone();
        let h2v_task = tokio::spawn(async move {
            while let Some((k, p)) = host_to_viewer_rx.recv().await {
                viewer_rel
                    .handle_signal(&k, &p, &viewer_sig_rel, &event_tx_rel)
                    .await;
            }
        });
        let host_rel = host.clone();
        let v2h_task = tokio::spawn(async move {
            while let Some((k, p)) = viewer_to_host_rx.recv().await {
                host_rel.handle_signal(&k, &p).await;
            }
        });

        // Feed warm-orange H.264 frames at 30fps until the viewer receives and decodes one.
        let producer = tokio::spawn(async move {
            let (w, h) = (320u32, 180u32);
            let mut bgra = Vec::with_capacity((w * h * 4) as usize);
            for _ in 0..(w * h) {
                // Warm orange in GPUI BGRA: B=20, G=120, R=240, A=255.
                bgra.extend_from_slice(&[20, 120, 240, 255]);
            }
            let mut enc = SoftwareH264Encoder::new(w, h, 30, 2_000_000).expect("encoder");
            for i in 0..90u32 {
                if let Ok(Some(frame)) = enc.encode_bgra(&bgra, i % 10 == 0)
                    && frame_tx.send(frame).await.is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(33)).await;
            }
        });

        let mut received_frame = None;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), event_rx.next()).await {
                Ok(Some(ViewerEvent::Frame {
                    image,
                    width,
                    height,
                    route_label,
                    ..
                })) => {
                    received_frame = Some((image, width, height, route_label));
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {}
            }
        }

        let (image, w, h, route_label) =
            received_frame.expect("viewer must receive decoded WebRTC H.264 frame over loopback");
        assert_eq!((w, h), (320, 180));
        assert!(
            route_label.contains("WebRTC"),
            "unexpected route label: {route_label}"
        );
        let bytes = image.as_bytes(0).expect("BGRA pixels");
        let center = (((h / 2) * w + (w / 2)) * 4) as usize;
        let (b, g, r) = (bytes[center], bytes[center + 1], bytes[center + 2]);
        assert!(
            r > 200 && b < 60 && (85..=155).contains(&g),
            "decoded WebRTC pixel must remain warm orange BGRA, got B={b}, G={g}, R={r}"
        );

        host.close().await;
        viewer.close().await;
        producer.abort();
        h2v_task.abort();
        v2h_task.abort();
    }
}
