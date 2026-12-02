//! H.264 video encoding, decoding, and SIMD YUV420p <-> BGRA color conversion.
//!
//! - **macOS host**: Apple hardware [`VideoToolboxEncoder`] consuming `NV12`
//!   `CVPixelBuffer` frames directly from `ScreenCaptureKit` (zero CPU copy,
//!   Constrained Baseline, real-time, zero B-frames, BT.709 color metadata).
//! - **Linux / Windows host (and tests)**: [`SoftwareH264Encoder`] backed by
//!   `openh264` (`ScreenContentRealTime` preset) + SIMD `yuvutils-rs` BGRA→YUV420p.
//! - **All viewers**: [`H264Decoder`] backed by `openh264` + SIMD `yuvutils-rs`
//!   YUV420p→BGRA (emitting GPUI's native `BGRA` byte order directly).

use std::time::Duration;

use bytes::Bytes;
use openh264::decoder::{Decoder, DecoderConfig};
#[cfg(any(test, not(target_os = "macos")))]
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile,
    RateControlMode, SpsPpsStrategy, UsageType,
};
#[cfg(any(test, not(target_os = "macos")))]
use openh264::formats::YUVBuffer;
use openh264::formats::YUVSource;
#[cfg(any(test, not(target_os = "macos")))]
use yuvutils_rs::{YuvConversionMode, YuvPlanarImageMut, bgra_to_yuv420};
use yuvutils_rs::{YuvPlanarImage, YuvRange, YuvStandardMatrix, yuv420_to_bgra};

/// Default target bitrate for crisp 1080p60 desktop text (8 Mbps).
pub(crate) const DEFAULT_TARGET_BITRATE_BPS: u32 = 8_000_000;

/// Annex-B 4-byte NALU start code.
#[cfg(target_os = "macos")]
pub(crate) const ANNEXB_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// One encoded H.264 Annex-B access unit ready to feed into WebRTC RTP.
#[derive(Clone, Debug)]
pub(crate) struct EncodedVideoFrame {
    pub(crate) data: Bytes,
    pub(crate) is_keyframe: bool,
    pub(crate) duration: Duration,
}

/// One decoded video frame in GPUI's native packed 32-bit `BGRA` byte order.
#[derive(Clone, Debug)]
pub(crate) struct DecodedBgraFrame {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bgra: Vec<u8>,
}

/// Computes an even H.264-compatible target resolution scaled down to at most `max_width`.
#[must_use]
pub(crate) fn compute_scaled_dimensions(src_w: u32, src_h: u32, max_width: u32) -> (u32, u32) {
    let clamped_max = max_width.max(16) & !1;
    let (w, h) = if src_w > clamped_max && src_w > 0 {
        let scale = f64::from(clamped_max) / f64::from(src_w);
        let scaled_h = (f64::from(src_h) * scale).round() as u32;
        (clamped_max, scaled_h)
    } else {
        (src_w, src_h)
    };
    let even_w = (w.max(16)) & !1;
    let even_h = (h.max(16)) & !1;
    (even_w, even_h)
}

