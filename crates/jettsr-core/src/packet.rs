use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TrackId(pub u8);

impl TrackId {
    pub const VIDEO: Self = Self(1);
    pub const AUDIO_PRIMARY: Self = Self(2);
    pub const AUDIO_MIC: Self = Self(3);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
    /// Bit-exact 24-bit BGR (`BI_RGB`) for mathematically lossless MKV.
    RawBgr24,
    /// Bit-exact 32-bit BGRA (`BI_RGB`) for mathematically lossless MKV.
    RawBgra32,
}

impl VideoCodec {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::H264 => "H.264 (AVC)",
            Self::Hevc => "H.265 (HEVC)",
            Self::Av1 => "AV1",
            Self::RawBgr24 => "Raw BGR24 (Bit-Exact)",
            Self::RawBgra32 => "Raw BGRA32 (Bit-Exact)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodec {
    PcmS16Le,
    Flac,
    AacLc,
}

impl AudioCodec {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::PcmS16Le => "PCM 16-bit (Lossless)",
            Self::Flac => "FLAC (Lossless)",
            Self::AacLc => "AAC-LC",
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoTrackConfig {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub codec: VideoCodec,
    /// Optional Annex-B parameter sets or raw codec private bytes supplied upfront.
    pub codec_private: Vec<u8>,
}

impl VideoTrackConfig {
    pub fn fps_f64(&self) -> f64 {
        if self.fps_den == 0 {
            60.0
        } else {
            self.fps_num as f64 / self.fps_den as f64
        }
    }
}

#[derive(Debug, Clone)]
pub struct AudioTrackConfig {
    pub track_id: TrackId,
    pub name: String,
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    /// For FLAC: 42-byte `fLaC` + STREAMINFO; for AAC: 2-byte AudioSpecificConfig.
    pub codec_private: Vec<u8>,
}

/// A compressed (or bit-exact raw) video or audio payload ready for a `PacketSink`.
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub track_id: TrackId,
    /// Presentation timestamp relative to recording start, in nanoseconds.
    pub pts_ns: i64,
    /// Decode timestamp relative to recording start, in nanoseconds.
    pub dts_ns: i64,
    /// Optional duration in nanoseconds (0 if unknown / VFR).
    pub duration_ns: i64,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
}

/// Build the 2-byte MPEG-4 AudioSpecificConfig for AAC-LC (object type = 2).
pub fn build_aac_lc_audio_specific_config(sample_rate: u32, channels: u16) -> Vec<u8> {
    let freq_idx: u8 = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        7_350 => 12,
        _ => 3, // default 48 kHz
    };
    let object_type: u8 = 2; // AAC-LC
    let ch = (channels as u8).clamp(1, 7);
    let b0 = (object_type << 3) | (freq_idx >> 1);
    let b1 = ((freq_idx & 1) << 7) | (ch << 3);
    vec![b0, b1]
}
