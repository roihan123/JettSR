//! Zero-CPU uncompressed 16-bit little-endian PCM audio encoder adapter for MKV.

use anyhow::Result;
use jettsr_core::packet::{AudioCodec, AudioTrackConfig, EncodedPacket, TrackId};
use jettsr_core::seams::AudioEncoder;

pub struct PcmAudioEncoder {
    track_id: TrackId,
    name: String,
    sample_rate: u32,
    channels: u16,
}

impl PcmAudioEncoder {
    pub fn new(track_id: TrackId, name: String, sample_rate: u32, channels: u16) -> Self {
        Self {
            track_id,
            name,
            sample_rate,
            channels,
        }
    }
}

impl AudioEncoder for PcmAudioEncoder {
    fn track_config(&self) -> AudioTrackConfig {
        AudioTrackConfig {
            track_id: self.track_id,
            name: self.name.clone(),
            codec: AudioCodec::PcmS16Le,
            sample_rate: self.sample_rate,
            channels: self.channels,
            bits_per_sample: 16,
            codec_private: Vec::new(),
        }
    }

    fn encode_pcm_i16(&mut self, interleaved: &[i16], pts_ns: i64) -> Result<Vec<EncodedPacket>> {
        if interleaved.is_empty() {
            return Ok(Vec::new());
        }
        let mut bytes = Vec::with_capacity(interleaved.len() * 2);
        for &s in interleaved {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        let frames = interleaved.len() as i64 / self.channels.max(1) as i64;
        let duration_ns = frames * 1_000_000_000 / self.sample_rate.max(1) as i64;
        Ok(vec![EncodedPacket {
            track_id: self.track_id,
            pts_ns,
            dts_ns: pts_ns,
            duration_ns,
            is_keyframe: true,
            data: bytes,
        }])
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        Ok(Vec::new())
    }
}
