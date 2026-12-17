//! Direct AMD Advanced Media Framework (AMF) zero-copy D3D11 video encoder.
//!
//! Dynamically loads `amfrt64.dll` from the installed AMD Radeon driver (zero bundled DLLs),
//! tuned for the VCN hardware floor: UltraLowLatency usage, 1 reference frame (lowest UMA/VRAM),
//! exact CQP, IDR-aligned headers, and cached `AMFSurface` wrappers for zero per-frame COM churn.

use std::time::Duration;

use amffi::amf_init;
use amffi::components::component::AMFComponent;
use amffi::components::video_encoder_av1::{
    AMF_VIDEO_ENCODER_AV1, AMF_VIDEO_ENCODER_AV1_FRAMERATE, AMF_VIDEO_ENCODER_AV1_FRAMESIZE,
    AMF_VIDEO_ENCODER_AV1_GOP_SIZE, AMF_VIDEO_ENCODER_AV1_Q_INDEX_INTER,
    AMF_VIDEO_ENCODER_AV1_Q_INDEX_INTRA, AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET,
    AMF_VIDEO_ENCODER_AV1_QUERY_TIMEOUT, AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD,
    AMF_VIDEO_ENCODER_AV1_USAGE, AMFVideoEncoderAv1QualityPreset,
    AMFVideoEncoderAv1RateControlMethod, AMFVideoEncoderAv1Usage,
};
use amffi::components::video_encoder_hevc::{
    AMF_VIDEO_ENCODER_HEVC, AMF_VIDEO_ENCODER_HEVC_FORCE_PICTURE_TYPE,
    AMF_VIDEO_ENCODER_HEVC_FRAMERATE, AMF_VIDEO_ENCODER_HEVC_FRAMESIZE,
    AMF_VIDEO_ENCODER_HEVC_GOP_SIZE, AMF_VIDEO_ENCODER_HEVC_HEADER_INSERTION_MODE,
    AMF_VIDEO_ENCODER_HEVC_LOWLATENCY_MODE, AMF_VIDEO_ENCODER_HEVC_MAX_NUM_REFRAMES,
    AMF_VIDEO_ENCODER_HEVC_QP_I, AMF_VIDEO_ENCODER_HEVC_QP_P,
    AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET, AMF_VIDEO_ENCODER_HEVC_QUERY_TIMEOUT,
    AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD, AMF_VIDEO_ENCODER_HEVC_USAGE,
    AMFVideoEncoderHevcPictureType, AMFVideoEncoderHevcQualityPreset,
    AMFVideoEncoderHevcRateControlMethod, AMFVideoEncoderHevcUsage, AMFVideoHeaderInsertionMode,
};
use amffi::components::video_encoder_vce::{
    AMF_VIDEO_ENCODER_B_PIC_PATTERN, AMF_VIDEO_ENCODER_FORCE_PICTURE_TYPE,
    AMF_VIDEO_ENCODER_FRAMERATE, AMF_VIDEO_ENCODER_FRAMESIZE, AMF_VIDEO_ENCODER_IDR_PERIOD,
    AMF_VIDEO_ENCODER_INSERT_PPS, AMF_VIDEO_ENCODER_INSERT_SPS, AMF_VIDEO_ENCODER_LOWLATENCY_MODE,
    AMF_VIDEO_ENCODER_MAX_NUM_REFRAMES, AMF_VIDEO_ENCODER_PROFILE, AMF_VIDEO_ENCODER_QP_I,
    AMF_VIDEO_ENCODER_QP_P, AMF_VIDEO_ENCODER_QUALITY_PRESET, AMF_VIDEO_ENCODER_QUERY_TIMEOUT,
    AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD, AMF_VIDEO_ENCODER_USAGE, AMF_VIDEO_ENCODER_VCE_AVC,
    AMFVideoEncoderPictureType, AMFVideoEncoderProfile, AMFVideoEncoderQualityPreset,
    AMFVideoEncoderRateControlMethod, AMFVideoEncoderUsage,
};
use amffi::core::buffer::AMFBuffer;
use amffi::core::context::AMFContext;
use amffi::core::data::AMFDXVersion;
use amffi::core::interface::Interface;
use amffi::core::platform::{AMFRate, AMFSize};
use amffi::core::result::AMFError;
use amffi::core::surface::{AMFSurface, AMFSurfaceFormat};
use anyhow::{Result, anyhow, bail};
use jettsr_core::nal;
use jettsr_core::packet::{EncodedPacket, TrackId, VideoCodec, VideoTrackConfig};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::core::Interface as WinInterface;

