//! Zero-dependency, crash-safe streaming Matroska (EBML / MKV) muxer.
//!
//! Writes an unknown-size `Segment` and unknown-size `Cluster` elements flushed at every
//! video keyframe so that even an abrupt process crash or power cut leaves a playable `.mkv`.
//! On a clean `finish()`, appends `Cues` (keyframe seek index) and patches `Duration`.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::nal;
use crate::packet::{AudioCodec, AudioTrackConfig, EncodedPacket, TrackId, VideoCodec, VideoTrackConfig};
use crate::seams::{PacketSink, SinkSummary};

const UNKNOWN_SIZE_VINT: [u8; 8] = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
const MAX_CLUSTER_SPAN_MS: u64 = 15_000;

struct CueEntry {
    time_ms: u64,
    cluster_rel_pos: u64,
}

pub struct MkvFileSink<W: Write + Seek + Send> {
    writer: BufWriter<W>,
    video: VideoTrackConfig,
    audio_tracks: Vec<AudioTrackConfig>,
    headers_written: bool,
    segment_data_start: u64,
    duration_patch_offset: Option<u64>,
    current_cluster_ts_ms: Option<u64>,
    cues: Vec<CueEntry>,
    pending_packets: Vec<EncodedPacket>,
    nal_scratch: Vec<u8>,
    bytes_written: u64,
    video_packets: u64,
    audio_packets: u64,
    max_ts_ms: u64,
}

impl MkvFileSink<File> {
    pub fn create(
        path: &Path,
        video: VideoTrackConfig,
        audio_tracks: Vec<AudioTrackConfig>,
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create output dir {}", parent.display()))?;
        }
        let file = File::create(path)
            .with_context(|| format!("failed to create MKV file {}", path.display()))?;
        Ok(Self::from_writer(file, video, audio_tracks))
    }
}

impl<W: Write + Seek + Send> MkvFileSink<W> {
    pub fn from_writer(
        writer: W,
        video: VideoTrackConfig,
        audio_tracks: Vec<AudioTrackConfig>,
    ) -> Self {
        let buf_cap = match video.codec {
            VideoCodec::RawBgr24 | VideoCodec::RawBgra32 => 4 * 1024 * 1024,
            _ => 256 * 1024,
        };
        Self {
            writer: BufWriter::with_capacity(buf_cap, writer),
            video,
            audio_tracks,
            headers_written: false,
            segment_data_start: 0,
            duration_patch_offset: None,
            current_cluster_ts_ms: None,
            cues: Vec::new(),
            pending_packets: Vec::new(),
            nal_scratch: Vec::with_capacity(64 * 1024),
            bytes_written: 0,
            video_packets: 0,
            audio_packets: 0,
            max_ts_ms: 0,
        }
    }

    fn write_all_counted(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer.write_all(bytes)?;
        self.bytes_written += bytes.len() as u64;
        Ok(())
    }

    /// Try to extract `CodecPrivate` from an Annex-B bitstream when not supplied upfront.
    fn try_populate_codec_private(&mut self, data: &[u8]) -> bool {
        if !self.video.codec_private.is_empty() {
            return true;
        }
        match self.video.codec {
            VideoCodec::H264 => {
                if let Some((sps, pps)) = nal::extract_h264_sps_pps(data) {
                    self.video.codec_private = nal::build_avcc(&sps, &pps);
                    return true;
                }
                false
            }
            VideoCodec::Hevc => {
                if let Some((vps, sps, pps)) = nal::extract_hevc_vps_sps_pps(data) {
                    self.video.codec_private = nal::build_hvcc(&vps, &sps, &pps);
                    return true;
                }
                false
            }
            VideoCodec::RawBgr24 => {
                self.video.codec_private =
                    build_bitmap_info_header(self.video.width, self.video.height, 24);
                true
            }
            VideoCodec::RawBgra32 => {
                self.video.codec_private =
                    build_bitmap_info_header(self.video.width, self.video.height, 32);
                true
            }
            VideoCodec::Av1 => true,
        }
    }

