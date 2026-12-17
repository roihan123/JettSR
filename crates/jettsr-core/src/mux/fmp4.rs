//! Zero-dependency, crash-safe ISO BMFF Fragmented MP4 (`fMP4`) muxer with exact VFR `tfdt` accounting.
//!
//! Guarantees `tfdt(N+1) == tfdt(N) + sum(trun_durations(N))` so variable-frame-rate WGC captures
//! (1–240+ FPS) never produce non-monotonic DTS warnings across fragment boundaries.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::nal;
use crate::packet::{
    AudioCodec, AudioTrackConfig, EncodedPacket, TrackId, VideoCodec, VideoTrackConfig,
    build_aac_lc_audio_specific_config,
};
use crate::seams::{PacketSink, SinkSummary};

const VIDEO_TIMESCALE: u32 = 90_000;
const FRAGMENT_TARGET_MS: u64 = 1500;

struct QueuedSample {
    dts: u64,
    is_sync: bool,
    data: Vec<u8>,
}

struct TrackState {
    timescale: u32,
    default_duration: u32,
    origin_dts: Option<u64>,
    base_decode_time: u64,
    samples: Vec<QueuedSample>,
}

impl TrackState {
    fn new(timescale: u32, default_duration: u32) -> Self {
        Self {
            timescale,
            default_duration,
            origin_dts: None,
            base_decode_time: 0,
            samples: Vec::new(),
        }
    }

    fn push(&mut self, raw_dts: u64, is_sync: bool, data: Vec<u8>) {
        let origin = *self.origin_dts.get_or_insert(raw_dts);
        let rel = raw_dts.saturating_sub(origin);
        let dts = match self.samples.last() {
            Some(prev) if rel <= prev.dts => prev.dts + 1,
            _ => rel.max(self.base_decode_time),
        };
        self.samples.push(QueuedSample { dts, is_sync, data });
    }

    fn buffered_ms(&self) -> u64 {
        if self.samples.len() < 2 {
            return 0;
        }
        let first = self.samples.first().unwrap().dts;
        let last = self.samples.last().unwrap().dts;
        last.saturating_sub(first) * 1000 / self.timescale.max(1) as u64
    }
}

pub struct Fmp4FileSink<W: Write + Send> {
    writer: BufWriter<W>,
    video: VideoTrackConfig,
    audio: Option<AudioTrackConfig>,
    init_written: bool,
    codec_config_box: Vec<u8>,
    video_track: TrackState,
    audio_track: Option<TrackState>,
    sequence_number: u32,
    pending: Vec<EncodedPacket>,
    bytes_written: u64,
    video_packets: u64,
    audio_packets: u64,
    max_ts_ms: u64,
}

impl Fmp4FileSink<File> {
    pub fn create(
        path: &Path,
        video: VideoTrackConfig,
        audio: Option<AudioTrackConfig>,
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create output dir {}", parent.display()))?;
        }
        let file = File::create(path)
            .with_context(|| format!("failed to create fMP4 file {}", path.display()))?;
        Ok(Self::from_writer(file, video, audio))
    }
}

