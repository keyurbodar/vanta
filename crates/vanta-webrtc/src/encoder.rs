use crate::capture::{CapturedFrame, PixelFormat};
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, FrameType, QpRange, RateControlMode, UsageType,
    VuiConfig,
};
use openh264::formats::YUVSource;
use std::sync::Arc;
use std::time::Instant;
use vanta_proto::{ErrorCode, VantaError};
use yuv::{
    BufferStoreMut, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix,
    bgra_to_yuv420, rgba_to_yuv420,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Vp8,
}

#[derive(Debug, Clone)]
pub struct EncodedVideoPacket {
    pub codec: VideoCodec,

    pub keyframe: bool,
    pub width: u32,
    pub height: u32,

    pub data: Arc<[u8]>,
    pub captured_at: Instant,
}

pub trait VideoEncoder: Send {
    fn codec(&self) -> VideoCodec;

    fn encode_rgba(&mut self, frame: &CapturedFrame) -> Result<EncodedVideoPacket, VantaError>;

    fn force_keyframe(&mut self);

    fn suspend(&mut self) {}
}

#[derive(Debug, Clone, Copy)]
pub struct H264Config {
    pub bitrate_bps: u32,
    pub max_fps: f32,
}

impl Default for H264Config {
    fn default() -> Self {
        Self {
            bitrate_bps: 6_000_000,
            max_fps: 60.0,
        }
    }
}

pub(crate) struct SimdYuv420 {
    width: usize,
    height: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    initialized: bool,
}

impl SimdYuv420 {
    fn new(width: usize, height: usize) -> Self {
        let uv_len = (width / 2) * (height / 2);
        Self {
            width,
            height,
            y: vec![0; width * height],
            u: vec![128; uv_len],
            v: vec![128; uv_len],
            initialized: false,
        }
    }

    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn update_from_frame(&mut self, frame: &CapturedFrame) -> Result<(), VantaError> {
        let src_w = frame.width as usize;
        let src_stride = (src_w * 4) as u32;
        let full_w = self.width;
        let full_h = self.height;
        let uv_stride = full_w / 2;

        let (x0, y0, sub_w, sub_h) = if self.initialized && !frame.dirty.is_empty() {
            let mut min_x = full_w;
            let mut min_y = full_h;
            let mut max_x = 0usize;
            let mut max_y = 0usize;
            for r in &frame.dirty {
                let rx0 = (r.x as usize).min(full_w);
                let ry0 = (r.y as usize).min(full_h);
                let rx1 = (r.x as usize).saturating_add(r.width as usize).min(full_w);
                let ry1 = (r.y as usize).saturating_add(r.height as usize).min(full_h);
                if rx0 < rx1 && ry0 < ry1 {
                    min_x = min_x.min(rx0);
                    min_y = min_y.min(ry0);
                    max_x = max_x.max(rx1);
                    max_y = max_y.max(ry1);
                }
            }
            if min_x >= max_x || min_y >= max_y {
                return Ok(());
            }
            let x0 = min_x & !1;
            let y0 = min_y & !1;
            let x1 = max_x.saturating_add(1).min(full_w) & !1;
            let y1 = max_y.saturating_add(1).min(full_h) & !1;
            let sw = x1.saturating_sub(x0);
            let sh = y1.saturating_sub(y0);
            if sw == 0 || sh == 0 {
                return Ok(());
            }
            if sw * sh * 4 >= full_w * full_h * 3 {
                (0, 0, full_w, full_h)
            } else {
                (x0, y0, sw, sh)
            }
        } else {
            (0, 0, full_w, full_h)
        };

        let y_off = y0 * full_w + x0;
        let uv_off = (y0 / 2) * uv_stride + (x0 / 2);
        let src_off = (y0 * src_w + x0) * 4;

        let mut planar = YuvPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(&mut self.y[y_off..]),
            y_stride: full_w as u32,
            u_plane: BufferStoreMut::Borrowed(&mut self.u[uv_off..]),
            u_stride: uv_stride as u32,
            v_plane: BufferStoreMut::Borrowed(&mut self.v[uv_off..]),
            v_stride: uv_stride as u32,
            width: sub_w as u32,
            height: sub_h as u32,
        };
        let src = &frame.data[src_off..];
        let res = match frame.format {
            PixelFormat::Bgra => bgra_to_yuv420(
                &mut planar,
                src,
                src_stride,
                YuvRange::Limited,
                YuvStandardMatrix::Bt601,
                YuvConversionMode::Fast,
            ),
            PixelFormat::Rgba => rgba_to_yuv420(
                &mut planar,
                src,
                src_stride,
                YuvRange::Limited,
                YuvStandardMatrix::Bt601,
                YuvConversionMode::Fast,
            ),
        };
        res.map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "SIMD YUV420 conversion failed",
                format!("{err:?}"),
            )
        })?;
        self.initialized = true;
        Ok(())
    }
}