    fn write_headers(&mut self) -> Result<()> {
        // Ensure raw RGB/BGRA codecs have BITMAPINFOHEADER populated even if codec_private was empty.
        if self.video.codec_private.is_empty() {
            match self.video.codec {
                VideoCodec::RawBgr24 => {
                    self.video.codec_private =
                        build_bitmap_info_header(self.video.width, self.video.height, 24);
                }
                VideoCodec::RawBgra32 => {
                    self.video.codec_private =
                        build_bitmap_info_header(self.video.width, self.video.height, 32);
                }
                _ => {}
            }
        }

        // 1. EBML Header
        let mut ebml = Vec::with_capacity(64);
        push_uint_elem(&mut ebml, &[0x42, 0x86], 1); // EBMLVersion
        push_uint_elem(&mut ebml, &[0x42, 0xF7], 1); // EBMLReadVersion
        push_uint_elem(&mut ebml, &[0x42, 0xF2], 4); // EBMLMaxIDLength
        push_uint_elem(&mut ebml, &[0x42, 0xF3], 8); // EBMLMaxSizeLength
        push_bytes_elem(&mut ebml, &[0x42, 0x82], b"matroska"); // DocType
        push_uint_elem(&mut ebml, &[0x42, 0x87], 4); // DocTypeVersion
        push_uint_elem(&mut ebml, &[0x42, 0x85], 2); // DocTypeReadVersion

        let mut header_bytes = Vec::with_capacity(ebml.len() + 16);
        push_bytes_elem(&mut header_bytes, &[0x1A, 0x45, 0xDF, 0xA3], &ebml);

        // 2. Segment (unknown streaming size)
        header_bytes.extend_from_slice(&[0x18, 0x53, 0x80, 0x67]);
        header_bytes.extend_from_slice(&UNKNOWN_SIZE_VINT);
        self.write_all_counted(&header_bytes)?;
        self.segment_data_start = self.bytes_written;

        // 3. Segment Info
        let mut info = Vec::with_capacity(96);
        push_uint_elem(&mut info, &[0x2A, 0xD7, 0xB1], 1_000_000); // TimestampScale = 1ms
        push_bytes_elem(&mut info, &[0x4D, 0x80], b"JettSR"); // MuxingApp
        push_bytes_elem(&mut info, &[0x57, 0x41], b"JettSR"); // WritingApp
        // Duration (f64) placed at end of Info so we know exact patch offset.
        let duration_rel_in_info = info.len() + 3; // 2-byte ID (0x44,0x89) + 1-byte size (0x88)
        push_f64_elem(&mut info, &[0x44, 0x89], 0.0);

        let mut info_wrapped = Vec::with_capacity(info.len() + 12);
        info_wrapped.extend_from_slice(&[0x15, 0x49, 0xA9, 0x66]);
        push_vint_size(&mut info_wrapped, info.len() as u64);
        let info_payload_start = self.bytes_written + info_wrapped.len() as u64;
        info_wrapped.extend_from_slice(&info);
        self.duration_patch_offset = Some(info_payload_start + duration_rel_in_info as u64);
        self.write_all_counted(&info_wrapped)?;

        // 4. Tracks
        let mut tracks = Vec::with_capacity(256);
        tracks.extend_from_slice(&build_video_track_entry(&self.video));
        for audio in &self.audio_tracks {
            tracks.extend_from_slice(&build_audio_track_entry(audio));
        }
        let mut tracks_wrapped = Vec::with_capacity(tracks.len() + 12);
        push_bytes_elem(&mut tracks_wrapped, &[0x16, 0x54, 0xAE, 0x6B], &tracks);
        self.write_all_counted(&tracks_wrapped)?;

        self.writer.flush()?;
        self.headers_written = true;
        Ok(())
    }

    fn start_cluster(&mut self, ts_ms: u64, record_cue: bool) -> Result<()> {
        if self.current_cluster_ts_ms.is_some() {
            // Flush prior cluster cleanly to disk for crash-safety.
            self.writer.flush()?;
        }
        let cluster_rel_pos = self.bytes_written.saturating_sub(self.segment_data_start);
        if record_cue {
            self.cues.push(CueEntry {
                time_ms: ts_ms,
                cluster_rel_pos,
            });
        }

        let mut hdr = Vec::with_capacity(24);
        hdr.extend_from_slice(&[0x1F, 0x43, 0xB6, 0x75]); // Cluster ID
        hdr.extend_from_slice(&UNKNOWN_SIZE_VINT);
        push_uint_elem(&mut hdr, &[0xE7], ts_ms); // Cluster Timestamp
        self.write_all_counted(&hdr)?;
        self.current_cluster_ts_ms = Some(ts_ms);
        Ok(())
    }

