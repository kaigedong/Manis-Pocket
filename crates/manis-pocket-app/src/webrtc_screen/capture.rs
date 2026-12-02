//! Platform-native screen capture feeding encoded H.264 frames into WebRTC.
//!
//! - **macOS**: `ScreenCaptureKit` (`SCStream`) captures and GPU-scales the main
//!   display to `NV12` (`420v`, BT.709) at up to 60 FPS and hands each
//!   `CVPixelBuffer` directly into Apple `VideoToolbox` hardware H.264 encoding
//!   (zero CPU pixel copy, zero temporary files).
//! - **Linux**: Pure-Rust X11 capture (`x11rb`) with Wayland `grim` PPM fallback,
//!   encoded via `SoftwareH264Encoder` (`openh264` + SIMD `yuvutils-rs`).
//! - **Windows**: Win32 GDI 32bpp `BGRA` `BitBlt` capture encoded via
//!   `SoftwareH264Encoder`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::mpsc;

use super::codec::{DEFAULT_TARGET_BITRATE_BPS, EncodedVideoFrame, compute_scaled_dimensions};

/// Default max encoded width (4K Retina screens downscale cleanly to 1920x1080).
pub(crate) const DEFAULT_MAX_WIDTH: u32 = 1920;

/// Default target refresh rate for hardware-accelerated WebRTC capture.
pub(crate) const DEFAULT_TARGET_FPS: u8 = 60;

/// Active screen capture handle. Dropping it stops capture and frees OS resources.
pub(crate) struct CaptureHandle {
    stop: Arc<AtomicBool>,
    _platform: PlatformCapture,
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Starts capturing and encoding the local main display into H.264 Annex-B frames.
pub(crate) fn start_encoded_capture(
    target_fps: u8,
    max_width: u32,
    force_keyframe: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    frame_tx: mpsc::Sender<EncodedVideoFrame>,
) -> Result<CaptureHandle, String> {
    let platform = start_platform_capture(
        target_fps.clamp(1, 60),
        max_width.max(320),
        force_keyframe,
        stop.clone(),
        frame_tx,
    )?;
    Ok(CaptureHandle {
        stop,
        _platform: platform,
    })
}

#[cfg(target_os = "macos")]
type PlatformCapture = macos::MacCaptureGuard;

#[cfg(target_os = "linux")]
type PlatformCapture = linux::LinuxCaptureGuard;

#[cfg(target_os = "windows")]
type PlatformCapture = windows::WindowsCaptureGuard;

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
type PlatformCapture = ();

#[cfg(target_os = "macos")]
fn start_platform_capture(
    target_fps: u8,
    max_width: u32,
    force_keyframe: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    frame_tx: mpsc::Sender<EncodedVideoFrame>,
) -> Result<PlatformCapture, String> {
    macos::start(target_fps, max_width, force_keyframe, stop, frame_tx)
}

#[cfg(target_os = "linux")]
fn start_platform_capture(
    target_fps: u8,
    max_width: u32,
    force_keyframe: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    frame_tx: mpsc::Sender<EncodedVideoFrame>,
) -> Result<PlatformCapture, String> {
    linux::start(target_fps, max_width, force_keyframe, stop, frame_tx)
}

#[cfg(target_os = "windows")]
fn start_platform_capture(
    target_fps: u8,
    max_width: u32,
    force_keyframe: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    frame_tx: mpsc::Sender<EncodedVideoFrame>,
) -> Result<PlatformCapture, String> {
    windows::start(target_fps, max_width, force_keyframe, stop, frame_tx)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn start_platform_capture(
    _target_fps: u8,
    _max_width: u32,
    _force_keyframe: Arc<AtomicBool>,
    _stop: Arc<AtomicBool>,
    _frame_tx: mpsc::Sender<EncodedVideoFrame>,
) -> Result<PlatformCapture, String> {
    Err("screen capture is not supported on this platform".into())
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc as std_mpsc};
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{NSObject, ProtocolObject};
    use objc2::{AnyThread, DefinedClass, define_class, msg_send};
    use objc2_core_foundation::CFString;
    use objc2_core_graphics::{CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID};
    use objc2_core_media::{CMSampleBuffer, CMTime};
    use objc2_core_video::CVImageBuffer;
    use objc2_foundation::{NSArray, NSError, NSObjectProtocol};
    use objc2_screen_capture_kit::{
        SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
        SCStreamOutput, SCStreamOutputType, SCWindow,
    };
    use tokio::sync::mpsc;

    use super::{DEFAULT_TARGET_BITRATE_BPS, EncodedVideoFrame, compute_scaled_dimensions};
    use crate::webrtc_screen::codec::videotoolbox::VideoToolboxEncoder;

    /// `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange` (`'420v'`): NV12 limited range.
    const PIXEL_FORMAT_NV12_VIDEO_RANGE: u32 = u32::from_be_bytes(*b"420v");

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        static kCVImageBufferYCbCrMatrix_ITU_R_709_2: *const CFString;
    }