impl<W: Write + Send> Fmp4FileSink<W> {
    pub fn from_writer(
        writer: W,
        video: VideoTrackConfig,
        audio: Option<AudioTrackConfig>,
    ) -> Self {
        let default_video_dur = (VIDEO_TIMESCALE / video.fps_num.max(30)).max(1);
        let audio_track = audio
            .as_ref()
            .map(|a| TrackState::new(a.sample_rate.max(1), 1024));
        Self {
            writer: BufWriter::with_capacity(256 * 1024, writer),
            video,
            audio,
            init_written: false,
            codec_config_box: Vec::new(),
            video_track: TrackState::new(VIDEO_TIMESCALE, default_video_dur),
            audio_track,
            sequence_number: 1,
            pending: Vec::new(),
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

    fn try_write_init_segment(&mut self, annex_b_hint: &[u8]) -> Result<bool> {
        let src = if !self.video.codec_private.is_empty() {
            self.video.codec_private.as_slice()
        } else {
            annex_b_hint
        };

        let sample_entry = match self.video.codec {
            VideoCodec::H264 => {
                let Some((sps, pps)) = nal::extract_h264_sps_pps(src) else {
                    return Ok(false);
                };
                let avcc = mp4_box(b"avcC", &nal::build_avcc(&sps, &pps));
                build_visual_sample_entry(b"avc1", self.video.width, self.video.height, &avcc)
            }
            VideoCodec::Hevc => {
                let Some((vps, sps, pps)) = nal::extract_hevc_vps_sps_pps(src) else {
                    return Ok(false);
                };
                let hvcc = mp4_box(b"hvcC", &nal::build_hvcc(&vps, &sps, &pps));
                build_visual_sample_entry(b"hvc1", self.video.width, self.video.height, &hvcc)
            }
            VideoCodec::RawBgr24 | VideoCodec::RawBgra32 => {
                bail!("Bit-exact raw RGB requires MKV container (not fMP4)");
            }
            VideoCodec::Av1 => {
                bail!("AV1 fMP4 init box not yet enabled; use MKV for AV1");
            }
        };

        if let Some(ref a) = self.audio {
            if a.codec != AudioCodec::AacLc {
                bail!("fMP4 audio requires AAC-LC (got {:?})", a.codec);
            }
        }

        self.codec_config_box = sample_entry;
        let ftyp = build_ftyp();
        let moov = build_moov(&self.video, &self.codec_config_box, self.audio.as_ref());
        self.write_all_counted(&ftyp)?;
        self.write_all_counted(&moov)?;
        self.writer.flush()?;
        self.init_written = true;
        Ok(true)
    }

    fn flush_fragment(&mut self) -> Result<()> {
        let has_v = !self.video_track.samples.is_empty();
        let has_a = self
            .audio_track
            .as_ref()
            .map(|t| !t.samples.is_empty())
            .unwrap_or(false);
        if !has_v && !has_a {
            return Ok(());
        }

        let (v_samples, v_durs, v_base) = drain_track_for_fragment(&mut self.video_track);
        let (a_samples, a_durs, a_base) = match self.audio_track.as_mut() {
            Some(at) => drain_track_for_fragment(at),
            None => (Vec::new(), Vec::new(), 0),
        };

        let v_bytes: usize = v_samples.iter().map(|s| s.data.len()).sum();
        let a_bytes: usize = a_samples.iter().map(|s| s.data.len()).sum();

        // Compute exact moof length first so trun data_offset points precisely into mdat.
        let probe_moof = build_moof(
            self.sequence_number,
            &v_samples,
            &v_durs,
            v_base,
            0,
            &a_samples,
            &a_durs,
            a_base,
            0,
        );
        let v_offset = (probe_moof.len() + 8) as u32;
        let a_offset = v_offset + v_bytes as u32;
        let moof = build_moof(
            self.sequence_number,
            &v_samples,
            &v_durs,
            v_base,
            v_offset,
            &a_samples,
            &a_durs,
            a_base,
            a_offset,
        );
        self.sequence_number += 1;

        self.write_all_counted(&moof)?;
        let mdat_size = (8 + v_bytes + a_bytes) as u32;
        self.write_all_counted(&mdat_size.to_be_bytes())?;
        self.write_all_counted(b"mdat")?;
        for s in &v_samples {
            self.write_all_counted(&s.data)?;
        }
        for s in &a_samples {
            self.write_all_counted(&s.data)?;
        }
        self.writer.flush()?;
        Ok(())
    }

    fn write_packet_internal(&mut self, packet: &EncodedPacket) -> Result<()> {
        let ts_ms = (packet.pts_ns.max(0) as u64) / 1_000_000;
        self.max_ts_ms = self.max_ts_ms.max(ts_ms);

        if packet.track_id == TrackId::VIDEO {
            let is_hevc = self.video.codec == VideoCodec::Hevc;
            let data = nal::annex_b_to_length_prefixed(&packet.data, true, is_hevc);
            if data.is_empty() {
                return Ok(());
            }

            // Flush prior fragment on keyframe boundary once >=1s buffered so every fragment starts clean.
            if packet.is_keyframe && self.video_track.buffered_ms() >= 1000 {
                self.flush_fragment()?;
            }

            let dts_90k = ((packet.dts_ns.max(0) as u128) * (VIDEO_TIMESCALE as u128)
                / 1_000_000_000u128) as u64;
            self.video_track.push(dts_90k, packet.is_keyframe, data);
            self.video_packets += 1;
        } else if packet.track_id == TrackId::AUDIO_PRIMARY {
            if let Some(ref mut at) = self.audio_track {
                let dts_audio = ((packet.dts_ns.max(0) as u128) * (at.timescale as u128)
                    / 1_000_000_000u128) as u64;
                at.push(dts_audio, true, packet.data.clone());
                self.audio_packets += 1;
            }
        }

        if self.video_track.buffered_ms() >= FRAGMENT_TARGET_MS {
            self.flush_fragment()?;
        }

        Ok(())
    }
}

impl<W: Write + Send> PacketSink for Fmp4FileSink<W> {
    fn write_packet(&mut self, packet: &EncodedPacket) -> Result<()> {
        if !self.init_written {
            let ready = if packet.track_id == TrackId::VIDEO {
                self.try_write_init_segment(&packet.data)?
            } else {
                false
            };
            self.pending.push(packet.clone());
            if ready {
                let queued = std::mem::take(&mut self.pending);
                for p in queued {
                    self.write_packet_internal(&p)?;
                }
            }
            return Ok(());
        }
        self.write_packet_internal(packet)
    }

    fn finish(mut self: Box<Self>) -> Result<SinkSummary> {
        if self.init_written {
            self.flush_fragment()?;
        }
        self.writer.flush()?;
        Ok(SinkSummary {
            bytes_written: self.bytes_written,
            video_packets: self.video_packets,
            audio_packets: self.audio_packets,
            duration_ms: self.max_ts_ms,
        })
    }
}

/// Compute per-sample durations and advance `base_decode_time` by their EXACT sum.
fn drain_track_for_fragment(track: &mut TrackState) -> (Vec<QueuedSample>, Vec<u32>, u64) {
    if track.samples.is_empty() {
        return (Vec::new(), Vec::new(), track.base_decode_time);
    }
    let samples = std::mem::take(&mut track.samples);
    let base = track.base_decode_time;
    let mut durs = Vec::with_capacity(samples.len());
    let mut total_dur: u64 = 0;

    for i in 0..samples.len() {
        let d = if i + 1 < samples.len() {
            samples[i + 1].dts.saturating_sub(samples[i].dts).max(1) as u32
        } else if i > 0 {
            samples[i]
                .dts
                .saturating_sub(samples[i - 1].dts)
                .clamp(1, track.timescale as u64) as u32
        } else {
            track.default_duration.max(1)
        };
        durs.push(d);
        total_dur += d as u64;
    }

    track.base_decode_time = base + total_dur;
    (samples, durs, base)
}

fn mp4_box(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(payload);
    out
}

fn mp4_full_box(tag: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut full = Vec::with_capacity(4 + payload.len());
    full.push(version);
    full.push(((flags >> 16) & 0xFF) as u8);
    full.push(((flags >> 8) & 0xFF) as u8);
    full.push((flags & 0xFF) as u8);
    full.extend_from_slice(payload);
    mp4_box(tag, &full)
}

fn build_ftyp() -> Vec<u8> {
    let mut p = Vec::with_capacity(24);
    p.extend_from_slice(b"iso5");
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(b"iso5");
    p.extend_from_slice(b"iso6");
    p.extend_from_slice(b"mp41");
    mp4_box(b"ftyp", &p)
}

fn build_moov(
    video: &VideoTrackConfig,
    video_sample_entry: &[u8],
    audio: Option<&AudioTrackConfig>,
) -> Vec<u8> {
    let next_track_id: u32 = if audio.is_some() { 3 } else { 2 };
    let mut moov_p = Vec::new();
    moov_p.extend_from_slice(&build_mvhd(VIDEO_TIMESCALE, next_track_id));
    moov_p.extend_from_slice(&build_video_trak(video, video_sample_entry));
    if let Some(a) = audio {
        moov_p.extend_from_slice(&build_audio_trak(a));
    }

    let mut mvex_p = Vec::new();
    mvex_p.extend_from_slice(&build_trex(1));
    if audio.is_some() {
        mvex_p.extend_from_slice(&build_trex(2));
    }
    moov_p.extend_from_slice(&mp4_box(b"mvex", &mvex_p));
    mp4_box(b"moov", &moov_p)
}

fn build_mvhd(timescale: u32, next_track_id: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(96);
    p.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    p.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    p.extend_from_slice(&timescale.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes()); // duration (0 = fragmented)
    p.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    p.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    p.extend_from_slice(&[0u8; 10]); // reserved
    // Identity matrix (9 x u32)
    for m in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        p.extend_from_slice(&m.to_be_bytes());
    }
    p.extend_from_slice(&[0u8; 24]); // pre_defined
    p.extend_from_slice(&next_track_id.to_be_bytes());
    mp4_full_box(b"mvhd", 0, 0, &p)
}

fn build_tkhd(track_id: u32, width: u32, height: u32, is_audio: bool) -> Vec<u8> {
    let mut p = Vec::with_capacity(80);
    p.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    p.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    p.extend_from_slice(&track_id.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes()); // reserved
    p.extend_from_slice(&0u32.to_be_bytes()); // duration
    p.extend_from_slice(&[0u8; 8]); // reserved
    p.extend_from_slice(&0u16.to_be_bytes()); // layer
    p.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    p.extend_from_slice(&(if is_audio { 0x0100u16 } else { 0u16 }).to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for m in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        p.extend_from_slice(&m.to_be_bytes());
    }
    p.extend_from_slice(&(width << 16).to_be_bytes());
    p.extend_from_slice(&(height << 16).to_be_bytes());
    mp4_full_box(b"tkhd", 0, 0x03, &p) // enabled + in_movie
}

fn build_mdhd(timescale: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(20);
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&timescale.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&0x55C4u16.to_be_bytes()); // "und"
    p.extend_from_slice(&0u16.to_be_bytes());
    mp4_full_box(b"mdhd", 0, 0, &p)
}