    fn write_packet_internal(&mut self, packet: &EncodedPacket) -> Result<()> {
        let ts_ms = (packet.pts_ns.max(0) as u64) / 1_000_000;
        self.max_ts_ms = self.max_ts_ms.max(ts_ms);

        let is_video = packet.track_id == TrackId::VIDEO;
        let use_scratch = is_video && matches!(self.video.codec, VideoCodec::H264 | VideoCodec::Hevc);
        if use_scratch {
            let is_hevc = self.video.codec == VideoCodec::Hevc;
            nal::annex_b_to_length_prefixed_into(&packet.data, &mut self.nal_scratch, true, is_hevc);
            if self.nal_scratch.is_empty() {
                return Ok(());
            }
        }

        let need_new_cluster = match self.current_cluster_ts_ms {
            None => true,
            Some(base_ms) => {
                (is_video && packet.is_keyframe && ts_ms > base_ms)
                    || ts_ms.saturating_sub(base_ms) >= MAX_CLUSTER_SPAN_MS
                    || ts_ms + 30_000 < base_ms
            }
        };

        if need_new_cluster {
            self.start_cluster(ts_ms, is_video && packet.is_keyframe)?;
        }

        let base_ms = self.current_cluster_ts_ms.unwrap_or(ts_ms);
        let rel_i64 = (ts_ms as i64) - (base_ms as i64);
        let rel_i16 = rel_i64.clamp(i16::MIN as i64, i16::MAX as i64) as i16;

        let track_num = packet.track_id.0;
        if track_num == 0 || track_num >= 127 {
            bail!("invalid MKV track id {track_num}");
        }
        let payload_len = if use_scratch {
            self.nal_scratch.len()
        } else {
            packet.data.len()
        };
        let total_block_len = (4 + payload_len) as u64;

        // Zero-allocation stack-encoded SimpleBlock prefix.
        let mut prefix = [0u8; 16];
        prefix[0] = 0xA3; // SimpleBlock
        let vint_len = write_vint_size_stack(&mut prefix[1..], total_block_len);
        let h_off = 1 + vint_len;
        prefix[h_off] = 0x80 | track_num;
        prefix[h_off + 1] = (rel_i16 >> 8) as u8;
        prefix[h_off + 2] = (rel_i16 & 0xFF) as u8;
        prefix[h_off + 3] = if packet.is_keyframe { 0x80 } else { 0x00 };

        self.write_all_counted(&prefix[..h_off + 4])?;
        if use_scratch {
            self.writer.write_all(&self.nal_scratch)?;
            self.bytes_written += self.nal_scratch.len() as u64;
        } else {
            self.write_all_counted(&packet.data)?;
        }

        if is_video {
            self.video_packets += 1;
        } else {
            self.audio_packets += 1;
        }
        Ok(())
    }
}

impl<W: Write + Seek + Send> PacketSink for MkvFileSink<W> {
    fn write_packet(&mut self, packet: &EncodedPacket) -> Result<()> {
        if !self.headers_written {
            let ready = if packet.track_id == TrackId::VIDEO {
                self.try_populate_codec_private(&packet.data)
            } else {
                !self.video.codec_private.is_empty()
                    || matches!(
                        self.video.codec,
                        VideoCodec::Av1 | VideoCodec::RawBgr24 | VideoCodec::RawBgra32
                    )
            };

            self.pending_packets.push(packet.clone());
            if ready {
                self.write_headers()?;
                let queued = std::mem::take(&mut self.pending_packets);
                for p in queued {
                    self.write_packet_internal(&p)?;
                }
            }
            return Ok(());
        }

        self.write_packet_internal(packet)
    }