impl YUVSource for SimdYuv420 {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }

    fn y(&self) -> &[u8] {
        &self.y
    }

    fn u(&self) -> &[u8] {
        &self.u
    }

    fn v(&self) -> &[u8] {
        &self.v
    }
}

fn validate_frame_dims(frame: &CapturedFrame) -> Result<(usize, usize), VantaError> {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let expected = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4));
    if width < 16 || height < 16 || expected != Some(frame.data.len()) {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            format!(
                "cannot encode a {width}x{height} frame of {} bytes",
                frame.data.len()
            ),
        ));
    }
    Ok((width & !1, height & !1))
}

pub struct OpenH264Encoder {
    config: H264Config,
    active: Option<ActiveOpenH264>,
    force_keyframe: bool,
}

struct ActiveOpenH264 {
    encoder: Encoder,
    yuv: SimdYuv420,
}

impl OpenH264Encoder {
    pub fn new(config: H264Config) -> Self {
        Self {
            config,
            active: None,
            force_keyframe: false,
        }
    }

    fn start(&self, width: usize, height: usize) -> Result<ActiveOpenH264, VantaError> {
        let config = EncoderConfig::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(self.config.bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(self.config.max_fps))
            .skip_frames(false)
            .adaptive_quantization(false)
            .background_detection(false)
            .qp(QpRange::new(10, 42))
            .vui(VuiConfig::bt601());
        Ok(ActiveOpenH264 {
            encoder: Encoder::with_api_config(OpenH264API::from_source(), config)
                .map_err(encoder_error)?,
            yuv: SimdYuv420::new(width, height),
        })
    }
}

impl Default for OpenH264Encoder {
    fn default() -> Self {
        Self::new(H264Config::default())
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn encode_rgba(&mut self, frame: &CapturedFrame) -> Result<EncodedVideoPacket, VantaError> {
        let (width, height) = validate_frame_dims(frame)?;
        let mut active = match self.active.take() {
            Some(active) if active.yuv.dimensions() == (width, height) => active,
            _ => self.start(width, height)?,
        };
        active.yuv.update_from_frame(frame)?;
        if self.force_keyframe {
            active.encoder.force_intra_frame();
        }
        let bits = active.encoder.encode(&active.yuv).map_err(encoder_error)?;
        let keyframe = match bits.frame_type() {
            FrameType::IDR => true,
            FrameType::I | FrameType::P | FrameType::IPMixed => false,
            FrameType::Invalid | FrameType::Skip => {
                return Err(VantaError::new(
                    ErrorCode::Internal,
                    "H.264 encoder produced no frame",
                ));
            }
        };
        let data = bits.to_vec().into();
        self.force_keyframe &= !keyframe;
        self.active = Some(active);
        Ok(EncodedVideoPacket {
            codec: VideoCodec::H264,
            keyframe,
            width: width as u32,
            height: height as u32,
            data,
            captured_at: frame.captured_at,
        })
    }

    fn force_keyframe(&mut self) {
        self.force_keyframe = self.active.is_some();
    }

    fn suspend(&mut self) {
        self.active = None;
        self.force_keyframe = false;
    }
}

#[cfg(feature = "x264-encoder")]
pub struct X264Encoder {
    config: H264Config,
    active: Option<ActiveX264>,
    force_keyframe: bool,
}

#[cfg(feature = "x264-encoder")]
struct ActiveX264 {
    encoder: x264::Encoder,
    headers: Vec<u8>,
    yuv: SimdYuv420,
    pts: i64,
}

#[cfg(feature = "x264-encoder")]
impl X264Encoder {
    pub fn new(config: H264Config) -> Self {
        Self {
            config,
            active: None,
            force_keyframe: false,
        }
    }