fn build_hdlr(handler_type: &[u8; 4], name: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(24 + name.len() + 1);
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(handler_type);
    p.extend_from_slice(&[0u8; 12]);
    p.extend_from_slice(name);
    p.push(0);
    mp4_full_box(b"hdlr", 0, 0, &p)
}

fn build_dinf() -> Vec<u8> {
    let url = mp4_full_box(b"url ", 0, 1, &[]);
    let mut dref_p = Vec::with_capacity(4 + url.len());
    dref_p.extend_from_slice(&1u32.to_be_bytes());
    dref_p.extend_from_slice(&url);
    mp4_box(b"dinf", &mp4_full_box(b"dref", 0, 0, &dref_p))
}

fn build_empty_stbl(sample_entry: &[u8]) -> Vec<u8> {
    let mut stsd_p = Vec::with_capacity(4 + sample_entry.len());
    stsd_p.extend_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(sample_entry);
    let stsd = mp4_full_box(b"stsd", 0, 0, &stsd_p);
    let stts = mp4_full_box(b"stts", 0, 0, &0u32.to_be_bytes());
    let stsc = mp4_full_box(b"stsc", 0, 0, &0u32.to_be_bytes());
    let stsz = mp4_full_box(b"stsz", 0, 0, &[0u8; 8]);
    let stco = mp4_full_box(b"stco", 0, 0, &0u32.to_be_bytes());

    let mut stbl_p = Vec::new();
    stbl_p.extend_from_slice(&stsd);
    stbl_p.extend_from_slice(&stts);
    stbl_p.extend_from_slice(&stsc);
    stbl_p.extend_from_slice(&stsz);
    stbl_p.extend_from_slice(&stco);
    mp4_box(b"stbl", &stbl_p)
}

