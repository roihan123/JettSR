pub mod amf;
pub mod mf_hw;
pub mod nvenc;
pub mod raw_rgb;

use anyhow::{Result, bail};
use jettsr_core::config::{EncoderPreference, QualityTier, RecordingConfig};
use jettsr_core::packet::{EncodedPacket, VideoTrackConfig};
use tracing::{info, warn};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use crate::gpu::device::GpuContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderInputFormat {
    /// Zero-copy hardware NV12 texture produced by `Nv12VideoProcessor`.
    Nv12Texture,
    /// Native BGRA texture directly from WGC (used for bit-exact RGB lossless).
    BgraTexture,
}

/// Deep video encoder seam with 4 concrete adapters:
/// `AmfEncoder` (AMD), `NvencEncoder` (NVIDIA), `MfHwEncoder` (Universal Windows HW), `RawRgbEncoder` (Bit-exact).
pub trait VideoEncoder: Send {
    fn backend_name(&self) -> String;
    fn track_config(&self) -> VideoTrackConfig;
    fn input_format(&self) -> EncoderInputFormat;
    fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_ns: i64,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedPacket>>;
    fn flush(&mut self) -> Result<Vec<EncodedPacket>>;
}

pub fn create_video_encoder(
    gpu: &GpuContext,
    width: u32,
    height: u32,
    fps: u32,
    config: &RecordingConfig,
) -> Result<Box<dyn VideoEncoder>> {
    if config.quality_tier == QualityTier::BitExactRgb
        || config.encoder_preference == EncoderPreference::RawRgb
    {
        let enc = raw_rgb::RawRgbEncoder::new(&gpu.device, &gpu.context, width, height, fps)?;
        return Ok(Box::new(enc));
    }

    let qp = config.effective_qp();
    let codecs = config.preferred_video_codecs();
    let mut errors = Vec::new();

    let order: Vec<EncoderPreference> = match config.encoder_preference {
        EncoderPreference::Auto => vec![
            EncoderPreference::AmdAmf,
            EncoderPreference::NvidiaNvenc,
            EncoderPreference::MediaFoundation,
        ],
        other => vec![other],
    };

    for &backend in &order {
        for &codec in &codecs {
            let attempt: Result<Box<dyn VideoEncoder>> = match backend {
                EncoderPreference::AmdAmf => {
                    amf::AmfEncoder::new(&gpu.device, width, height, fps, codec, qp)
                        .map(|e| Box::new(e) as Box<dyn VideoEncoder>)
                }
                EncoderPreference::NvidiaNvenc => {
                    nvenc::NvencEncoder::new(&gpu.device, width, height, fps, codec, qp)
                        .map(|e| Box::new(e) as Box<dyn VideoEncoder>)
                }
                EncoderPreference::MediaFoundation => mf_hw::MfHwEncoder::new(
                    &gpu.mf_dxgi_manager,
                    width,
                    height,
                    fps,
                    codec,
                    qp,
                )
                .map(|e| Box::new(e) as Box<dyn VideoEncoder>),
                EncoderPreference::RawRgb | EncoderPreference::Auto => continue,
            };

            match attempt {
                Ok(enc) => {
                    info!(
                        "Selected video encoder: {} ({}x{} @ {}fps, QP={})",
                        enc.backend_name(),
                        width,
                        height,
                        fps,
                        qp
                    );
                    return Ok(enc);
                }
                Err(e) => {
                    warn!("Encoder candidate {backend:?} / {codec:?} unavailable: {e:#}");
                    errors.push(format!("{backend:?}/{codec:?}: {e}"));
                }
            }
        }
    }

    bail!(
        "No hardware video encoder could be initialized:\n  - {}",
        errors.join("\n  - ")
    )
}