    /// Retained `CVImageBuffer` handle so a static desktop can still respond to PLI keyframes.
    struct RetainedPixelBuffer(*mut c_void);

    // SAFETY: `CVPixelBufferRef` is reference-counted via `CFRetain`/`CFRelease` and safe to
    // pass across threads to `VTCompressionSessionEncodeFrame` when externally synchronized.
    unsafe impl Send for RetainedPixelBuffer {}

    impl RetainedPixelBuffer {
        unsafe fn retain(raw: *mut c_void) -> Self {
            // SAFETY: Caller passes a valid non-null `CVImageBufferRef`.
            unsafe {
                CFRetain(raw.cast::<c_void>());
            }
            Self(raw)
        }
    }

    impl Drop for RetainedPixelBuffer {
        fn drop(&mut self) {
            // SAFETY: Paired with `CFRetain` in `RetainedPixelBuffer::retain`.
            unsafe {
                if !self.0.is_null() {
                    CFRelease(self.0.cast::<c_void>());
                }
            }
        }
    }

    struct SharedEncodeState {
        encoder: VideoToolboxEncoder,
        last_buffer: Option<RetainedPixelBuffer>,
        last_sent_at: Instant,
    }

    struct StreamOutputIvars {
        state: Arc<Mutex<SharedEncodeState>>,
        force_keyframe: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
    }

    define_class!(
        // SAFETY: `NSObject` has no subclassing requirements and `define_class!` manages
        // ivar destruction automatically.
        #[unsafe(super(NSObject))]
        #[ivars = StreamOutputIvars]
        struct ManisScreenStreamOutput;

        unsafe impl NSObjectProtocol for ManisScreenStreamOutput {}

        unsafe impl SCStreamOutput for ManisScreenStreamOutput {
            #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
            fn stream_did_output_sample_buffer_of_type(
                &self,
                _stream: &SCStream,
                sample_buffer: &CMSampleBuffer,
                buffer_type: SCStreamOutputType,
            ) {
                if buffer_type != SCStreamOutputType::Screen {
                    return;
                }
                if self.ivars().stop.load(Ordering::Acquire) {
                    return;
                }
                // SAFETY: `sample_buffer` is provided live by ScreenCaptureKit for this callback.
                let Some(image_buffer) = (unsafe { sample_buffer.image_buffer() }) else {
                    return;
                };
                let raw_ptr = (&*image_buffer as *const CVImageBuffer)
                    .cast::<c_void>()
                    .cast_mut();
                if raw_ptr.is_null() {
                    return;
                }
                let force_kf = self.ivars().force_keyframe.swap(false, Ordering::AcqRel);
                if let Ok(mut guard) = self.ivars().state.lock() {
                    // SAFETY: `raw_ptr` is a live `CVImageBufferRef` for the duration of this
                    // callback; we retain a copy for static-screen PLI keyframe re-encoding.
                    unsafe {
                        guard.last_buffer = Some(RetainedPixelBuffer::retain(raw_ptr));
                        let _ = guard.encoder.encode_pixel_buffer(raw_ptr, force_kf);
                    }
                    guard.last_sent_at = Instant::now();
                }
            }
        }
    );