fn build_visual_sample_entry(
    fourcc: &[u8; 4],
    width: u32,
    height: u32,
    config_box: &[u8],
) -> Vec<u8> {
    let mut p = Vec::with_capacity(78 + config_box.len());
    p.extend_from_slice(&[0u8; 6]); // reserved
    p.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    p.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    p.extend_from_slice(&(width as u16).to_be_bytes());
    p.extend_from_slice(&(height as u16).to_be_bytes());
    p.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
    p.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    p.extend_from_slice(&[0u8; 32]); // compressorname
    p.extend_from_slice(&0x0018u16.to_be_bytes()); // depth 24
    p.extend_from_slice(&0xFFFFu16.to_be_bytes());
    p.extend_from_slice(config_box);
    mp4_box(fourcc, &p)
}

fn build_mp4a_sample_entry(audio: &AudioTrackConfig) -> Vec<u8> {
    let asc = if audio.codec_private.is_empty() {
        build_aac_lc_audio_specific_config(audio.sample_rate, audio.channels)
    } else {
        audio.codec_private.clone()
    };

    // Build ESDS descriptor (MPEG-4 Elementary Stream Descriptor for AAC-LC)
    let mut dsi = vec![0x05, asc.len() as u8];
    dsi.extend_from_slice(&asc);

    let mut dcd_body = Vec::with_capacity(13 + dsi.len());
    dcd_body.push(0x40); // Audio ISO/IEC 14496-3
    dcd_body.push(0x15); // streamType=5 (audio), upstream=0, reserved=1
    dcd_body.extend_from_slice(&[0x00, 0x18, 0x00]); // bufferSizeDB
    dcd_body.extend_from_slice(&192_000u32.to_be_bytes()); // maxBitrate
    dcd_body.extend_from_slice(&192_000u32.to_be_bytes()); // avgBitrate
    dcd_body.extend_from_slice(&dsi);

    let mut dcd = vec![0x04, dcd_body.len() as u8];
    dcd.extend_from_slice(&dcd_body);

    let sl = [0x06u8, 0x01, 0x02];
    let mut esd_body = Vec::with_capacity(3 + dcd.len() + sl.len());
    esd_body.extend_from_slice(&2u16.to_be_bytes()); // ES_ID
    esd_body.push(0x00); // flags
    esd_body.extend_from_slice(&dcd);
    esd_body.extend_from_slice(&sl);

    let mut esd = vec![0x03, esd_body.len() as u8];
    esd.extend_from_slice(&esd_body);
    let esds = mp4_full_box(b"esds", 0, 0, &esd);

    let mut p = Vec::with_capacity(28 + esds.len());
    p.extend_from_slice(&[0u8; 6]);
    p.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    p.extend_from_slice(&[0u8; 8]); // reserved
    p.extend_from_slice(&audio.channels.to_be_bytes());
    p.extend_from_slice(&16u16.to_be_bytes()); // sampleSize
    p.extend_from_slice(&0u32.to_be_bytes()); // pre_defined + reserved
    p.extend_from_slice(&(audio.sample_rate << 16).to_be_bytes());
    p.extend_from_slice(&esds);
    mp4_box(b"mp4a", &p)
}

