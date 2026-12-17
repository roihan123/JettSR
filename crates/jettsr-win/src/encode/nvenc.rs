//! Direct NVIDIA NVENC hardware encoder stub / runtime detector (`nvEncodeAPI64.dll`).
//!
//! Dynamically checks `nvEncodeAPI64.dll` from the installed NVIDIA GeForce/RTX driver.
//! On NVIDIA GPUs without a direct NVENC session yet, cleanly defers to `MfHwEncoder`
//! while keeping the seam and runtime detection ready for full NVENC lossless 4:4:4 wiring.

use anyhow::{Result, bail};
use jettsr_core::packet::{EncodedPacket, VideoCodec, VideoTrackConfig};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};

use super::{EncoderInputFormat, VideoEncoder};

pub struct NvencEncoder {
    _unused: (),
}

impl NvencEncoder {
    pub fn new(
        _d3d_device: &ID3D11Device,
        _width: u32,
        _height: u32,
        _fps: u32,
        codec: VideoCodec,
        qp: u8,
    ) -> Result<Self> {
        // Verify NVIDIA driver runtime exists before attempting NVENC.
        let _lib = unsafe { libloading::Library::new("nvEncodeAPI64.dll") }
            .map_err(|_| anyhow::anyhow!("nvEncodeAPI64.dll not present on this system"))?;

        // Verified primary-source hardware rule: NVENC AV1 does NOT support lossless (QP=0).
        if codec == VideoCodec::Av1 && qp == 0 {
            bail!("NVENC AV1 does not support hardware lossless mode (NV_ENC_CAPS_SUPPORT_LOSSLESS_ENCODE=0)");
        }

        // Direct NVENC C-ABI session wiring is deferred until tested on physical NVIDIA hardware;
        // returning an error here lets Auto fall through cleanly to zero-copy MF HW MFT on RTX cards.
        bail!("Direct NVENC session pending NVIDIA GPU validation; falling back to zero-copy MF HW MFT")
    }
}

impl VideoEncoder for NvencEncoder {
    fn backend_name(&self) -> String {
        "NVIDIA NVENC Direct".to_string()
    }

    fn track_config(&self) -> VideoTrackConfig {
        unreachable!()
    }

    fn input_format(&self) -> EncoderInputFormat {
        EncoderInputFormat::Nv12Texture
    }

    fn encode_texture(
        &mut self,
        _texture: &ID3D11Texture2D,
        _pts_ns: i64,
        _force_keyframe: bool,
    ) -> Result<Vec<EncodedPacket>> {
        unreachable!()
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        unreachable!()
    }
}