    impl ManisScreenStreamOutput {
        fn new(
            state: Arc<Mutex<SharedEncodeState>>,
            force_keyframe: Arc<AtomicBool>,
            stop: Arc<AtomicBool>,
        ) -> Retained<Self> {
            let this = Self::alloc().set_ivars(StreamOutputIvars {
                state,
                force_keyframe,
                stop,
            });
            // SAFETY: Standard Objective-C `init` on an allocated `NSObject` subclass.
            unsafe { msg_send![super(this), init] }
        }
    }

    pub(crate) struct MacCaptureGuard {
        stream: Retained<SCStream>,
        output: Retained<ManisScreenStreamOutput>,
        stop: Arc<AtomicBool>,
    }

    // SAFETY: `SCStream` stop/remove calls are Objective-C message sends safe from any thread.
    unsafe impl Send for MacCaptureGuard {}

    impl Drop for MacCaptureGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            // SAFETY: Detach output and stop the running `SCStream`.
            unsafe {
                let output = ProtocolObject::from_ref(&*self.output);
                let _ = self
                    .stream
                    .removeStreamOutput_type_error(output, SCStreamOutputType::Screen);
                let handler = RcBlock::new(move |_error: *mut NSError| {});
                self.stream.stopCaptureWithCompletionHandler(Some(&handler));
            }
        }
    }

    struct SendDisplay(Retained<SCDisplay>);

    // SAFETY: `SCDisplay` is an immutable Objective-C value object transferred once from
    // ScreenCaptureKit's completion handler thread to our setup thread.
    unsafe impl Send for SendDisplay {}

    /// Queries the main `SCDisplay` via `SCShareableContent`.
    fn acquire_main_display() -> Result<(Retained<SCDisplay>, u32, u32), String> {
        let main_id = CGMainDisplayID();
        let (tx, rx) = std_mpsc::channel::<Result<(SendDisplay, u32, u32), String>>();
        let tx = Arc::new(Mutex::new(Some(tx)));

        let handler = RcBlock::new(
            move |content: *mut SCShareableContent, error: *mut NSError| {
                let Some(tx) = tx.lock().ok().and_then(|mut g| g.take()) else {
                    return;
                };
                // SAFETY: Completion handler pointers come from ScreenCaptureKit.
                let res = unsafe {
                    if let Some(err) = error.as_ref() {
                        Err(format!(
                            "macOS 屏幕录制启动失败（请确认已授予「屏幕录制」权限）：{}",
                            err.localizedDescription()
                        ))
                    } else if let Some(content) = content.as_ref() {
                        let displays = content.displays();
                        let chosen = displays
                            .iter()
                            .find(|d| d.displayID() == main_id)
                            .or_else(|| displays.firstObject());
                        if let Some(display) = chosen {
                            let id = display.displayID();
                            let mode = CGDisplayCopyDisplayMode(id);
                            let (w, h) = if let Some(m) = mode.as_deref() {
                                (
                                    CGDisplayMode::pixel_width(Some(m)) as u32,
                                    CGDisplayMode::pixel_height(Some(m)) as u32,
                                )
                            } else {
                                (display.width() as u32, display.height() as u32)
                            };
                            Ok((SendDisplay(display), w.max(640), h.max(360)))
                        } else {
                            Err("未检测到可共享的 macOS 显示器".into())
                        }
                    } else {
                        Err("ScreenCaptureKit 返回空内容".into())
                    }
                };
                let _ = tx.send(res);
            },
        );

        // SAFETY: Standard ScreenCaptureKit async query.
        unsafe {
            SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                false,
                true,
                &handler,
            );
        }

        let (display, w, h) = rx
            .recv_timeout(Duration::from_secs(6))
            .map_err(|_| "获取 macOS 显示器超时（请检查系统「屏幕录制」权限）".to_string())??;
        Ok((display.0, w, h))
    }

    pub(crate) fn start(
        target_fps: u8,
        max_width: u32,
        force_keyframe: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        frame_tx: mpsc::Sender<EncodedVideoFrame>,
    ) -> Result<MacCaptureGuard, String> {
        let (display, src_w, src_h) = acquire_main_display()?;
        let (dst_w, dst_h) = compute_scaled_dimensions(src_w, src_h, max_width);

        let tx_cb = frame_tx.clone();
        let encoder = VideoToolboxEncoder::new(
            dst_w,
            dst_h,
            target_fps,
            DEFAULT_TARGET_BITRATE_BPS,
            move |frame| {
                // Non-blocking try_send prevents backpressure from stalling ScreenCaptureKit.
                let _ = tx_cb.try_send(frame);
            },
        )?;

        let shared_state = Arc::new(Mutex::new(SharedEncodeState {
            encoder,
            last_buffer: None,
            last_sent_at: Instant::now(),
        }));

        // SAFETY: Construct `SCContentFilter`, `SCStreamConfiguration`, and `SCStream`.
        let (stream, output) = unsafe {
            let excluded = NSArray::<SCWindow>::new();
            let filter = SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &excluded,
            );
            let config = SCStreamConfiguration::new();
            config.setWidth(dst_w as usize);
            config.setHeight(dst_h as usize);
            config.setScalesToFit(true);
            config.setShowsCursor(true);
            // Minimal double-buffering cuts capture queue latency by one full frame (~16.7ms).
            config.setQueueDepth(2);
            config.setPixelFormat(PIXEL_FORMAT_NV12_VIDEO_RANGE);
            config.setMinimumFrameInterval(CMTime {
                value: 1,
                timescale: i32::from(target_fps),
                flags: objc2_core_media::CMTimeFlags(1),
                epoch: 0,
            });
            if let Some(bt709) = kCVImageBufferYCbCrMatrix_ITU_R_709_2.as_ref() {
                config.setColorMatrix(bt709);
            }

            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                None,
            );
            let output = ManisScreenStreamOutput::new(
                shared_state.clone(),
                force_keyframe.clone(),
                stop.clone(),
            );
            let output_proto = ProtocolObject::from_ref(&*output);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    output_proto,
                    SCStreamOutputType::Screen,
                    None,
                )
                .map_err(|e| {
                    format!(
                        "添加 ScreenCaptureKit 输出流失败：{}",
                        e.localizedDescription()
                    )
                })?;

            let (start_tx, start_rx) = std_mpsc::channel::<Result<(), String>>();
            let start_tx = Arc::new(Mutex::new(Some(start_tx)));
            let start_handler = RcBlock::new(move |error: *mut NSError| {
                let Some(tx) = start_tx.lock().ok().and_then(|mut g| g.take()) else {
                    return;
                };
                let res = if let Some(err) = error.as_ref() {
                    Err(format!(
                        "启动 macOS ScreenCaptureKit 失败：{}",
                        err.localizedDescription()
                    ))
                } else {
                    Ok(())
                };
                let _ = tx.send(res);
            });
            stream.startCaptureWithCompletionHandler(Some(&start_handler));
            start_rx
                .recv_timeout(Duration::from_secs(6))
                .map_err(|_| "启动 macOS 屏幕捕获超时".to_string())??;
            (stream, output)
        };

        // Static-screen keepalive & PLI responder: ScreenCaptureKit only emits callbacks when
        // pixels change, so if the viewer connects or requests an IDR while the desktop is idle,
        // re-encode the latest retained CVPixelBuffer immediately.
        let stop_bg = stop.clone();
        let force_bg = force_keyframe.clone();
        let state_bg = shared_state.clone();
        std::thread::Builder::new()
            .name("manis-sc-keepalive".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(80));
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let want_kf = force_bg.swap(false, Ordering::AcqRel);
                    if let Ok(mut guard) = state_bg.lock() {
                        let idle_too_long = guard.last_sent_at.elapsed() >= Duration::from_secs(1);
                        if (want_kf || idle_too_long)
                            && let Some(buf) = guard.last_buffer.as_ref()
                        {
                            let raw = buf.0;
                            // SAFETY: `raw` is retained inside `guard.last_buffer` while locked.
                            unsafe {
                                let _ = guard.encoder.encode_pixel_buffer(raw, want_kf);
                            }
                            guard.last_sent_at = Instant::now();
                        }
                    }
                }
            })
            .ok();

        Ok(MacCaptureGuard {
            stream,
            output,
            stop,
        })
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use tokio::sync::mpsc;

    use super::{DEFAULT_TARGET_BITRATE_BPS, EncodedVideoFrame, compute_scaled_dimensions};
    use crate::webrtc_screen::codec::{SoftwareH264Encoder, downscale_bgra};

    pub(crate) struct LinuxCaptureGuard {
        _join: Option<std::thread::JoinHandle<()>>,
    }

    pub(crate) fn start(
        target_fps: u8,
        max_width: u32,
        force_keyframe: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        frame_tx: mpsc::Sender<EncodedVideoFrame>,
    ) -> Result<LinuxCaptureGuard, String> {
        let effective_fps = target_fps.clamp(1, 30);
        let join = std::thread::Builder::new()
            .name("manis-linux-capture".into())
            .spawn(move || {
                if run_x11_loop(effective_fps, max_width, &force_keyframe, &stop, &frame_tx)
                    .is_err()
                {
                    run_grim_loop(effective_fps, max_width, &force_keyframe, &stop, &frame_tx);
                }
            })
            .map_err(|e| format!("failed to spawn Linux capture thread: {e}"))?;
        Ok(LinuxCaptureGuard { _join: Some(join) })
    }

    fn run_x11_loop(
        fps: u8,
        max_width: u32,
        force_keyframe: &AtomicBool,
        stop: &AtomicBool,
        frame_tx: &mpsc::Sender<EncodedVideoFrame>,
    ) -> Result<(), String> {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat};

        let (conn, screen_num) =
            x11rb::connect(None).map_err(|e| format!("X11 connect failed: {e}"))?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let src_w = u32::from(screen.width_in_pixels);
        let src_h = u32::from(screen.height_in_pixels);
        if src_w == 0 || src_h == 0 {
            return Err("empty X11 screen dimensions".into());
        }
        let (dst_w, dst_h) = compute_scaled_dimensions(src_w, src_h, max_width);
        let mut encoder = SoftwareH264Encoder::new(dst_w, dst_h, fps, DEFAULT_TARGET_BITRATE_BPS)?;
        let interval = Duration::from_millis(1000 / u64::from(fps.max(1)));

        while !stop.load(Ordering::Acquire) {
            let started = Instant::now();
            let Ok(cookie) = conn.get_image(
                ImageFormat::Z_PIXMAP,
                root,
                0,
                0,
                src_w as u16,
                src_h as u16,
                !0,
            ) else {
                break;
            };
            let Ok(reply) = cookie.reply() else {
                break;
            };
            if reply.data.len() >= (src_w as usize) * (src_h as usize) * 4 {
                let scaled = downscale_bgra(&reply.data, src_w, src_h, dst_w, dst_h);
                let kf = force_keyframe.swap(false, Ordering::AcqRel);
                if let Ok(Some(frame)) = encoder.encode_bgra(&scaled, kf) {
                    let _ = frame_tx.try_send(frame);
                }
            }
            let elapsed = started.elapsed();
            if elapsed < interval {
                std::thread::sleep(interval - elapsed);
            }
        }
        Ok(())
    }

    fn run_grim_loop(
        fps: u8,
        max_width: u32,
        force_keyframe: &AtomicBool,
        stop: &AtomicBool,
        frame_tx: &mpsc::Sender<EncodedVideoFrame>,
    ) {
        let interval = Duration::from_millis(1000 / u64::from(fps.max(1)));
        let mut encoder: Option<(u32, u32, SoftwareH264Encoder)> = None;

        while !stop.load(Ordering::Acquire) {
            let started = Instant::now();
            let output = std::process::Command::new("grim")
                .args(["-t", "ppm", "-"])
                .output();
            if let Ok(out) = output
                && out.status.success()
                && let Some((w, h, bgra)) = parse_ppm_to_bgra(&out.stdout)
            {
                let (dst_w, dst_h) = compute_scaled_dimensions(w, h, max_width);
                let need_new = encoder
                    .as_ref()
                    .is_none_or(|(ew, eh, _)| *ew != dst_w || *eh != dst_h);
                if need_new {
                    encoder =
                        SoftwareH264Encoder::new(dst_w, dst_h, fps, DEFAULT_TARGET_BITRATE_BPS)
                            .ok()
                            .map(|enc| (dst_w, dst_h, enc));
                }
                if let Some((_, _, enc)) = encoder.as_mut() {
                    let scaled = downscale_bgra(&bgra, w, h, dst_w, dst_h);
                    let kf = force_keyframe.swap(false, Ordering::AcqRel);
                    if let Ok(Some(frame)) = enc.encode_bgra(&scaled, kf) {
                        let _ = frame_tx.try_send(frame);
                    }
                }
            }
            let elapsed = started.elapsed();
            if elapsed < interval {
                std::thread::sleep(interval - elapsed);
            }
        }
    }

    /// Parses binary P6 PPM bytes (`P6\n<w> <h>\n255\n<RGB...>`) into packed BGRA.
    fn parse_ppm_to_bgra(ppm: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
        if !ppm.starts_with(b"P6") {
            return None;
        }
        let mut idx = 2usize;
        let mut tokens = Vec::with_capacity(3);
        while tokens.len() < 3 && idx < ppm.len() {
            while idx < ppm.len() && ppm[idx].is_ascii_whitespace() {
                idx += 1;
            }
            if idx < ppm.len() && ppm[idx] == b'#' {
                while idx < ppm.len() && ppm[idx] != b'\n' {
                    idx += 1;
                }
                continue;
            }
            let start = idx;
            while idx < ppm.len() && !ppm[idx].is_ascii_whitespace() {
                idx += 1;
            }
            tokens.push(
                std::str::from_utf8(&ppm[start..idx])
                    .ok()?
                    .parse::<u32>()
                    .ok()?,
            );
        }
        if tokens.len() < 3 || tokens[2] != 255 || idx >= ppm.len() {
            return None;
        }
        let pixels_start = idx + 1;
        let (w, h) = (tokens[0], tokens[1]);
        let rgb = ppm.get(pixels_start..)?;
        let pixel_count = (w as usize).checked_mul(h as usize)?;
        if rgb.len() < pixel_count * 3 {
            return None;
        }
        let mut bgra = Vec::with_capacity(pixel_count * 4);
        for chunk in rgb[..pixel_count * 3].as_chunks::<3>().0 {
            bgra.extend_from_slice(&[chunk[2], chunk[1], chunk[0], 255]);
        }
        Some((w, h, bgra))
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use tokio::sync::mpsc;

    use super::{DEFAULT_TARGET_BITRATE_BPS, EncodedVideoFrame, compute_scaled_dimensions};
    use crate::webrtc_screen::codec::{SoftwareH264Encoder, downscale_bgra};

    const SM_CXSCREEN: i32 = 0;
    const SM_CYSCREEN: i32 = 1;
    const SRCCOPY: u32 = 0x00CC_0020;
    const BI_RGB: u32 = 0;
    const DIB_RGB_COLORS: u32 = 0;

    #[repr(C)]
    struct BitmapInfoHeader {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    #[repr(C)]
    struct BitmapInfo {
        bmi_header: BitmapInfoHeader,
        bmi_colors: [u32; 1],
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn GetDC(hwnd: *mut c_void) -> *mut c_void;
        fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
        fn DeleteDC(hdc: *mut c_void) -> i32;
        fn CreateDIBSection(
            hdc: *mut c_void,
            pbmi: *const BitmapInfo,
            usage: u32,
            ppv_bits: *mut *mut c_void,
            h_section: *mut c_void,
            offset: u32,
        ) -> *mut c_void;
        fn SelectObject(hdc: *mut c_void, h: *mut c_void) -> *mut c_void;
        fn DeleteObject(ho: *mut c_void) -> i32;
        fn BitBlt(
            hdc: *mut c_void,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            hdc_src: *mut c_void,
            x1: i32,
            y1: i32,
            rop: u32,
        ) -> i32;
    }

    pub(crate) struct WindowsCaptureGuard {
        _join: Option<std::thread::JoinHandle<()>>,
    }

    pub(crate) fn start(
        target_fps: u8,
        max_width: u32,
        force_keyframe: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        frame_tx: mpsc::Sender<EncodedVideoFrame>,
    ) -> Result<WindowsCaptureGuard, String> {
        let effective_fps = target_fps.clamp(1, 30);
        let join = std::thread::Builder::new()
            .name("manis-win-capture".into())
            .spawn(move || {
                let _ = run_gdi_loop(effective_fps, max_width, &force_keyframe, &stop, &frame_tx);
            })
            .map_err(|e| format!("failed to spawn Windows capture thread: {e}"))?;
        Ok(WindowsCaptureGuard { _join: Some(join) })
    }

    fn run_gdi_loop(
        fps: u8,
        max_width: u32,
        force_keyframe: &AtomicBool,
        stop: &AtomicBool,
        frame_tx: &mpsc::Sender<EncodedVideoFrame>,
    ) -> Result<(), String> {
        // SAFETY: Standard Win32 GDI screen capture into a 32bpp top-down BGRA DIBSection.
        unsafe {
            let src_w = GetSystemMetrics(SM_CXSCREEN).max(16) as u32;
            let src_h = GetSystemMetrics(SM_CYSCREEN).max(16) as u32;
            let (dst_w, dst_h) = compute_scaled_dimensions(src_w, src_h, max_width);
            let mut encoder =
                SoftwareH264Encoder::new(dst_w, dst_h, fps, DEFAULT_TARGET_BITRATE_BPS)?;

            let screen_dc = GetDC(ptr::null_mut());
            if screen_dc.is_null() {
                return Err("GetDC(NULL) failed".into());
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            let bmi = BitmapInfo {
                bmi_header: BitmapInfoHeader {
                    bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                    bi_width: src_w as i32,
                    // Negative height produces a top-down BGRA DIB matching GPUI/yuvutils-rs.
                    bi_height: -(src_h as i32),
                    bi_planes: 1,
                    bi_bit_count: 32,
                    bi_compression: BI_RGB,
                    bi_size_image: 0,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                },
                bmi_colors: [0],
            };
            let mut bits: *mut c_void = ptr::null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
            let old = SelectObject(mem_dc, dib);
            let byte_len = (src_w as usize) * (src_h as usize) * 4;
            let interval = Duration::from_millis(1000 / u64::from(fps.max(1)));

            while !stop.load(Ordering::Acquire) && !bits.is_null() {
                let started = Instant::now();
                if BitBlt(
                    mem_dc,
                    0,
                    0,
                    src_w as i32,
                    src_h as i32,
                    screen_dc,
                    0,
                    0,
                    SRCCOPY,
                ) != 0
                {
                    let bgra = std::slice::from_raw_parts(bits.cast::<u8>(), byte_len);
                    let scaled = downscale_bgra(bgra, src_w, src_h, dst_w, dst_h);
                    let kf = force_keyframe.swap(false, Ordering::AcqRel);
                    if let Ok(Some(frame)) = encoder.encode_bgra(&scaled, kf) {
                        let _ = frame_tx.try_send(frame);
                    }
                }
                let elapsed = started.elapsed();
                if elapsed < interval {
                    std::thread::sleep(interval - elapsed);
                }
            }

            SelectObject(mem_dc, old);
            DeleteObject(dib);
            DeleteDC(mem_dc);
            ReleaseDC(ptr::null_mut(), screen_dc);
        }
        Ok(())
    }
}