fn build_video_trak(video: &VideoTrackConfig, sample_entry: &[u8]) -> Vec<u8> {
    let vmhd = mp4_full_box(b"vmhd", 0, 1, &[0u8; 8]);
    let mut minf_p = Vec::new();
    minf_p.extend_from_slice(&vmhd);
    minf_p.extend_from_slice(&build_dinf());
    minf_p.extend_from_slice(&build_empty_stbl(sample_entry));

    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&build_mdhd(VIDEO_TIMESCALE));
    mdia_p.extend_from_slice(&build_hdlr(b"vide", b"VideoHandler"));
    mdia_p.extend_from_slice(&mp4_box(b"minf", &minf_p));

    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&build_tkhd(1, video.width, video.height, false));
    trak_p.extend_from_slice(&mp4_box(b"mdia", &mdia_p));
    mp4_box(b"trak", &trak_p)
}

fn build_audio_trak(audio: &AudioTrackConfig) -> Vec<u8> {
    let smhd = mp4_full_box(b"smhd", 0, 0, &[0u8; 4]);
    let mp4a = build_mp4a_sample_entry(audio);
    let mut minf_p = Vec::new();
    minf_p.extend_from_slice(&smhd);
    minf_p.extend_from_slice(&build_dinf());
    minf_p.extend_from_slice(&build_empty_stbl(&mp4a));

    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&build_mdhd(audio.sample_rate));
    mdia_p.extend_from_slice(&build_hdlr(b"soun", b"SoundHandler"));
    mdia_p.extend_from_slice(&mp4_box(b"minf", &minf_p));

    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&build_tkhd(2, 0, 0, true));
    trak_p.extend_from_slice(&mp4_box(b"mdia", &mdia_p));
    mp4_box(b"trak", &trak_p)
}

