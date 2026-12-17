use anyhow::Result;

use crate::packet::{AudioTrackConfig, EncodedPacket};

#[derive(Debug, Clone)]
pub struct SinkSummary {
    pub bytes_written: u64,
    pub video_packets: u64,
    pub audio_packets: u64,
    pub duration_ms: u64,
}

/// Output seam for encoded media packets.
///
/// Phase 1 adapters: `MkvFileSink`, `Fmp4FileSink`.
/// Phase 2/3 adapters: `ReplayRingBufferSink`, `RtmpStreamSink`, `SrtStreamSink`, `TeeSink`.
pub trait PacketSink: Send {
    fn write_packet(&mut self, packet: &EncodedPacket) -> Result<()>;
    fn finish(self: Box<Self>) -> Result<SinkSummary>;
}

/// Audio encoder seam converting interleaved 16-bit PCM into `EncodedPacket`s.
///
/// Phase 1 adapters: `PcmAudioEncoder`, `FlacAudioEncoder`, `MfAacAudioEncoder`.
pub trait AudioEncoder: Send {
    fn track_config(&self) -> AudioTrackConfig;
    fn encode_pcm_i16(&mut self, interleaved: &[i16], pts_ns: i64) -> Result<Vec<EncodedPacket>>;
    fn flush(&mut self) -> Result<Vec<EncodedPacket>>;
}