use super::{EncoderInputFormat, VideoEncoder};

pub struct AmfEncoder {
    context: AMFContext,
    encoder: AMFComponent,
    surface_cache: Vec<(usize, AMFSurface)>,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    qp: u8,
    frame_index: u64,
}

unsafe impl Send for AmfEncoder {}

impl AmfEncoder {
    pub fn new(
        d3d_device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        codec: VideoCodec,
        qp: u8,
    ) -> Result<Self> {
        let library = amf_init().map_err(|e| anyhow!("amfrt64.dll unavailable: {e}"))?;
        let version = library
            .query_version()
            .map_err(|e| anyhow!("AMFQueryVersion failed: {e:?}"))?;
        let factory = library
            .init_factory(version)
            .map_err(|e| anyhow!("AMFInit failed: {e:?}"))?;

        let context = factory
            .create_context()
            .map_err(|e| anyhow!("AMF CreateContext failed: {e:?}"))?;
        context
            .init_dx11(Some(d3d_device.clone()), AMFDXVersion::DX11_0)
            .map_err(|e| anyhow!("AMF InitDX11 failed: {e:?}"))?;

        let component_id = match codec {
            VideoCodec::Hevc => AMF_VIDEO_ENCODER_HEVC,
            VideoCodec::H264 => AMF_VIDEO_ENCODER_VCE_AVC,
            VideoCodec::Av1 => AMF_VIDEO_ENCODER_AV1,
            _ => bail!("AMF does not support codec {codec:?}"),
        };

        let encoder = factory
            .create_component(&context, component_id)
            .map_err(|e| anyhow!("AMF CreateComponent({codec:?}) failed: {e:?}"))?;

        let fps = fps.max(30);
        let gop_size = (fps * 2).max(60) as i64;
        let size = AMFSize::new(width as i32, height as i32);
        let rate = AMFRate::new(fps, 1);

        match codec {
            VideoCodec::Hevc => {
                let qp_clamped = (qp as i64).clamp(0, 51);
                let _ = encoder.set_property(
                    AMF_VIDEO_ENCODER_HEVC_USAGE,
                    AMFVideoEncoderHevcUsage::UltraLowLatency as i64,
                );
                let _ = encoder.set_property(
                    AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET,
                    AMFVideoEncoderHevcQualityPreset::Speed as i64,
                );
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_HEVC_MAX_NUM_REFRAMES, 1i64);
                encoder
                    .set_property(AMF_VIDEO_ENCODER_HEVC_FRAMESIZE, size)
                    .map_err(|e| anyhow!("HEVC framesize failed: {e:?}"))?;
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_HEVC_FRAMERATE, rate);
                encoder
                    .set_property(
                        AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD,
                        AMFVideoEncoderHevcRateControlMethod::ConstantQp as i64,
                    )
                    .map_err(|e| anyhow!("HEVC ConstantQp failed: {e:?}"))?;
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_HEVC_QP_I, qp_clamped);
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_HEVC_QP_P, qp_clamped);
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_HEVC_GOP_SIZE, gop_size);
                let _ = encoder.set_property(
                    AMF_VIDEO_ENCODER_HEVC_HEADER_INSERTION_MODE,
                    AMFVideoHeaderInsertionMode::IdrAligned as i64,
                );
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_HEVC_LOWLATENCY_MODE, true);
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_HEVC_QUERY_TIMEOUT, 0i64);
            }
            VideoCodec::H264 => {
                let qp_clamped = (qp as i64).clamp(0, 51);
                let _ = encoder.set_property(
                    AMF_VIDEO_ENCODER_USAGE,
                    AMFVideoEncoderUsage::UltraLowLatency as i64,
                );
                let _ = encoder.set_property(
                    AMF_VIDEO_ENCODER_QUALITY_PRESET,
                    AMFVideoEncoderQualityPreset::Speed as i64,
                );
                let _ = encoder.set_property(
                    AMF_VIDEO_ENCODER_PROFILE,
                    AMFVideoEncoderProfile::High as i64,
                );
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_MAX_NUM_REFRAMES, 1i64);
                encoder
                    .set_property(AMF_VIDEO_ENCODER_FRAMESIZE, size)
                    .map_err(|e| anyhow!("AVC framesize failed: {e:?}"))?;
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_FRAMERATE, rate);
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_B_PIC_PATTERN, 0i64);
                encoder
                    .set_property(
                        AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD,
                        AMFVideoEncoderRateControlMethod::ConstantQp as i64,
                    )
                    .map_err(|e| anyhow!("AVC ConstantQp failed: {e:?}"))?;
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_QP_I, qp_clamped);
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_QP_P, qp_clamped);
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_IDR_PERIOD, gop_size);
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_LOWLATENCY_MODE, true);
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_QUERY_TIMEOUT, 0i64);
            }
            VideoCodec::Av1 => {
                let q_index = ((qp as i64) * 4).clamp(0, 255);
                let _ = encoder.set_property(
                    AMF_VIDEO_ENCODER_AV1_USAGE,
                    AMFVideoEncoderAv1Usage::UltraLowLatency as i64,
                );
                let _ = encoder.set_property(
                    AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET,
                    AMFVideoEncoderAv1QualityPreset::Speed as i64,
                );
                encoder
                    .set_property(AMF_VIDEO_ENCODER_AV1_FRAMESIZE, size)
                    .map_err(|e| anyhow!("AV1 framesize failed: {e:?}"))?;
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_AV1_FRAMERATE, rate);
                let _ = encoder.set_property(
                    AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD,
                    AMFVideoEncoderAv1RateControlMethod::ConstantQp as i64,
                );
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_AV1_Q_INDEX_INTRA, q_index);
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_AV1_Q_INDEX_INTER, q_index);
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_AV1_GOP_SIZE, gop_size);
                let _ = encoder.set_property(AMF_VIDEO_ENCODER_AV1_QUERY_TIMEOUT, 0i64);
            }
            _ => unreachable!(),
        }

        encoder
            .init(AMFSurfaceFormat::Nv12, width as i32, height as i32)
            .map_err(|e| anyhow!("AMF encoder.init({codec:?}, {width}x{height}) failed: {e:?}"))?;

        Ok(Self {
            context,
            encoder,
            surface_cache: Vec::with_capacity(4),
            codec,
            width,
            height,
            fps,
            qp,
            frame_index: 0,
        })
    }

    fn wrap_texture_cached(&mut self, texture: &ID3D11Texture2D) -> Result<AMFSurface> {
        let key = texture.as_raw() as usize;
        if let Some((_, surf)) = self.surface_cache.iter().find(|(k, _)| *k == key) {
            if surf.is_reusable() {
                return Ok(surf.clone());
            }
        }
        let surface = self
            .context
            .create_surface_from_dx11_native(texture)
            .map_err(|e| anyhow!("AMF create_surface_from_dx11_native failed: {e:?}"))?;
        if self.surface_cache.len() < 6 {
            if let Some(slot) = self.surface_cache.iter_mut().find(|(k, _)| *k == key) {
                slot.1 = surface.clone();
            } else {
                self.surface_cache.push((key, surface.clone()));
            }
        }
        Ok(surface)
    }

    /// Blocking submit variant used by `--bench-floor` to guarantee 100% of frames are accepted
    /// and encoded by VCN silicon (measuring true sustained hardware FPS ceiling).
    pub fn encode_texture_blocking(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_ns: i64,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedPacket>> {
        let surface = self.wrap_texture_cached(texture)?;
        surface.set_pts(pts_ns / 100);
        let want_idr = force_keyframe || self.frame_index == 0;
        if want_idr {
            match self.codec {
                VideoCodec::Hevc => {
                    let _ = surface.set_property(
                        AMF_VIDEO_ENCODER_HEVC_FORCE_PICTURE_TYPE,
                        AMFVideoEncoderHevcPictureType::Idr as i64,
                    );
                }
                VideoCodec::H264 => {
                    let _ = surface.set_property(
                        AMF_VIDEO_ENCODER_FORCE_PICTURE_TYPE,
                        AMFVideoEncoderPictureType::Idr as i64,
                    );
                }
                _ => {}
            }
        }
        let mut packets = Vec::with_capacity(2);
        loop {
            match self.encoder.submit_input(&surface) {
                Ok(()) => break,
                Err(AMFError::InputFull) => {
                    self.drain_ready_outputs(&mut packets)?;
                    std::thread::sleep(Duration::from_micros(100));
                }
                Err(e) => bail!("AMF submit_input failed: {e:?}"),
            }
        }
        self.frame_index += 1;
        self.drain_ready_outputs(&mut packets)?;
        Ok(packets)
    }

    fn drain_ready_outputs(&self, out: &mut Vec<EncodedPacket>) -> Result<bool> {
        loop {
            match self.encoder.query_output() {
                Ok(data) => {
                    let buffer: AMFBuffer = data
                        .cast()
                        .map_err(|_| anyhow!("AMF output was not an AMFBuffer"))?;
                    let ptr = buffer.get_native() as *const u8;
                    let size = buffer.get_size().max(0) as usize;
                    if !ptr.is_null() && size > 0 {
                        let bytes = unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec();
                        let pts_ns = buffer.get_pts().saturating_mul(100);
                        let is_keyframe = match self.codec {
                            VideoCodec::Hevc => nal::is_hevc_irap(&bytes),
                            VideoCodec::H264 => nal::is_h264_idr(&bytes),
                            _ => true,
                        };
                        out.push(EncodedPacket {
                            track_id: TrackId::VIDEO,
                            pts_ns,
                            dts_ns: pts_ns,
                            duration_ns: 0,
                            is_keyframe,
                            data: bytes,
                        });
                    }
                }
                Err(AMFError::Repeat) => return Ok(false),
                Err(AMFError::Eof) => return Ok(true),
                Err(e) => bail!("AMF query_output error: {e:?}"),
            }
        }
    }
}

