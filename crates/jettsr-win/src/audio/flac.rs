//! Pure-Rust streaming lossless FLAC encoder adapter for Matroska (`A_FLAC`).

use anyhow::{Result, anyhow};
use flacenc::bitsink::ByteSink;
use flacenc::component::{BitRepr, StreamInfo};
use flacenc::config;
use flacenc::error::{Verified, Verify};
use flacenc::source::{Fill, FrameBuf};
use jettsr_core::packet::{AudioCodec, AudioTrackConfig, EncodedPacket, TrackId};
use jettsr_core::seams::AudioEncoder;

const FLAC_BLOCK_SIZE: usize = 1152; // 24ms at 48kHz — low latency & strong lossless compression

pub struct FlacAudioEncoder {
    track_id: TrackId,
    name: String,
    sample_rate: u32,
    channels: u16,
    verified_cfg: Verified<config::Encoder>,
    stream_info: StreamInfo,
    codec_private: Vec<u8>,
    frame_buf: FrameBuf,
    pending_i32: Vec<i32>,
    pending_start_pts_ns: Option<i64>,
    frame_number: usize,
}

impl FlacAudioEncoder {
    pub fn new(track_id: TrackId, name: String, sample_rate: u32, channels: u16) -> Result<Self> {
        let mut cfg = config::Encoder::default();
        cfg.block_size = FLAC_BLOCK_SIZE;
        cfg.multithread = false;
        let verified_cfg = cfg
            .into_verified()
            .map_err(|(_, e)| anyhow!("invalid FLAC encoder config: {e}"))?;

        let mut stream_info = StreamInfo::new(sample_rate as usize, channels as usize, 16)
            .map_err(|e| anyhow!("FLAC StreamInfo error: {e}"))?;
        let _ = stream_info.set_block_sizes(FLAC_BLOCK_SIZE, FLAC_BLOCK_SIZE);

        // Build 42-byte MKV A_FLAC CodecPrivate: "fLaC" + last-metadata-block header (STREAMINFO, 34B) + STREAMINFO.
        let mut si_sink = ByteSink::new();
        stream_info
            .write(&mut si_sink)
            .map_err(|e| anyhow!("FLAC StreamInfo serialize error: {e:?}"))?;
        let si_bytes = si_sink.as_slice();
        let mut codec_private = Vec::with_capacity(8 + si_bytes.len());
        codec_private.extend_from_slice(b"fLaC");
        // Bit 7 = is_last (1), bits 0..6 = block_type 0 (STREAMINFO), 24-bit big-endian length (34).
        let len = si_bytes.len() as u32;
        codec_private.push(0x80);
        codec_private.push(((len >> 16) & 0xFF) as u8);
        codec_private.push(((len >> 8) & 0xFF) as u8);
        codec_private.push((len & 0xFF) as u8);
        codec_private.extend_from_slice(si_bytes);

        let frame_buf = FrameBuf::with_size(channels as usize, FLAC_BLOCK_SIZE)
            .map_err(|e| anyhow!("FLAC FrameBuf alloc failed: {e}"))?;

        Ok(Self {
            track_id,
            name,
            sample_rate,
            channels,
            verified_cfg,
            stream_info,
            codec_private,
            frame_buf,
            pending_i32: Vec::with_capacity(FLAC_BLOCK_SIZE * channels as usize * 2),
            pending_start_pts_ns: None,
            frame_number: 0,
        })
    }

    fn encode_block(&mut self, block_interleaved: &[i32], pts_ns: i64) -> Result<EncodedPacket> {
        encode_flac_block_inner(
            self.track_id,
            self.sample_rate,
            self.channels,
            &self.verified_cfg,
            &self.stream_info,
            &mut self.frame_buf,
            &mut self.frame_number,
            block_interleaved,
            pts_ns,
        )
    }
}

impl AudioEncoder for FlacAudioEncoder {
    fn track_config(&self) -> AudioTrackConfig {
        AudioTrackConfig {
            track_id: self.track_id,
            name: self.name.clone(),
            codec: AudioCodec::Flac,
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
        let ch = self.channels as usize;
        let block_samples = FLAC_BLOCK_SIZE * ch;
        let block_dur_ns = (FLAC_BLOCK_SIZE as i64) * 1_000_000_000 / (self.sample_rate as i64);

        // Keep pending_start_pts_ns locked to incoming sample clock to prevent drift across silence gaps.
        let buffered_frames = (self.pending_i32.len() / ch) as i64;
        let buffered_dur_ns = buffered_frames * 1_000_000_000 / (self.sample_rate as i64);
        let expected_start = pts_ns.saturating_sub(buffered_dur_ns);
        match self.pending_start_pts_ns {
            None => self.pending_start_pts_ns = Some(expected_start),
            Some(cur) if (cur - expected_start).abs() > 25_000_000 => {
                self.pending_start_pts_ns = Some(expected_start);
            }
            _ => {}
        }

        self.pending_i32
            .extend(interleaved.iter().map(|&s| s as i32));

        let mut out = Vec::new();
        let mut offset = 0usize;
        while self.pending_i32.len().saturating_sub(offset) >= block_samples {
            let block_pts = self.pending_start_pts_ns.unwrap_or(pts_ns);
            self.pending_start_pts_ns = Some(block_pts + block_dur_ns);
            // Zero-allocation slice encode directly from pending buffer!
            let pkt = encode_flac_block_inner(
                self.track_id,
                self.sample_rate,
                self.channels,
                &self.verified_cfg,
                &self.stream_info,
                &mut self.frame_buf,
                &mut self.frame_number,
                &self.pending_i32[offset..offset + block_samples],
                block_pts,
            )?;
            out.push(pkt);
            offset += block_samples;
        }
        if offset > 0 {
            self.pending_i32.drain(..offset);
        }
        Ok(out)
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        if self.pending_i32.is_empty() {
            return Ok(Vec::new());
        }
        let ch = self.channels as usize;
        let block_samples = FLAC_BLOCK_SIZE * ch;
        self.pending_i32.resize(block_samples, 0);
        let block = std::mem::take(&mut self.pending_i32);
        let pts = self.pending_start_pts_ns.take().unwrap_or(0);
        Ok(vec![self.encode_block(&block, pts)?])
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_flac_block_inner(
    track_id: TrackId,
    sample_rate: u32,
    channels: u16,
    verified_cfg: &Verified<config::Encoder>,
    stream_info: &StreamInfo,
    frame_buf: &mut FrameBuf,
    frame_number: &mut usize,
    block_interleaved: &[i32],
    pts_ns: i64,
) -> Result<EncodedPacket> {
    let ch = channels as usize;
    let frames = block_interleaved.len() / ch;
    frame_buf
        .fill_interleaved(block_interleaved)
        .map_err(|e| anyhow!("FLAC fill_interleaved error: {e}"))?;
    let frame = flacenc::encode_fixed_size_frame(verified_cfg, frame_buf, *frame_number, stream_info)
        .map_err(|e| anyhow!("FLAC encode_fixed_size_frame error: {e}"))?;
    *frame_number += 1;

    let mut sink = ByteSink::new();
    frame
        .write(&mut sink)
        .map_err(|e| anyhow!("FLAC frame serialize error: {e:?}"))?;

    let duration_ns = (frames as i64) * 1_000_000_000 / (sample_rate as i64);
    Ok(EncodedPacket {
        track_id,
        pts_ns,
        dts_ns: pts_ns,
        duration_ns,
        is_keyframe: true,
        data: sink.as_slice().to_vec(),
    })
}
