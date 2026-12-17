//! Zero-dependency Windows built-in Media Foundation AAC-LC audio encoder (`CLSID_AACMFTEncoder`).

use anyhow::{Context, Result};
use jettsr_core::packet::{
    AudioCodec, AudioTrackConfig, EncodedPacket, TrackId, build_aac_lc_audio_specific_config,
};
use jettsr_core::seams::AudioEncoder;
use windows::Win32::Media::MediaFoundation::{
    AACMFTEncoder, IMFMediaBuffer, IMFTransform, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MFAudioFormat_AAC,
    MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};

pub struct MfAacAudioEncoder {
    transform: IMFTransform,
    provides_samples: bool,
    track_id: TrackId,
    name: String,
    sample_rate: u32,
    channels: u16,
    codec_private: Vec<u8>,
}

unsafe impl Send for MfAacAudioEncoder {}

impl MfAacAudioEncoder {
    pub fn new(track_id: TrackId, name: String, sample_rate: u32, channels: u16) -> Result<Self> {
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER) }
                .context("CoCreateInstance(AACMFTEncoder) failed")?;

        let block_align = channels * 2; // 16-bit PCM
        let avg_bytes_in = sample_rate * (block_align as u32);

        let in_type = unsafe { MFCreateMediaType() }?;
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            in_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            in_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
            in_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels as u32)?;
            in_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align as u32)?;
            in_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_in)?;
            transform
                .SetInputType(0, &in_type, 0)
                .context("AAC MFT SetInputType(PCM) failed")?;
        }

        let out_type = unsafe { MFCreateMediaType() }?;
        unsafe {
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            out_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
            out_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels as u32)?;
            // 192 kbps = 24,000 bytes/sec (Windows AAC MFT supports 12k, 16k, 20k, 24k bytes/sec)
            out_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?;
            // 0 = raw AAC frames (no ADTS header — required for MP4 `mp4a` & MKV `A_AAC`)
            out_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            out_type.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
            transform
                .SetOutputType(0, &out_type, 0)
                .context("AAC MFT SetOutputType(AAC) failed")?;
        }

        let out_info = unsafe { transform.GetOutputStreamInfo(0) }?;
        let provides_samples = (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;

        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        let codec_private = build_aac_lc_audio_specific_config(sample_rate, channels);

        Ok(Self {
            transform,
            provides_samples,
            track_id,
            name,
            sample_rate,
            channels,
            codec_private,
        })
    }

    fn drain_outputs(&self, out: &mut Vec<EncodedPacket>) -> Result<()> {
        loop {
            let sample = if self.provides_samples {
                None
            } else {
                let s = unsafe { MFCreateSample() }?;
                let buf = unsafe { MFCreateMemoryBuffer(8192) }?;
                unsafe { s.AddBuffer(&buf)? };
                Some(s)
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = unsafe { self.transform.ProcessOutput(0, &mut out_buf, &mut status) };

            let got = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pSample) };
            let _ev = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents) };

            if res.is_err() {
                break;
            }
            if let Some(sample) = got {
                let pts_100ns = unsafe { sample.GetSampleTime() }.unwrap_or(0);
                let dur_100ns = unsafe { sample.GetSampleDuration() }.unwrap_or(0);
                let contiguous: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer() }?;
                let mut ptr = std::ptr::null_mut();
                let mut cur_len = 0u32;
                unsafe { contiguous.Lock(&mut ptr, None, Some(&mut cur_len)) }?;
                let bytes = if !ptr.is_null() && cur_len > 0 {
                    unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) }.to_vec()
                } else {
                    Vec::new()
                };
                unsafe {
                    let _ = contiguous.Unlock();
                }
                if !bytes.is_empty() {
                    let pts_ns = pts_100ns.saturating_mul(100);
                    out.push(EncodedPacket {
                        track_id: self.track_id,
                        pts_ns,
                        dts_ns: pts_ns,
                        duration_ns: dur_100ns.saturating_mul(100),
                        is_keyframe: true,
                        data: bytes,
                    });
                }
            }
        }
        Ok(())
    }
}

impl AudioEncoder for MfAacAudioEncoder {
    fn track_config(&self) -> AudioTrackConfig {
        AudioTrackConfig {
            track_id: self.track_id,
            name: self.name.clone(),
            codec: AudioCodec::AacLc,
            sample_rate: self.sample_rate,
            channels: self.channels,
            bits_per_sample: 16,
            codec_private: self.codec_private.clone(),
        }
    }

    fn encode_pcm_i16(&mut self, interleaved: &[i16], pts_ns: i64) -> Result<Vec<EncodedPacket>> {
        if interleaved.is_empty() {
            return Ok(Vec::new());
        }
        let byte_len = (interleaved.len() * 2) as u32;
        let buf = unsafe { MFCreateMemoryBuffer(byte_len) }?;
        let mut ptr = std::ptr::null_mut();
        unsafe {
            buf.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(
                interleaved.as_ptr() as *const u8,
                ptr,
                byte_len as usize,
            );
            buf.Unlock()?;
            buf.SetCurrentLength(byte_len)?;
        }

        let frames = interleaved.len() as i64 / self.channels.max(1) as i64;
        let dur_100ns = frames * 10_000_000 / self.sample_rate.max(1) as i64;
        let sample = unsafe { MFCreateSample() }?;
        unsafe {
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(pts_ns / 100)?;
            sample.SetSampleDuration(dur_100ns)?;
            self.transform.ProcessInput(0, &sample, 0)?;
        }

        let mut out = Vec::new();
        self.drain_outputs(&mut out)?;
        Ok(out)
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        let mut out = Vec::new();
        self.drain_outputs(&mut out)?;
        Ok(out)
    }
}