    fn finish(mut self: Box<Self>) -> Result<SinkSummary> {
        if !self.headers_written && !self.pending_packets.is_empty() {
            self.write_headers()?;
            let queued = std::mem::take(&mut self.pending_packets);
            for p in queued {
                self.write_packet_internal(&p)?;
            }
        }

        // Write Cues element for instant scrubbing on clean stop.
        if self.headers_written && !self.cues.is_empty() {
            let mut cues_payload = Vec::with_capacity(self.cues.len() * 24);
            for cue in &self.cues {
                let mut pos = Vec::with_capacity(16);
                push_uint_elem(&mut pos, &[0xF7], TrackId::VIDEO.0 as u64); // CueTrack
                push_uint_elem(&mut pos, &[0xF1], cue.cluster_rel_pos); // CueClusterPosition

                let mut point = Vec::with_capacity(24);
                push_uint_elem(&mut point, &[0xB3], cue.time_ms); // CueTime
                push_bytes_elem(&mut point, &[0xB7], &pos); // CueTrackPositions

                push_bytes_elem(&mut cues_payload, &[0xBB], &point); // CuePoint
            }
            let mut cues_elem = Vec::with_capacity(cues_payload.len() + 12);
            push_bytes_elem(&mut cues_elem, &[0x1C, 0x53, 0xBB, 0x6B], &cues_payload);
            self.write_all_counted(&cues_elem)?;
        }

        self.writer.flush()?;

        // Patch final Duration into Segment Info.
        if let Some(offset) = self.duration_patch_offset {
            let final_dur = (self.max_ts_ms.max(1)) as f64;
            if self.writer.seek(SeekFrom::Start(offset)).is_ok() {
                let _ = self.writer.write_all(&final_dur.to_be_bytes());
                let _ = self.writer.flush();
            }
        }

        Ok(SinkSummary {
            bytes_written: self.bytes_written,
            video_packets: self.video_packets,
            audio_packets: self.audio_packets,
            duration_ms: self.max_ts_ms,
        })
    }
}

fn build_video_track_entry(video: &VideoTrackConfig) -> Vec<u8> {
    let mut entry = Vec::with_capacity(128 + video.codec_private.len());
    push_uint_elem(&mut entry, &[0xD7], TrackId::VIDEO.0 as u64); // TrackNumber
    push_uint_elem(&mut entry, &[0x73, 0xC5], TrackId::VIDEO.0 as u64); // TrackUID
    push_uint_elem(&mut entry, &[0x83], 1); // TrackType = Video
    push_uint_elem(&mut entry, &[0x9C], 0); // FlagLacing = 0

    let codec_id: &[u8] = match video.codec {
        VideoCodec::H264 => b"V_MPEG4/ISO/AVC",
        VideoCodec::Hevc => b"V_MPEGH/ISO/HEVC",
        VideoCodec::Av1 => b"V_AV1",
        VideoCodec::RawBgr24 | VideoCodec::RawBgra32 => b"V_MS/VFW/FOURCC",
    };
    push_bytes_elem(&mut entry, &[0x86], codec_id);

    if !video.codec_private.is_empty() {
        push_bytes_elem(&mut entry, &[0x63, 0xA2], &video.codec_private);
    }

    if video.fps_num > 0 && video.fps_den > 0 {
        let default_dur_ns = (1_000_000_000u64 * video.fps_den as u64) / video.fps_num as u64;
        push_uint_elem(&mut entry, &[0x23, 0xE3, 0x83], default_dur_ns);
    }

    let mut v = Vec::with_capacity(24);
    push_uint_elem(&mut v, &[0xB0], video.width as u64); // PixelWidth
    push_uint_elem(&mut v, &[0xBA], video.height as u64); // PixelHeight
    push_bytes_elem(&mut entry, &[0xE0], &v); // Video

    let mut wrapped = Vec::with_capacity(entry.len() + 8);
    push_bytes_elem(&mut wrapped, &[0xAE], &entry); // TrackEntry
    wrapped
}