impl VideoEncoder for AmfEncoder {
    fn backend_name(&self) -> String {
        format!(
            "AMD AMF Direct ({}, QP {})",
            self.codec.display_name(),
            self.qp
        )
    }

    fn track_config(&self) -> VideoTrackConfig {
        VideoTrackConfig {
            width: self.width,
            height: self.height,
            fps_num: self.fps,
            fps_den: 1,
            codec: self.codec,
            codec_private: Vec::new(),
        }
    }

    fn input_format(&self) -> EncoderInputFormat {
        EncoderInputFormat::Nv12Texture
    }

    fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_ns: i64,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedPacket>> {
        let surface = self.wrap_texture_cached(texture)?;
        surface.set_pts(pts_ns / 100);

        let want_idr = force_keyframe || self.frame_index == 0;
        if want_idr {
            match self.codec {
                VideoCodec::Hevc => {
                    let _ = surface.set_property(
                        AMF_VIDEO_ENCODER_HEVC_FORCE_PICTURE_TYPE,
                        AMFVideoEncoderHevcPictureType::Idr as i64,
                    );
                }
                VideoCodec::H264 => {
                    let _ = surface.set_property(
                        AMF_VIDEO_ENCODER_FORCE_PICTURE_TYPE,
                        AMFVideoEncoderPictureType::Idr as i64,
                    );
                    let _ = surface.set_property(AMF_VIDEO_ENCODER_INSERT_SPS, true);
                    let _ = surface.set_property(AMF_VIDEO_ENCODER_INSERT_PPS, true);
                }
                _ => {}
            }
        } else {
            // Clear forced picture type on reused surface wrappers.
            match self.codec {
                VideoCodec::Hevc => {
                    let _ = surface.set_property(
                        AMF_VIDEO_ENCODER_HEVC_FORCE_PICTURE_TYPE,
                        AMFVideoEncoderHevcPictureType::None as i64,
                    );
                }
                VideoCodec::H264 => {
                    let _ = surface.set_property(
                        AMF_VIDEO_ENCODER_FORCE_PICTURE_TYPE,
                        AMFVideoEncoderPictureType::None as i64,
                    );
                }
                _ => {}
            }
        }

        let mut packets = Vec::with_capacity(2);
        for _ in 0..32 {
            match self.encoder.submit_input(&surface) {
                Ok(()) => break,
                Err(AMFError::InputFull) => {
                    self.drain_ready_outputs(&mut packets)?;
                    std::thread::yield_now();
                }
                Err(e) => bail!("AMF submit_input failed: {e:?}"),
            }
        }

        self.frame_index += 1;
        self.drain_ready_outputs(&mut packets)?;
        Ok(packets)
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::new();
        for _ in 0..200 {
            match self.encoder.drain() {
                Ok(()) => break,
                Err(AMFError::InputFull) => {
                    self.drain_ready_outputs(&mut packets)?;
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
        for _ in 0..200 {
            if self.drain_ready_outputs(&mut packets)? {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(packets)
    }
}

impl Drop for AmfEncoder {
    fn drop(&mut self) {
        self.surface_cache.clear();
        let _ = self.encoder.terminate();
        let _ = self.context.terminate();
    }
}