/// Nearest/box downscaler for packed 32-bit `BGRA` buffers when software capture exceeds `max_width`.
#[cfg(any(test, not(target_os = "macos")))]
#[must_use]
pub(crate) fn downscale_bgra(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    if src_w == dst_w && src_h == dst_h {
        return src.to_vec();
    }
    let mut dst = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    for y in 0..dh {
        let sy = (y * sh) / dh;
        let src_row = sy * sw * 4;
        let dst_row = y * dw * 4;
        for x in 0..dw {
            let sx = (x * sw) / dw;
            let s = src_row + sx * 4;
            let d = dst_row + x * 4;
            dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
    dst
}

/// Returns `true` if the Annex-B bitstream contains an H.264 IDR slice (NALU type 5) or SPS (type 7).
#[must_use]
pub(crate) fn contains_keyframe_nalu(annexb: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 4 < annexb.len() {
        let sc_len = if annexb[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if annexb[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            i += 1;
            continue;
        };
        let nalu_type = annexb[i + sc_len] & 0x1F;
        if nalu_type == 5 || nalu_type == 7 {
            return true;
        }
        i += sc_len + 1;
    }
    false
}

/// Cross-platform H.264 decoder producing packed `BGRA` frames directly for GPUI.
pub(crate) struct H264Decoder {
    decoder: Decoder,
}

impl H264Decoder {
    /// Creates a new OpenH264 decoder instance.
    pub(crate) fn new() -> Result<Self, String> {
        let config = DecoderConfig::new();
        let api = openh264::OpenH264API::from_source();
        let decoder = Decoder::with_api_config(api, config)
            .map_err(|e| format!("failed to initialize OpenH264 decoder: {e}"))?;
        Ok(Self { decoder })
    }

    /// Decodes one Annex-B H.264 access unit and converts the YUV420p output directly
    /// into an owned `BGRA` buffer (zero extra 8 MB frame copy).
    pub(crate) fn decode_annexb(
        &mut self,
        annexb: &[u8],
    ) -> Result<Option<DecodedBgraFrame>, String> {
        let Some(yuv) = self
            .decoder
            .decode(annexb)
            .map_err(|e| format!("H.264 decode error: {e}"))?
        else {
            return Ok(None);
        };

        let (w, h) = yuv.dimensions();
        if w == 0 || h == 0 {
            return Ok(None);
        }
        let (y_stride, u_stride, v_stride) = yuv.strides();
        let planar = YuvPlanarImage {
            y_plane: yuv.y(),
            y_stride: y_stride as u32,
            u_plane: yuv.u(),
            u_stride: u_stride as u32,
            v_plane: yuv.v(),
            v_stride: v_stride as u32,
            width: w as u32,
            height: h as u32,
        };

        let mut bgra = vec![0u8; w * h * 4];
        yuv420_to_bgra(
            &planar,
            &mut bgra,
            (w * 4) as u32,
            YuvRange::Limited,
            YuvStandardMatrix::Bt709,
        )
        .map_err(|e| format!("YUV420->BGRA conversion failed: {e:?}"))?;

        Ok(Some(DecodedBgraFrame {
            width: w as u32,
            height: h as u32,
            bgra,
        }))
    }
}

/// Real-time screen-content H.264 software encoder backed by OpenH264 + SIMD `yuvutils-rs`.
#[cfg(any(test, not(target_os = "macos")))]
pub(crate) struct SoftwareH264Encoder {
    encoder: Encoder,
    width: u32,
    height: u32,
    fps: u8,
    yuv_buf: YUVBuffer,
}

#[cfg(any(test, not(target_os = "macos")))]
impl SoftwareH264Encoder {
    /// Creates a low-latency screen-sharing H.264 encoder for `width` x `height` at `fps`.
    pub(crate) fn new(width: u32, height: u32, fps: u8, bitrate_bps: u32) -> Result<Self, String> {
        let even_w = (width.max(16)) & !1;
        let even_h = (height.max(16)) & !1;
        let fps = fps.clamp(1, 60);
        let config = EncoderConfig::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(f32::from(fps)))
            .rate_control_mode(RateControlMode::Bitrate)
            .profile(Profile::Baseline)
            .complexity(Complexity::Low)
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            .intra_frame_period(IntraFramePeriod::from_num_frames(u32::from(fps) * 2))
            .skip_frames(false);
        let api = openh264::OpenH264API::from_source();
        let encoder = Encoder::with_api_config(api, config)
            .map_err(|e| format!("failed to create OpenH264 encoder: {e}"))?;
        let yuv_buf = YUVBuffer::new(even_w as usize, even_h as usize);
        Ok(Self {
            encoder,
            width: even_w,
            height: even_h,
            fps,
            yuv_buf,
        })
    }

    /// Encodes one packed `BGRA` frame (`width * height * 4` bytes) into an Annex-B H.264 frame.
    pub(crate) fn encode_bgra(
        &mut self,
        bgra: &[u8],
        force_keyframe: bool,
    ) -> Result<Option<EncodedVideoFrame>, String> {
        let expected = (self.width as usize) * (self.height as usize) * 4;
        if bgra.len() < expected {
            return Err(format!(
                "BGRA frame too small: got {} bytes, need {expected}",
                bgra.len()
            ));
        }
        if force_keyframe {
            self.encoder.force_intra_frame();
        }

        let mut planar = YuvPlanarImageMut::<u8>::alloc(
            self.width,
            self.height,
            yuvutils_rs::YuvChromaSubsampling::Yuv420,
        );
        bgra_to_yuv420(
            &mut planar,
            &bgra[..expected],
            self.width * 4,
            YuvRange::Limited,
            YuvStandardMatrix::Bt709,
            YuvConversionMode::Balanced,
        )
        .map_err(|e| format!("BGRA->YUV420 conversion failed: {e:?}"))?;

        let y_len = (self.width as usize) * (self.height as usize);
        let uv_len = y_len / 4;
        let mut contiguous = Vec::with_capacity(y_len + uv_len * 2);
        copy_plane_rows(
            planar.y_plane.borrow(),
            planar.y_stride as usize,
            self.width as usize,
            self.height as usize,
            &mut contiguous,
        );
        copy_plane_rows(
            planar.u_plane.borrow(),
            planar.u_stride as usize,
            (self.width / 2) as usize,
            (self.height / 2) as usize,
            &mut contiguous,
        );
        copy_plane_rows(
            planar.v_plane.borrow(),
            planar.v_stride as usize,
            (self.width / 2) as usize,
            (self.height / 2) as usize,
            &mut contiguous,
        );

        self.yuv_buf = YUVBuffer::from_vec(contiguous, self.width as usize, self.height as usize);
        let bitstream = self
            .encoder
            .encode(&self.yuv_buf)
            .map_err(|e| format!("OpenH264 encode failed: {e}"))?;
        let data = bitstream.to_vec();
        if data.is_empty() {
            return Ok(None);
        }
        let is_keyframe = contains_keyframe_nalu(&data);
        Ok(Some(EncodedVideoFrame {
            data: Bytes::from(data),
            is_keyframe,
            duration: Duration::from_nanos(1_000_000_000 / u64::from(self.fps.max(1))),
        }))
    }
}

#[cfg(any(test, not(target_os = "macos")))]
fn copy_plane_rows(src: &[u8], stride: usize, row_width: usize, rows: usize, out: &mut Vec<u8>) {
    if stride == row_width {
        out.extend_from_slice(&src[..row_width * rows]);
    } else {
        for r in 0..rows {
            let start = r * stride;
            out.extend_from_slice(&src[start..start + row_width]);
        }
    }
}

/// Hardware H.264 encoder powered by Apple `VideoToolbox` (`VTCompressionSession`).
///
/// Accepts `CVPixelBuffer` frames directly from `ScreenCaptureKit` with zero CPU pixel copy.
#[cfg(target_os = "macos")]
pub(crate) mod videotoolbox {
    use std::ffi::c_void;
    use std::ptr;
    use std::time::Duration;

    use bytes::Bytes;

    use super::{ANNEXB_START_CODE, EncodedVideoFrame, contains_keyframe_nalu};

    type OSStatus = i32;
    type FourCharCode = u32;
    type VTEncodeInfoFlags = u32;
    type CFTypeRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFNumberRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type CFArrayRef = *const c_void;
    type VTCompressionSessionRef = *mut c_void;
    type CVImageBufferRef = *mut c_void;
    type CMSampleBufferRef = *mut c_void;
    type CMFormatDescriptionRef = *const c_void;
    type CMBlockBufferRef = *mut c_void;

    const K_CM_VIDEO_CODEC_TYPE_H264: FourCharCode = u32::from_be_bytes(*b"avc1");
    const K_CF_NUMBER_SINT32_TYPE: isize = 3;
    const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;
    const K_CM_TIME_FLAGS_VALID: u32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CMTime {
        value: i64,
        timescale: i32,
        flags: u32,
        epoch: i64,
    }

    impl CMTime {
        const INVALID: Self = Self {
            value: 0,
            timescale: 0,
            flags: 0,
            epoch: 0,
        };

        fn make(value: i64, timescale: i32) -> Self {
            Self {
                value,
                timescale,
                flags: K_CM_TIME_FLAGS_VALID,
                epoch: 0,
            }
        }
    }

    type VTCompressionOutputCallback = extern "C" fn(
        output_callback_ref_con: *mut c_void,
        source_frame_ref_con: *mut c_void,
        status: OSStatus,
        info_flags: VTEncodeInfoFlags,
        sample_buffer: CMSampleBufferRef,
    );

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CFBooleanRef;
        static kCFBooleanFalse: CFBooleanRef;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;

        fn CFRelease(cf: CFTypeRef);
        fn CFNumberCreate(
            allocator: CFAllocatorRef,
            the_type: isize,
            value_ptr: *const c_void,
        ) -> CFNumberRef;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
        fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
        fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
        fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> CFTypeRef;
    }

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        static kCVImageBufferColorPrimaries_ITU_R_709_2: CFStringRef;
        static kCVImageBufferTransferFunction_ITU_R_709_2: CFStringRef;
        static kCVImageBufferYCbCrMatrix_ITU_R_709_2: CFStringRef;
    }

    #[link(name = "CoreMedia", kind = "framework")]
    unsafe extern "C" {
        static kCMSampleAttachmentKey_NotSync: CFStringRef;

        fn CMSampleBufferGetSampleAttachmentsArray(
            sbuf: CMSampleBufferRef,
            create_if_necessary: u8,
        ) -> CFArrayRef;
        fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMFormatDescriptionRef;
        fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
        fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            video_desc: CMFormatDescriptionRef,
            parameter_set_index: usize,
            parameter_set_pointer_out: *mut *const u8,
            parameter_set_size_out: *mut usize,
            parameter_set_count_out: *mut usize,
            nal_unit_header_length_out: *mut i32,
        ) -> OSStatus;
        fn CMBlockBufferGetDataLength(the_buffer: CMBlockBufferRef) -> usize;
        fn CMBlockBufferCopyDataBytes(
            the_source_buffer: CMBlockBufferRef,
            offset_to_data: usize,
            data_length: usize,
            destination: *mut c_void,
        ) -> OSStatus;
    }

    #[link(name = "VideoToolbox", kind = "framework")]
    unsafe extern "C" {
        static kVTCompressionPropertyKey_RealTime: CFStringRef;
        static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
        static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
        static kVTCompressionPropertyKey_MaxFrameDelayCount: CFStringRef;
        static kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality: CFStringRef;
        static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
        static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
        static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
        static kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: CFStringRef;
        static kVTCompressionPropertyKey_ColorPrimaries: CFStringRef;
        static kVTCompressionPropertyKey_TransferFunction: CFStringRef;
        static kVTCompressionPropertyKey_YCbCrMatrix: CFStringRef;
        static kVTVideoEncoderSpecification_EnableLowLatencyRateControl: CFStringRef;
        static kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel: CFStringRef;
        static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;

        fn VTCompressionSessionCreate(
            allocator: CFAllocatorRef,
            width: i32,
            height: i32,
            codec_type: FourCharCode,
            encoder_specification: CFDictionaryRef,
            source_image_buffer_attributes: CFDictionaryRef,
            compressed_data_allocator: CFAllocatorRef,
            output_callback: Option<VTCompressionOutputCallback>,
            output_callback_ref_con: *mut c_void,
            compression_session_out: *mut VTCompressionSessionRef,
        ) -> OSStatus;
        fn VTSessionSetProperty(
            session: VTCompressionSessionRef,
            property_key: CFStringRef,
            property_value: CFTypeRef,
        ) -> OSStatus;
        fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;
        fn VTCompressionSessionEncodeFrame(
            session: VTCompressionSessionRef,
            image_buffer: CVImageBufferRef,
            presentation_time_stamp: CMTime,
            duration: CMTime,
            frame_properties: CFDictionaryRef,
            source_frame_ref_con: *mut c_void,
            info_flags_out: *mut VTEncodeInfoFlags,
        ) -> OSStatus;
        fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
    }

    struct CallbackContext {
        frame_duration: Duration,
        on_frame: Box<dyn Fn(EncodedVideoFrame) + Send + Sync>,
    }

    /// Apple Silicon / Intel hardware H.264 encoder session.
    pub(crate) struct VideoToolboxEncoder {
        session: VTCompressionSessionRef,
        ctx: *mut CallbackContext,
        frame_index: i64,
        fps: i32,
    }

    // SAFETY: `VTCompressionSessionRef` is thread-safe for `EncodeFrame` when callers
    // serialize access (we wrap `VideoToolboxEncoder` in a `Mutex` inside capture).
    unsafe impl Send for VideoToolboxEncoder {}

    impl VideoToolboxEncoder {
        /// Creates a hardware real-time H.264 encoder for `width` x `height` at `fps`.
        pub(crate) fn new(
            width: u32,
            height: u32,
            fps: u8,
            bitrate_bps: u32,
            on_frame: impl Fn(EncodedVideoFrame) + Send + Sync + 'static,
        ) -> Result<Self, String> {
            let even_w = ((width.max(16)) & !1) as i32;
            let even_h = ((height.max(16)) & !1) as i32;
            let fps_i32 = i32::from(fps.clamp(1, 60));

            let ctx = Box::into_raw(Box::new(CallbackContext {
                frame_duration: Duration::from_nanos(1_000_000_000 / (fps_i32 as u64)),
                on_frame: Box::new(on_frame),
            }));

            let mut session: VTCompressionSessionRef = ptr::null_mut();
            // SAFETY: Enable Apple Silicon's dedicated ultra-low-latency rate control mode
            // (macOS 11.3+); `ctx` stays alive until after `VTCompressionSessionInvalidate`.
            let status = unsafe {
                let spec_keys =
                    [kVTVideoEncoderSpecification_EnableLowLatencyRateControl.cast::<c_void>()];
                let spec_vals = [kCFBooleanTrue.cast::<c_void>()];
                let encoder_spec = CFDictionaryCreate(
                    ptr::null(),
                    spec_keys.as_ptr(),
                    spec_vals.as_ptr(),
                    1,
                    &raw const kCFTypeDictionaryKeyCallBacks,
                    &raw const kCFTypeDictionaryValueCallBacks,
                );
                let res = VTCompressionSessionCreate(
                    ptr::null(),
                    even_w,
                    even_h,
                    K_CM_VIDEO_CODEC_TYPE_H264,
                    encoder_spec,
                    ptr::null(),
                    ptr::null(),
                    Some(vt_output_callback),
                    ctx.cast::<c_void>(),
                    &mut session,
                );
                if !encoder_spec.is_null() {
                    CFRelease(encoder_spec);
                }
                res
            };
            if status != 0 || session.is_null() {
                // SAFETY: Session creation failed so VideoToolbox never stored `ctx`.
                unsafe {
                    drop(Box::from_raw(ctx));
                }
                return Err(format!(
                    "VTCompressionSessionCreate failed with OSStatus {status}"
                ));
            }

            // SAFETY: `session` is a live `VTCompressionSessionRef` created above.
            unsafe {
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_RealTime,
                    kCFBooleanTrue,
                );
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_AllowFrameReordering,
                    kCFBooleanFalse,
                );
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                    kCFBooleanTrue,
                );
                // Zero lookahead delay: emit every compressed frame immediately.
                set_cf_i32(session, kVTCompressionPropertyKey_MaxFrameDelayCount, 0);
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_ProfileLevel,
                    kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel,
                );
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_ColorPrimaries,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                );
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_TransferFunction,
                    kCVImageBufferTransferFunction_ITU_R_709_2,
                );
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_YCbCrMatrix,
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                );

                set_cf_i32(
                    session,
                    kVTCompressionPropertyKey_AverageBitRate,
                    bitrate_bps as i32,
                );
                set_cf_i32(
                    session,
                    kVTCompressionPropertyKey_ExpectedFrameRate,
                    fps_i32,
                );
                set_cf_i32(
                    session,
                    kVTCompressionPropertyKey_MaxKeyFrameInterval,
                    fps_i32 * 2,
                );
                set_cf_f64(
                    session,
                    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                    2.0,
                );

                let prep = VTCompressionSessionPrepareToEncodeFrames(session);
                if prep != 0 {
                    VTCompressionSessionInvalidate(session);
                    CFRelease(session.cast::<c_void>());
                    drop(Box::from_raw(ctx));
                    return Err(format!(
                        "VTCompressionSessionPrepareToEncodeFrames failed: OSStatus {prep}"
                    ));
                }
            }

            Ok(Self {
                session,
                ctx,
                frame_index: 0,
                fps: fps_i32,
            })
        }

        /// Submits a retained `CVPixelBufferRef` (from `ScreenCaptureKit`) for hardware encoding.
        ///
        /// # Safety
        /// `pixel_buffer` must be a valid non-null `CVImageBufferRef` / `CVPixelBufferRef`.
        pub(crate) unsafe fn encode_pixel_buffer(
            &mut self,
            pixel_buffer: *mut c_void,
            force_keyframe: bool,
        ) -> Result<(), String> {
            let pts = CMTime::make(self.frame_index, self.fps);
            let dur = CMTime::make(1, self.fps);
            self.frame_index = self.frame_index.wrapping_add(1);

            // SAFETY: Caller guarantees `pixel_buffer` is a valid `CVImageBufferRef`.
            unsafe {
                let props = if force_keyframe {
                    let keys = [kVTEncodeFrameOptionKey_ForceKeyFrame.cast::<c_void>()];
                    let vals = [kCFBooleanTrue.cast::<c_void>()];
                    CFDictionaryCreate(
                        ptr::null(),
                        keys.as_ptr(),
                        vals.as_ptr(),
                        1,
                        &raw const kCFTypeDictionaryKeyCallBacks,
                        &raw const kCFTypeDictionaryValueCallBacks,
                    )
                } else {
                    ptr::null()
                };
                let mut info_flags: VTEncodeInfoFlags = 0;
                let status = VTCompressionSessionEncodeFrame(
                    self.session,
                    pixel_buffer,
                    pts,
                    if dur.timescale > 0 {
                        dur
                    } else {
                        CMTime::INVALID
                    },
                    props,
                    ptr::null_mut(),
                    &mut info_flags,
                );
                if !props.is_null() {
                    CFRelease(props);
                }
                if status != 0 {
                    return Err(format!(
                        "VTCompressionSessionEncodeFrame failed with OSStatus {status}"
                    ));
                }
            }
            Ok(())
        }
    }

    impl Drop for VideoToolboxEncoder {
        fn drop(&mut self) {
            // SAFETY: `VTCompressionSessionInvalidate` waits for in-flight callbacks before
            // returning, so freeing `self.ctx` afterwards is guaranteed race-free.
            unsafe {
                if !self.session.is_null() {
                    VTCompressionSessionInvalidate(self.session);
                    CFRelease(self.session.cast::<c_void>());
                    self.session = ptr::null_mut();
                }
                if !self.ctx.is_null() {
                    drop(Box::from_raw(self.ctx));
                    self.ctx = ptr::null_mut();
                }
            }
        }
    }

    unsafe fn set_cf_i32(session: VTCompressionSessionRef, key: CFStringRef, val: i32) {
        // SAFETY: `val` lives across `CFNumberCreate`; returned CFNumber is released immediately.
        unsafe {
            let num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&raw const val).cast::<c_void>(),
            );
            if !num.is_null() {
                let _ = VTSessionSetProperty(session, key, num);
                CFRelease(num);
            }
        }
    }

    unsafe fn set_cf_f64(session: VTCompressionSessionRef, key: CFStringRef, val: f64) {
        // SAFETY: `val` lives across `CFNumberCreate`; returned CFNumber is released immediately.
        unsafe {
            let num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_FLOAT64_TYPE,
                (&raw const val).cast::<c_void>(),
            );
            if !num.is_null() {
                let _ = VTSessionSetProperty(session, key, num);
                CFRelease(num);
            }
        }
    }

    extern "C" fn vt_output_callback(
        output_callback_ref_con: *mut c_void,
        _source_frame_ref_con: *mut c_void,
        status: OSStatus,
        _info_flags: VTEncodeInfoFlags,
        sample_buffer: CMSampleBufferRef,
    ) {
        if status != 0 || sample_buffer.is_null() || output_callback_ref_con.is_null() {
            return;
        }
        // SAFETY: `output_callback_ref_con` is our live `CallbackContext`, valid until after
        // `VTCompressionSessionInvalidate` completes.
        let ctx = unsafe { &*(output_callback_ref_con.cast::<CallbackContext>()) };

        // SAFETY: `sample_buffer` is non-null and owned by VideoToolbox for the callback duration.
        let is_sync = unsafe {
            let attachments = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, 0);
            if attachments.is_null() || CFArrayGetCount(attachments) == 0 {
                true
            } else {
                let dict = CFArrayGetValueAtIndex(attachments, 0);
                if dict.is_null() {
                    true
                } else {
                    let not_sync = CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
                    not_sync.is_null() || not_sync == kCFBooleanFalse
                }
            }
        };

        let mut annexb = Vec::with_capacity(64 * 1024);

        if is_sync {
            // SAFETY: Extract SPS/PPS parameter sets from the H.264 format description.
            unsafe {
                let fmt = CMSampleBufferGetFormatDescription(sample_buffer);
                if !fmt.is_null() {
                    let mut count: usize = 0;
                    if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        fmt,
                        0,
                        ptr::null_mut(),
                        ptr::null_mut(),
                        &mut count,
                        ptr::null_mut(),
                    ) == 0
                    {
                        for idx in 0..count {
                            let mut ptr_out: *const u8 = ptr::null();
                            let mut len_out: usize = 0;
                            if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                                fmt,
                                idx,
                                &mut ptr_out,
                                &mut len_out,
                                ptr::null_mut(),
                                ptr::null_mut(),
                            ) == 0
                                && !ptr_out.is_null()
                                && len_out > 0
                            {
                                annexb.extend_from_slice(&ANNEXB_START_CODE);
                                annexb.extend_from_slice(std::slice::from_raw_parts(
                                    ptr_out, len_out,
                                ));
                            }
                        }
                    }
                }
            }
        }

        // SAFETY: Copy AVCC length-prefixed NALUs out of the CMBlockBuffer and convert to Annex-B.
        unsafe {
            let block = CMSampleBufferGetDataBuffer(sample_buffer);
            if block.is_null() {
                return;
            }
            let total_len = CMBlockBufferGetDataLength(block);
            if total_len < 4 {
                return;
            }
            let mut avcc = vec![0u8; total_len];
            if CMBlockBufferCopyDataBytes(block, 0, total_len, avcc.as_mut_ptr().cast::<c_void>())
                != 0
            {
                return;
            }
            let mut offset = 0usize;
            while offset + 4 <= avcc.len() {
                let nalu_len = u32::from_be_bytes([
                    avcc[offset],
                    avcc[offset + 1],
                    avcc[offset + 2],
                    avcc[offset + 3],
                ]) as usize;
                offset += 4;
                if nalu_len == 0 || offset + nalu_len > avcc.len() {
                    break;
                }
                annexb.extend_from_slice(&ANNEXB_START_CODE);
                annexb.extend_from_slice(&avcc[offset..offset + nalu_len]);
                offset += nalu_len;
            }
        }

        if annexb.is_empty() {
            return;
        }
        let is_keyframe = is_sync || contains_keyframe_nalu(&annexb);
        (ctx.on_frame)(EncodedVideoFrame {
            data: Bytes::from(annexb),
            is_keyframe,
            duration: ctx.frame_duration,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downscale_bgra_halves_dimensions_cleanly() {
        let mut src = Vec::with_capacity(4 * 4 * 4);
        for _ in 0..16 {
            src.extend_from_slice(&[20, 120, 240, 255]);
        }
        let dst = downscale_bgra(&src, 4, 4, 2, 2);
        assert_eq!(dst.len(), 2 * 2 * 4);
        assert_eq!(&dst[..4], &[20, 120, 240, 255]);
    }

    #[test]
    fn scaled_dimensions_keep_aspect_ratio_and_even_alignment() {
        assert_eq!(compute_scaled_dimensions(3840, 2160, 1920), (1920, 1080));
        assert_eq!(compute_scaled_dimensions(2560, 1440, 1920), (1920, 1080));
        assert_eq!(compute_scaled_dimensions(1512, 982, 1920), (1512, 982));
        assert_eq!(compute_scaled_dimensions(1921, 1081, 1920), (1920, 1080));
    }

    #[test]
    fn software_h264_round_trip_preserves_warm_bgra_colors() {
        let (w, h) = (160u32, 120u32);
        // Warm orange in GPUI's native BGRA order: B=20, G=120, R=240, A=255.
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            bgra.extend_from_slice(&[20, 120, 240, 255]);
        }

        let mut encoder =
            SoftwareH264Encoder::new(w, h, 30, 2_000_000).expect("create software H.264 encoder");
        let encoded = encoder
            .encode_bgra(&bgra, true)
            .expect("encode frame")
            .expect("non-empty bitstream");
        assert!(encoded.is_keyframe, "first frame must be a keyframe");

        let mut decoder = H264Decoder::new().expect("create H.264 decoder");
        let decoded = decoder
            .decode_annexb(&encoded.data)
            .expect("decode frame")
            .expect("decoded BGRA output");
        assert_eq!((decoded.width, decoded.height), (w, h));

        // Sample center pixel (BGRA): R must remain much higher than B (warm, never cold!).
        let center = (((h / 2) * w + (w / 2)) * 4) as usize;
        let b = decoded.bgra[center];
        let g = decoded.bgra[center + 1];
        let r = decoded.bgra[center + 2];
        assert!(
            r > 210 && b < 50 && (90..=150).contains(&g),
            "expected warm orange BGRA around [20, 120, 240], got B={b}, G={g}, R={r}"
        );
    }
}