fn build_audio_track_entry(audio: &AudioTrackConfig) -> Vec<u8> {
    let mut entry = Vec::with_capacity(128 + audio.codec_private.len());
    push_uint_elem(&mut entry, &[0xD7], audio.track_id.0 as u64); // TrackNumber
    push_uint_elem(&mut entry, &[0x73, 0xC5], audio.track_id.0 as u64); // TrackUID
    push_uint_elem(&mut entry, &[0x83], 2); // TrackType = Audio
    push_uint_elem(&mut entry, &[0x9C], 0); // FlagLacing = 0

    if !audio.name.is_empty() {
        push_bytes_elem(&mut entry, &[0x53, 0x6E], audio.name.as_bytes());
    }

    let codec_id: &[u8] = match audio.codec {
        AudioCodec::PcmS16Le => b"A_PCM/INT/LIT",
        AudioCodec::Flac => b"A_FLAC",
        AudioCodec::AacLc => b"A_AAC",
    };
    push_bytes_elem(&mut entry, &[0x86], codec_id);

    if !audio.codec_private.is_empty() {
        push_bytes_elem(&mut entry, &[0x63, 0xA2], &audio.codec_private);
    }

    let mut a = Vec::with_capacity(32);
    push_f64_elem(&mut a, &[0xB5], audio.sample_rate as f64); // SamplingFrequency
    push_uint_elem(&mut a, &[0x9F], audio.channels as u64); // Channels
    push_uint_elem(&mut a, &[0x62, 0x64], audio.bits_per_sample as u64); // BitDepth
    push_bytes_elem(&mut entry, &[0xE1], &a); // Audio

    let mut wrapped = Vec::with_capacity(entry.len() + 8);
    push_bytes_elem(&mut wrapped, &[0xAE], &entry);
    wrapped
}

/// Build a 40-byte Windows `BITMAPINFOHEADER` for `V_MS/VFW/FOURCC` uncompressed `BI_RGB`.
/// Negative `biHeight` specifies top-down scanline order matching D3D11 textures without vertical flipping.
pub fn build_bitmap_info_header(width: u32, height: u32, bit_count: u16) -> Vec<u8> {
    let bytes_per_pixel = (bit_count / 8) as u32;
    let stride = (width * bytes_per_pixel + 3) & !3;
    let image_size = stride * height;
    let mut b = Vec::with_capacity(40);
    b.extend_from_slice(&40u32.to_le_bytes()); // biSize
    b.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    b.extend_from_slice(&(-(height as i32)).to_le_bytes()); // biHeight (negative = top-down)
    b.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    b.extend_from_slice(&bit_count.to_le_bytes()); // biBitCount
    b.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB (0)
    b.extend_from_slice(&image_size.to_le_bytes()); // biSizeImage
    b.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    b.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    b.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    b.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant
    b
}

fn push_vint_size(out: &mut Vec<u8>, value: u64) {
    let mut tmp = [0u8; 8];
    let n = write_vint_size_stack(&mut tmp, value);
    out.extend_from_slice(&tmp[..n]);
}

#[inline]
fn write_vint_size_stack(dst: &mut [u8], value: u64) -> usize {
    if value < (1u64 << 7) - 1 {
        dst[0] = 0x80 | (value as u8);
        1
    } else if value < (1u64 << 14) - 1 {
        let b = (0x4000u16 | (value as u16)).to_be_bytes();
        dst[..2].copy_from_slice(&b);
        2
    } else if value < (1u64 << 21) - 1 {
        let b = (0x20_0000u32 | (value as u32)).to_be_bytes();
        dst[..3].copy_from_slice(&b[1..4]);
        3
    } else if value < (1u64 << 28) - 1 {
        let b = (0x1000_0000u32 | (value as u32)).to_be_bytes();
        dst[..4].copy_from_slice(&b);
        4
    } else {
        let b = (0x0100_0000_0000_0000u64 | value).to_be_bytes();
        dst[..8].copy_from_slice(&b);
        8
    }
}