fn build_trex(track_id: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(20);
    p.extend_from_slice(&track_id.to_be_bytes());
    p.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    p.extend_from_slice(&0u32.to_be_bytes()); // default_sample_duration
    p.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
    p.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
    mp4_full_box(b"trex", 0, 0, &p)
}

#[allow(clippy::too_many_arguments)]
fn build_moof(
    seq: u32,
    v_samples: &[QueuedSample],
    v_durs: &[u32],
    v_base: u64,
    v_offset: u32,
    a_samples: &[QueuedSample],
    a_durs: &[u32],
    a_base: u64,
    a_offset: u32,
) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&mp4_full_box(b"mfhd", 0, 0, &seq.to_be_bytes()));
    if !v_samples.is_empty() {
        p.extend_from_slice(&build_traf(1, v_base, v_offset, v_samples, v_durs));
    }
    if !a_samples.is_empty() {
        p.extend_from_slice(&build_traf(2, a_base, a_offset, a_samples, a_durs));
    }
    mp4_box(b"moof", &p)
}

fn build_traf(
    track_id: u32,
    base_decode_time: u64,
    data_offset: u32,
    samples: &[QueuedSample],
    durations: &[u32],
) -> Vec<u8> {
    let tfhd = mp4_full_box(b"tfhd", 0, 0x020000, &track_id.to_be_bytes()); // default-base-is-moof
    let tfdt = mp4_full_box(b"tfdt", 1, 0, &base_decode_time.to_be_bytes());

    // trun flags: data-offset (0x01) + duration (0x100) + size (0x200) + flags (0x400)
    let mut trun_p = Vec::with_capacity(8 + samples.len() * 12);
    trun_p.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    trun_p.extend_from_slice(&data_offset.to_be_bytes());
    for (s, &dur) in samples.iter().zip(durations.iter()) {
        trun_p.extend_from_slice(&dur.to_be_bytes());
        trun_p.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
        let sample_flags: u32 = if s.is_sync { 0x0200_0000 } else { 0x0101_0000 };
        trun_p.extend_from_slice(&sample_flags.to_be_bytes());
    }
    let trun = mp4_full_box(b"trun", 0, 0x000701, &trun_p);

    let mut p = Vec::with_capacity(tfhd.len() + tfdt.len() + trun.len());
    p.extend_from_slice(&tfhd);
    p.extend_from_slice(&tfdt);
    p.extend_from_slice(&trun);
    mp4_box(b"traf", &p)
}
