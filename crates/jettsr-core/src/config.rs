use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::packet::{AudioCodec, VideoCodec};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureTargetConfig {
    PrimaryMonitor,
    MonitorIndex(usize),
    WindowTitle(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QualityTier {
    /// Default: 100% GPU zero-copy HW CQP (QP 14-18). ~6-25 MB/s at 1080p 60-240 FPS.
    VisuallyLossless,
    /// 100% GPU zero-copy HW CQP = 0 (true lossless on NVIDIA NVENC; YUV-lossless on AMD VCN).
    HardwareQp0,
    /// 100% bit-exact BGR24 in MKV via staging texture ring buffer (high NVMe bandwidth required).
    BitExactRgb,
}

impl QualityTier {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::VisuallyLossless => "Visually Lossless (HW CQP)",
            Self::HardwareQp0 => "Hardware QP=0 (Zero Quantization)",
            Self::BitExactRgb => "Bit-Exact RGB (Raw MKV)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EncoderPreference {
    Auto,
    AmdAmf,
    NvidiaNvenc,
    MediaFoundation,
    RawRgb,
}

impl EncoderPreference {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Auto => "Auto (Best HW)",
            Self::AmdAmf => "AMD AMF (Direct)",
            Self::NvidiaNvenc => "NVIDIA NVENC (Direct)",
            Self::MediaFoundation => "Media Foundation (HW)",
            Self::RawRgb => "Raw RGB (CPU Staging)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContainerFormat {
    Mkv,
    Fmp4,
}

impl ContainerFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mkv => "mkv",
            Self::Fmp4 => "mp4",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCaptureMode {
    SystemLoopback,
    TargetAppLoopback,
    None,
}

impl AudioCaptureMode {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::SystemLoopback => "All System Audio",
            Self::TargetAppLoopback => "Target App Audio Only",
            Self::None => "No Desktop Audio",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreferredVideoCodec {
    Auto,
    Hevc,
    H264,
    Av1,
}

impl PreferredVideoCodec {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Auto => "Auto (HEVC -> H.264)",
            Self::Hevc => "HEVC (H.265)",
            Self::H264 => "H.264 (AVC)",
            Self::Av1 => "AV1",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreferredAudioCodec {
    Auto,
    Pcm,
    Flac,
    Aac,
}

impl PreferredAudioCodec {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Auto => "Auto (FLAC in MKV / AAC in MP4)",
            Self::Pcm => "PCM (Uncompressed Lossless)",
            Self::Flac => "FLAC (Compressed Lossless)",
            Self::Aac => "AAC-LC (Universal)",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingConfig {
    pub target: CaptureTargetConfig,
    /// Target FPS cap (0 = uncapped native monitor/window rate).
    pub fps_cap: u32,
    pub quality_tier: QualityTier,
    /// Constant QP used when `quality_tier == VisuallyLossless` (lower = higher quality; 14-18 sweet spot).
    pub cqp: u8,
    pub video_codec: PreferredVideoCodec,
    pub encoder_preference: EncoderPreference,
    pub container: ContainerFormat,
    pub audio_mode: AudioCaptureMode,
    pub audio_codec: PreferredAudioCodec,
    pub capture_mic: bool,
    pub capture_cursor: bool,
    /// Hide the yellow Windows capture border where Windows 11 allows borderless capture.
    pub capture_border: bool,
    pub output_dir: PathBuf,
    /// Global hotkey text label for display/persistence.
    pub toggle_record_hotkey: String,
    pub record_active_window_hotkey: String,
    /// Off by default: permits MCP server (`--mcp`) and CLI automation commands (`start`/`stop`/`record`/`sources`)
    /// plus the local Named Pipe control listener.
    pub allow_ai_cli_control: bool,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        let output_dir = default_output_dir();
        Self {
            target: CaptureTargetConfig::PrimaryMonitor,
            fps_cap: 120,
            quality_tier: QualityTier::VisuallyLossless,
            cqp: 16,
            video_codec: PreferredVideoCodec::Auto,
            encoder_preference: EncoderPreference::Auto,
            container: ContainerFormat::Mkv,
            audio_mode: AudioCaptureMode::SystemLoopback,
            audio_codec: PreferredAudioCodec::Auto,
            capture_mic: false,
            capture_cursor: true,
            capture_border: false,
            output_dir,
            toggle_record_hotkey: "Ctrl+Shift+R".to_string(),
            record_active_window_hotkey: "Ctrl+Shift+W".to_string(),
            allow_ai_cli_control: false,
        }
    }
}

impl RecordingConfig {
    /// Resolve effective audio codec compatible with the selected container.
    pub fn effective_audio_codec(&self) -> AudioCodec {
        match (self.container, self.audio_codec) {
            (ContainerFormat::Fmp4, _) => AudioCodec::AacLc,
            (ContainerFormat::Mkv, PreferredAudioCodec::Auto) => AudioCodec::Flac,
            (ContainerFormat::Mkv, PreferredAudioCodec::Flac) => AudioCodec::Flac,
            (ContainerFormat::Mkv, PreferredAudioCodec::Pcm) => AudioCodec::PcmS16Le,
            (ContainerFormat::Mkv, PreferredAudioCodec::Aac) => AudioCodec::AacLc,
        }
    }

    /// Resolve effective container (Bit-Exact RGB always requires MKV).
    pub fn effective_container(&self) -> ContainerFormat {
        if self.quality_tier == QualityTier::BitExactRgb {
            ContainerFormat::Mkv
        } else {
            self.container
        }
    }

    /// Resolve preferred video codec order to try.
    pub fn preferred_video_codecs(&self) -> Vec<VideoCodec> {
        if self.quality_tier == QualityTier::BitExactRgb {
            return vec![VideoCodec::RawBgr24];
        }
        match self.video_codec {
            PreferredVideoCodec::Auto => vec![VideoCodec::Hevc, VideoCodec::H264],
            PreferredVideoCodec::Hevc => vec![VideoCodec::Hevc, VideoCodec::H264],
            PreferredVideoCodec::H264 => vec![VideoCodec::H264, VideoCodec::Hevc],
            PreferredVideoCodec::Av1 => vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
        }
    }

    pub fn effective_qp(&self) -> u8 {
        match self.quality_tier {
            QualityTier::VisuallyLossless => self.cqp.clamp(10, 35),
            QualityTier::HardwareQp0 => 0,
            QualityTier::BitExactRgb => 0,
        }
    }

    pub fn default_config_path() -> PathBuf {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            PathBuf::from(local_app_data).join("JettSR").join("config.toml")
        } else {
            PathBuf::from("jettsr.toml")
        }
    }

    pub fn load_or_default(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config dir {}", parent.display()))?;
        }
        let serialized = toml::to_string_pretty(self)?;
        std::fs::write(path, serialized)
            .with_context(|| format!("failed to write config {}", path.display()))?;
        Ok(())
    }
}

fn default_output_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        PathBuf::from(profile).join("Videos").join("JettSR")
    } else {
        PathBuf::from("recordings")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_toml() {
        let cfg = RecordingConfig::default();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let decoded: RecordingConfig = toml::from_str(&text).unwrap();
        assert_eq!(decoded.fps_cap, 120);
        assert_eq!(decoded.cqp, 16);
        assert_eq!(decoded.container, ContainerFormat::Mkv);
    }

    #[test]
    fn bit_exact_rgb_forces_mkv() {
        let mut cfg = RecordingConfig::default();
        cfg.container = ContainerFormat::Fmp4;
        cfg.quality_tier = QualityTier::BitExactRgb;
        assert_eq!(cfg.effective_container(), ContainerFormat::Mkv);
    }
}