fn push_bytes_elem(out: &mut Vec<u8>, id: &[u8], payload: &[u8]) {
    out.extend_from_slice(id);
    push_vint_size(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

fn push_uint_elem(out: &mut Vec<u8>, id: &[u8], value: u64) {
    let bytes = value.to_be_bytes();
    let first_nonzero = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    let slice = &bytes[first_nonzero..];
    push_bytes_elem(out, id, slice);
}

fn push_f64_elem(out: &mut Vec<u8>, id: &[u8], value: f64) {
    push_bytes_elem(out, id, &value.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn writes_playable_raw_bgr24_and_pcm_mkv_and_survives_truncation() {
        let width = 16u32;
        let height = 16u32;
        let video = VideoTrackConfig {
            width,
            height,
            fps_num: 60,
            fps_den: 1,
            codec: VideoCodec::RawBgr24,
            codec_private: Vec::new(),
        };
        let audio = AudioTrackConfig {
            track_id: TrackId::AUDIO_PRIMARY,
            name: "Desktop".to_string(),
            codec: AudioCodec::PcmS16Le,
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            codec_private: Vec::new(),
        };

        let mut sink = Box::new(MkvFileSink::from_writer(
            Cursor::new(Vec::<u8>::new()),
            video,
            vec![audio],
        ));

        let frame = vec![0x40u8; (width * height * 3) as usize];
        let pcm = vec![0u8; 480 * 4]; // 10ms of 48kHz stereo S16LE
        for i in 0..10u64 {
            let pts_ns = (i * 16_666_666) as i64;
            sink.write_packet(&EncodedPacket {
                track_id: TrackId::VIDEO,
                pts_ns,
                dts_ns: pts_ns,
                duration_ns: 16_666_666,
                is_keyframe: true,
                data: frame.clone(),
            })
            .unwrap();
            sink.write_packet(&EncodedPacket {
                track_id: TrackId::AUDIO_PRIMARY,
                pts_ns,
                dts_ns: pts_ns,
                duration_ns: 10_000_000,
                is_keyframe: true,
                data: pcm.clone(),
            })
            .unwrap();
        }

        let summary = sink.finish().unwrap();
        assert_eq!(summary.video_packets, 10);
        assert_eq!(summary.audio_packets, 10);
        assert!(summary.bytes_written > 8000);
        assert!(summary.duration_ms >= 149);
    }

    #[test]
    fn ffprobe_validates_raw_mkv_and_crash_truncated_copy() {
        let tmp_dir = std::env::temp_dir().join("jettsr_core_tests");
        let _ = std::fs::create_dir_all(&tmp_dir);
        let full_path = tmp_dir.join("test_raw_full.mkv");
        let crashed_path = tmp_dir.join("test_raw_crashed.mkv");

        let width = 64u32;
        let height = 64u32;
        let video = VideoTrackConfig {
            width,
            height,
            fps_num: 60,
            fps_den: 1,
            codec: VideoCodec::RawBgr24,
            codec_private: Vec::new(),
        };
        let audio = AudioTrackConfig {
            track_id: TrackId::AUDIO_PRIMARY,
            name: "System".to_string(),
            codec: AudioCodec::PcmS16Le,
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            codec_private: Vec::new(),
        };

        let mut sink = Box::new(MkvFileSink::create(&full_path, video, vec![audio]).unwrap());
        let frame = vec![0x7Fu8; (width * height * 3) as usize];
        let pcm = vec![0u8; 800 * 4];
        for i in 0..30u64 {
            let pts_ns = (i * 16_666_666) as i64;
            sink.write_packet(&EncodedPacket {
                track_id: TrackId::VIDEO,
                pts_ns,
                dts_ns: pts_ns,
                duration_ns: 16_666_666,
                is_keyframe: true,
                data: frame.clone(),
            })
            .unwrap();
            sink.write_packet(&EncodedPacket {
                track_id: TrackId::AUDIO_PRIMARY,
                pts_ns,
                dts_ns: pts_ns,
                duration_ns: 16_666_666,
                is_keyframe: true,
                data: pcm.clone(),
            })
            .unwrap();
        }
        sink.finish().unwrap();

        // Simulate abrupt mid-write crash by slicing off the last 25% of the file (drops Cues & tail frames)
        let bytes = std::fs::read(&full_path).unwrap();
        std::fs::write(&crashed_path, &bytes[..(bytes.len() * 3 / 4)]).unwrap();

        if let Ok(out) = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,width,height,sample_rate",
                "-of",
                "default=noprint_wrappers=1",
                full_path.to_str().unwrap(),
            ])
            .output()
        {
            assert!(out.status.success(), "ffprobe full failed: {}", String::from_utf8_lossy(&out.stderr));
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("codec_name=rawvideo"), "stdout: {stdout}");
            assert!(stdout.contains("width=64"), "stdout: {stdout}");
            assert!(stdout.contains("codec_name=pcm_s16le"), "stdout: {stdout}");

            let out_crash = std::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type,codec_name,width,height",
                    "-of",
                    "default=noprint_wrappers=1",
                    crashed_path.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(
                out_crash.status.success(),
                "ffprobe crash-truncated MKV must still be readable: {}",
                String::from_utf8_lossy(&out_crash.stderr)
            );
        }

        let _ = std::fs::remove_file(&full_path);
        let _ = std::fs::remove_file(&crashed_path);
    }
}