    fn start(&self, width: usize, height: usize) -> Result<ActiveX264, VantaError> {
        let fps = (self.config.max_fps.round() as u32).clamp(1, 120);
        let bitrate_kbps = (self.config.bitrate_bps / 1_000).max(500) as i32;
        let mut encoder =
            x264::Setup::preset(x264::Preset::Ultrafast, x264::Tune::None, true, true)
                .fps(fps, 1)
                .annexb(true)
                .bitrate(bitrate_kbps)
                .baseline()
                .max_keyframe_interval((fps * 4) as i32)
                .build(x264::Colorspace::I420, width as i32, height as i32)
                .map_err(|_| VantaError::new(ErrorCode::Internal, "libx264 encoder init failed"))?;
        let headers = encoder
            .headers()
            .map_err(|_| VantaError::new(ErrorCode::Internal, "libx264 header generation failed"))?
            .entirety()
            .to_vec();
        Ok(ActiveX264 {
            encoder,
            headers,
            yuv: SimdYuv420::new(width, height),
            pts: 0,
        })
    }

    pub fn encode_rgba(&mut self, frame: &CapturedFrame) -> Result<EncodedVideoPacket, VantaError> {
        let (width, height) = validate_frame_dims(frame)?;

        let mut active = match self.active.take() {
            Some(active) if !self.force_keyframe && active.yuv.dimensions() == (width, height) => {
                active
            }
            Some(mut prev) if prev.yuv.dimensions() == (width, height) => {
                let mut fresh = self.start(width, height)?;
                std::mem::swap(&mut fresh.yuv, &mut prev.yuv);
                fresh
            }
            _ => self.start(width, height)?,
        };
        active.yuv.update_from_frame(frame)?;

        let image = x264::Image::new(
            x264::Colorspace::I420,
            width as i32,
            height as i32,
            &[
                x264::Plane {
                    stride: width as i32,
                    data: &active.yuv.y,
                },
                x264::Plane {
                    stride: (width / 2) as i32,
                    data: &active.yuv.u,
                },
                x264::Plane {
                    stride: (width / 2) as i32,
                    data: &active.yuv.v,
                },
            ],
        );
        let pts = active.pts;
        active.pts = active.pts.wrapping_add(1);
        let (encoded, picture) = active
            .encoder
            .encode(pts, image)
            .map_err(|_| VantaError::new(ErrorCode::Internal, "libx264 frame encode failed"))?;
        let raw = encoded.entirety();
        let keyframe = picture.keyframe() || contains_idr(raw);
        let data: Arc<[u8]> = if keyframe && !contains_sps(raw) {
            let mut out = Vec::with_capacity(active.headers.len() + raw.len());
            out.extend_from_slice(&active.headers);
            out.extend_from_slice(raw);
            out.into()
        } else {
            raw.to_vec().into()
        };
        self.force_keyframe &= !keyframe;
        self.active = Some(active);
        Ok(EncodedVideoPacket {
            codec: VideoCodec::H264,
            keyframe,
            width: width as u32,
            height: height as u32,
            data,
            captured_at: frame.captured_at,
        })
    }

    pub fn force_keyframe(&mut self) {
        self.force_keyframe = self.active.is_some();
    }

