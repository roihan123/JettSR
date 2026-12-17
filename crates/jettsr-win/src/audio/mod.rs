pub mod flac;
pub mod mf_aac;
pub mod pcm;
pub mod wasapi;

use anyhow::Result;
use jettsr_core::packet::{AudioCodec, TrackId};
use jettsr_core::seams::AudioEncoder;

pub fn create_audio_encoder(
    track_id: TrackId,
    name: impl Into<String>,
    codec: AudioCodec,
    sample_rate: u32,
    channels: u16,
) -> Result<Box<dyn AudioEncoder>> {
    let name = name.into();
    match codec {
        AudioCodec::PcmS16Le => Ok(Box::new(pcm::PcmAudioEncoder::new(
            track_id,
            name,
            sample_rate,
            channels,
        ))),
        AudioCodec::Flac => Ok(Box::new(flac::FlacAudioEncoder::new(
            track_id,
            name,
            sample_rate,
            channels,
        )?)),
        AudioCodec::AacLc => Ok(Box::new(mf_aac::MfAacAudioEncoder::new(
            track_id,
            name,
            sample_rate,
            channels,
        )?)),
    }
}