    pub fn suspend(&mut self) {
        self.active = None;
        self.force_keyframe = false;
    }
}

#[cfg(feature = "x264-encoder")]
impl Default for X264Encoder {
    fn default() -> Self {
        Self::new(H264Config::default())
    }
}

fn encoder_error(error: openh264::Error) -> VantaError {
    VantaError::with_detail(
        ErrorCode::Internal,
        "H.264 encoding failed",
        error.to_string(),
    )
}

pub fn contains_idr(annex_b: &[u8]) -> bool {
    annex_b
        .windows(4)
        .any(|window| window[..3] == [0, 0, 1] && window[3] & 0x1f == 5)
}

#[cfg(feature = "x264-encoder")]
fn contains_sps(annex_b: &[u8]) -> bool {
    annex_b
        .windows(4)
        .any(|window| window[..3] == [0, 0, 1] && window[3] & 0x1f == 7)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::decoder::Decoder;

    fn frame(width: u32, height: u32, format: PixelFormat, pixel: [u8; 4]) -> CapturedFrame {
        CapturedFrame {
            width,
            height,
            format,
            data: Arc::new(pixel.repeat((width * height) as usize)),
            dirty: Vec::new(),
            captured_at: Instant::now(),
        }
    }

    fn decode_center(decoder: &mut Decoder, packet: &EncodedVideoPacket) -> [u8; 3] {
        let image = decoder.decode(&packet.data).unwrap().unwrap();
        let (width, height) = image.dimensions();
        assert_eq!((width as u32, height as u32), (packet.width, packet.height));
        let mut rgb = vec![0; width * height * 3];
        image.write_rgb8(&mut rgb);
        let center = (height / 2 * width + width / 2) * 3;
        [rgb[center], rgb[center + 1], rgb[center + 2]]
    }

    fn assert_close(actual: [u8; 3], expected: [u8; 3]) {
        let close = actual
            .iter()
            .zip(expected)
            .all(|(a, e)| a.abs_diff(e) <= 12);
        assert!(close, "decoded {actual:?}, expected about {expected:?}");
    }

    #[test]
    fn decodes_back_to_the_captured_colors() {
        let mut encoder = OpenH264Encoder::default();
        let mut decoder = Decoder::new().unwrap();
        let first = encoder
            .encode_rgba(&frame(320, 240, PixelFormat::Rgba, [200, 40, 30, 0]))
            .unwrap();
        assert!(first.keyframe && contains_idr(&first.data));
        assert_close(decode_center(&mut decoder, &first), [200, 40, 30]);

        let second = encoder
            .encode_rgba(&frame(320, 240, PixelFormat::Bgra, [200, 40, 30, 0]))
            .unwrap();
        assert_eq!(second.keyframe, contains_idr(&second.data));
        assert_close(decode_center(&mut decoder, &second), [30, 40, 200]);
    }

    #[test]
    fn keyframes_on_request_after_resize_and_after_suspend() {
        let mut encoder = OpenH264Encoder::default();
        let small = frame(64, 64, PixelFormat::Rgba, [9; 4]);
        let odd = frame(97, 65, PixelFormat::Rgba, [9; 4]);
        encoder.force_keyframe();
        assert!(encoder.encode_rgba(&small).unwrap().keyframe);
        assert!(!encoder.encode_rgba(&small).unwrap().keyframe);
        encoder.force_keyframe();
        assert!(encoder.encode_rgba(&small).unwrap().keyframe);
        assert!(!encoder.encode_rgba(&small).unwrap().keyframe);
        let resized = encoder.encode_rgba(&odd).unwrap();
        assert!(resized.keyframe);
        assert_eq!((resized.width, resized.height), (96, 64));
        encoder.suspend();
        assert!(encoder.active.is_none());
        assert!(encoder.encode_rgba(&odd).unwrap().keyframe);
    }

    #[test]
    fn rejects_frames_whose_buffer_does_not_match() {
        let mut bad = frame(64, 64, PixelFormat::Rgba, [0; 4]);
        bad.height = 65;
        let error = OpenH264Encoder::default().encode_rgba(&bad).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
    }

    #[cfg(feature = "x264-encoder")]
    #[test]
    fn x264_encodes_with_simd_dirty_rects_and_decodes_accurately() {
        let mut encoder = X264Encoder::default();
        let mut decoder = Decoder::new().unwrap();

        let first = encoder
            .encode_rgba(&frame(320, 240, PixelFormat::Bgra, [30, 40, 200, 255]))
            .unwrap();
        assert!(first.keyframe && contains_idr(&first.data) && contains_sps(&first.data));
        assert_close(decode_center(&mut decoder, &first), [200, 40, 30]);

        let mut updated = frame(320, 240, PixelFormat::Bgra, [30, 40, 200, 255]);
        let pixels = Arc::make_mut(&mut updated.data);
        for y in 80..160 {
            for x in 100..220 {
                let idx = (y * 320 + x) * 4;
                pixels[idx..idx + 4].copy_from_slice(&[20, 210, 30, 255]);
            }
        }
        updated.dirty = vec![crate::capture::Rect {
            x: 100,
            y: 80,
            width: 120,
            height: 80,
        }];
        let second = encoder.encode_rgba(&updated).unwrap();
        assert!(!second.keyframe);
        assert_close(decode_center(&mut decoder, &second), [30, 210, 20]);

        encoder.force_keyframe();
        let third = encoder.encode_rgba(&updated).unwrap();
        assert!(third.keyframe && contains_idr(&third.data) && contains_sps(&third.data));
        assert_close(decode_center(&mut decoder, &third), [30, 210, 20]);
    }
}
