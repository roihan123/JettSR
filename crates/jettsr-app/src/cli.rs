//! Shared recording request model, JSON output types, and CLI flag parsing
//! used by CLI subcommands, local IPC, and the MCP server.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use jettsr_core::config::{
    AudioCaptureMode, CaptureTargetConfig, ContainerFormat, EncoderPreference,
    PreferredAudioCodec, PreferredVideoCodec, QualityTier, RecordingConfig,
};
use jettsr_core::stats::StatsSnapshot;
use jettsr_win::RecordingResult;
use jettsr_win::enumerate::{
    HardwareProbeReport, MonitorInfo, WindowInfo, active_foreground_window, enumerate_monitors,
    enumerate_windows, probe_hardware,
};
use jettsr_win::runtime::query_working_set_mb;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordRequest {
    /// Shorthand target: `"primary"`, `"active_window"`, `"monitor:0"`, or `"window:Chrome"`.
    pub target: Option<String>,
    pub monitor_index: Option<usize>,
    pub window_title: Option<String>,
    pub active_window: Option<bool>,
    /// Target FPS (`0` = uncapped native rate).
    pub fps: Option<u32>,
    /// `"visual"` / `"visually_lossless"`, `"qp0"`, or `"raw"` / `"raw_rgb"`.
    pub tier: Option<String>,
    /// Constant QP value (`10..=35`) for visually lossless hardware encode.
    pub qp: Option<u8>,
    /// `"auto"`, `"hevc"`, `"h264"`, or `"av1"`.
    pub codec: Option<String>,
    /// `"auto"`, `"amf"`, `"nvenc"`, `"mf"`, or `"raw"`.
    pub backend: Option<String>,
    /// `"mkv"` or `"mp4"`.
    pub container: Option<String>,
    /// `"system"`, `"app"`, or `"none"`.
    pub audio: Option<String>,
    /// `"auto"`, `"flac"`, `"pcm"`, or `"aac"`.
    pub audio_codec: Option<String>,
    pub mic: Option<bool>,
    pub cursor: Option<bool>,
    pub border: Option<bool>,
    pub out: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorJson {
    pub index: usize,
    pub device_name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub is_primary: bool,
}

impl From<&MonitorInfo> for MonitorJson {
    fn from(m: &MonitorInfo) -> Self {
        Self {
            index: m.index,
            device_name: m.device_name.clone(),
            width: m.width,
            height: m.height,
            refresh_hz: m.refresh_hz,
            is_primary: m.is_primary,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowJson {
    pub pid: u32,
    pub process_name: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
}

impl From<&WindowInfo> for WindowJson {
    fn from(w: &WindowInfo) -> Self {
        Self {
            pid: w.pid,
            process_name: w.process_name.clone(),
            title: w.title.clone(),
            width: w.width,
            height: w.height,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourcesJson {
    pub monitors: Vec<MonitorJson>,
    pub windows: Vec<WindowJson>,
    pub foreground_window: Option<WindowJson>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareProbeJson {
    pub version: String,
    pub ram_mb: f64,
    pub gpus: Vec<String>,
    pub amf_available: bool,
    pub amf_version: Option<String>,
    pub nvenc_dll_present: bool,
    pub mf_hw_h264: bool,
    pub mf_hw_hevc: bool,
    pub mf_hw_av1: bool,
    pub monitors: Vec<MonitorJson>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartInfoJson {
    pub recording: bool,
    pub output_path: String,
    pub fps_cap: u32,
    pub container: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusJson {
    pub recording: bool,
    pub elapsed_secs: f64,
    pub active_backend: String,
    pub avg_fps: f64,
    pub avg_encode_ms: f64,
    pub write_mb_s: f64,
    pub frames_captured: u64,
    pub frames_encoded: u64,
    pub frames_dropped: u64,
    pub audio_packets: u64,
    pub gpu_starved: bool,
    pub ram_mb: f64,
    pub output_path: Option<String>,
    pub last_saved_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StopSummaryJson {
    pub output_path: String,
    pub backend: String,
    pub gpu_priority_boosted: bool,
    pub video_packets: u64,
    pub audio_packets: u64,
    pub dropped_frames: u64,
    pub avg_fps: f64,
    pub avg_encode_ms: f64,
    pub duration_secs: f64,
    pub file_size_bytes: u64,
    pub file_size_mb: f64,
    pub ram_mb: f64,
}

pub fn collect_sources() -> Result<SourcesJson> {
    let monitors: Vec<MonitorJson> = enumerate_monitors()?
        .iter()
        .map(MonitorJson::from)
        .collect();
    let windows: Vec<WindowJson> = enumerate_windows().iter().map(WindowJson::from).collect();
    let foreground_window = active_foreground_window().as_ref().map(WindowJson::from);
    Ok(SourcesJson {
        monitors,
        windows,
        foreground_window,
    })
}

pub fn collect_hardware_probe() -> Result<HardwareProbeJson> {
    let report: HardwareProbeReport = probe_hardware()?;
    Ok(HardwareProbeJson {
        version: jettsr_core::version().to_string(),
        ram_mb: round1(query_working_set_mb()),
        gpus: report.gpus,
        amf_available: report.amf_available,
        amf_version: report.amf_version,
        nvenc_dll_present: report.nvenc_dll_present,
        mf_hw_h264: report.mf_hw_h264,
        mf_hw_hevc: report.mf_hw_hevc,
        mf_hw_av1: report.mf_hw_av1,
        monitors: report.monitors.iter().map(MonitorJson::from).collect(),
    })
}

pub fn build_status_json(
    is_recording: bool,
    snap: &StatsSnapshot,
    active_output: Option<&Path>,
    last_saved: Option<&Path>,
) -> StatusJson {
    StatusJson {
        recording: is_recording,
        elapsed_secs: if is_recording {
            round2(snap.elapsed_secs)
        } else {
            0.0
        },
        active_backend: snap.active_backend.clone(),
        avg_fps: if is_recording {
            round1(snap.avg_fps)
        } else {
            0.0
        },
        avg_encode_ms: if is_recording {
            round2(snap.avg_encode_ms)
        } else {
            0.0
        },
        write_mb_s: if is_recording {
            round2(snap.avg_mb_s)
        } else {
            0.0
        },
        frames_captured: snap.frames_captured,
        frames_encoded: snap.frames_encoded,
        frames_dropped: snap.frames_dropped,
        audio_packets: snap.audio_packets,
        gpu_starved: snap.gpu_starved,
        ram_mb: round1(query_working_set_mb()),
        output_path: active_output.map(|p| p.display().to_string()),
        last_saved_path: last_saved.map(|p| p.display().to_string()),
    }
}

pub fn build_stop_summary(res: &RecordingResult, snap: &StatsSnapshot) -> StopSummaryJson {
    let duration_secs = res.summary.duration_ms as f64 / 1000.0;
    let avg_fps = if duration_secs > 0.01 {
        res.summary.video_packets as f64 / duration_secs
    } else {
        snap.avg_fps
    };
    StopSummaryJson {
        output_path: res.output_path.display().to_string(),
        backend: res.backend_name.clone(),
        gpu_priority_boosted: res.gpu_priority_boosted,
        video_packets: res.summary.video_packets,
        audio_packets: res.summary.audio_packets,
        dropped_frames: snap.frames_dropped,
        avg_fps: round1(avg_fps),
        avg_encode_ms: round2(snap.avg_encode_ms),
        duration_secs: round2(duration_secs),
        file_size_bytes: res.summary.bytes_written,
        file_size_mb: round2(res.summary.bytes_written as f64 / (1024.0 * 1024.0)),
        ram_mb: round1(query_working_set_mb()),
    }
}

/// Apply `RecordRequest` overrides onto a base `RecordingConfig`.
/// Returns `(resolved_config, explicit_out_path, active_window_override)`.
pub fn apply_record_request(
    base: &RecordingConfig,
    req: &RecordRequest,
) -> Result<(RecordingConfig, Option<PathBuf>, Option<(isize, u32)>)> {
    let mut cfg = base.clone();
    let mut window_override: Option<(isize, u32)> = None;

    if let Some(ref target) = req.target {
        let trimmed = target.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower == "primary" || lower == "monitor" {
            cfg.target = CaptureTargetConfig::PrimaryMonitor;
        } else if lower == "active_window" || lower == "active" || lower == "foreground" {
            let fg = active_foreground_window().ok_or_else(|| {
                anyhow::anyhow!("no foreground application window detected; specify monitor or window_title")
            })?;
            window_override = Some((fg.hwnd, fg.pid));
        } else if let Some(rest) = lower.strip_prefix("monitor:") {
            let idx: usize = rest
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid monitor index in target '{trimmed}'"))?;
            cfg.target = CaptureTargetConfig::MonitorIndex(idx);
        } else if let Some(rest) = trimmed
            .strip_prefix("window:")
            .or_else(|| trimmed.strip_prefix("WINDOW:"))
        {
            cfg.target = CaptureTargetConfig::WindowTitle(rest.trim().to_string());
        } else {
            cfg.target = CaptureTargetConfig::WindowTitle(trimmed.to_string());
        }
    }

    if let Some(idx) = req.monitor_index {
        cfg.target = CaptureTargetConfig::MonitorIndex(idx);
        window_override = None;
    }
    if let Some(ref title) = req.window_title {
        if !title.trim().is_empty() {
            cfg.target = CaptureTargetConfig::WindowTitle(title.trim().to_string());
            window_override = None;
        }
    }
    if req.active_window == Some(true) {
        let fg = active_foreground_window().ok_or_else(|| {
            anyhow::anyhow!("no foreground application window detected")
        })?;
        window_override = Some((fg.hwnd, fg.pid));
    }

    if let Some(fps) = req.fps {
        cfg.fps_cap = fps;
    }
    if let Some(qp) = req.qp {
        cfg.cqp = qp.clamp(10, 35);
    }
    if let Some(ref tier) = req.tier {
        cfg.quality_tier = match tier.to_ascii_lowercase().as_str() {
            "visual" | "visually_lossless" | "cqp" => QualityTier::VisuallyLossless,
            "qp0" | "hardware_qp0" | "lossless" => QualityTier::HardwareQp0,
            "raw" | "raw_rgb" | "bit_exact" | "bit_exact_rgb" => QualityTier::BitExactRgb,
            other => bail!("unknown quality tier '{other}' (expected visual, qp0, or raw)"),
        };
    }
    if let Some(ref codec) = req.codec {
        cfg.video_codec = match codec.to_ascii_lowercase().as_str() {
            "auto" => PreferredVideoCodec::Auto,
            "hevc" | "h265" => PreferredVideoCodec::Hevc,
            "h264" | "avc" => PreferredVideoCodec::H264,
            "av1" => PreferredVideoCodec::Av1,
            other => bail!("unknown video codec '{other}' (expected auto, hevc, h264, or av1)"),
        };
    }
    if let Some(ref backend) = req.backend {
        cfg.encoder_preference = match backend.to_ascii_lowercase().as_str() {
            "auto" => EncoderPreference::Auto,
            "amf" | "amd" => EncoderPreference::AmdAmf,
            "nvenc" | "nvidia" => EncoderPreference::NvidiaNvenc,
            "mf" | "media_foundation" => EncoderPreference::MediaFoundation,
            "raw" | "rgb" => EncoderPreference::RawRgb,
            other => bail!("unknown encoder backend '{other}' (expected auto, amf, nvenc, mf, or raw)"),
        };
    }
    if let Some(ref container) = req.container {
        cfg.container = match container.to_ascii_lowercase().as_str() {
            "mkv" | "matroska" => ContainerFormat::Mkv,
            "mp4" | "fmp4" => ContainerFormat::Fmp4,
            other => bail!("unknown container '{other}' (expected mkv or mp4)"),
        };
    }
    if let Some(ref audio) = req.audio {
        cfg.audio_mode = match audio.to_ascii_lowercase().as_str() {
            "system" | "all" | "desktop" => AudioCaptureMode::SystemLoopback,
            "app" | "target" | "window" => AudioCaptureMode::TargetAppLoopback,
            "none" | "off" => AudioCaptureMode::None,
            other => bail!("unknown audio mode '{other}' (expected system, app, or none)"),
        };
    }
    if let Some(ref ac) = req.audio_codec {
        cfg.audio_codec = match ac.to_ascii_lowercase().as_str() {
            "auto" => PreferredAudioCodec::Auto,
            "flac" => PreferredAudioCodec::Flac,
            "pcm" => PreferredAudioCodec::Pcm,
            "aac" => PreferredAudioCodec::Aac,
            other => bail!("unknown audio codec '{other}' (expected auto, flac, pcm, or aac)"),
        };
    }
    if let Some(mic) = req.mic {
        cfg.capture_mic = mic;
    }
    if let Some(cursor) = req.cursor {
        cfg.capture_cursor = cursor;
    }
    if let Some(border) = req.border {
        cfg.capture_border = border;
    }

    let out_path = req
        .out
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    Ok((cfg, out_path, window_override))
}

/// Parse CLI flags shared by `start`, `record`, and `--bench`.
/// Returns `(request, duration_secs, json_output)`.
pub fn parse_record_cli_flags(args: &[String]) -> Result<(RecordRequest, Option<u64>, bool)> {
    let mut req = RecordRequest::default();
    let mut duration_secs: Option<u64> = None;
    let mut json_output = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json_output = true,
            "--seconds" | "--duration" | "-t" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("missing value after --seconds"))?;
                duration_secs = Some(v.parse()?);
            }
            "--target" => {
                i += 1;
                req.target = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("missing value after --target"))?
                        .clone(),
                );
            }
            "--monitor" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("missing value after --monitor"))?;
                req.monitor_index = Some(v.parse()?);
            }
            "--window" => {
                i += 1;
                req.window_title = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("missing value after --window"))?
                        .clone(),
                );
            }
            "--active-window" => req.active_window = Some(true),
            "--fps" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("missing value after --fps"))?;
                req.fps = Some(v.parse()?);
            }
            "--qp" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("missing value after --qp"))?;
                req.qp = Some(v.parse()?);
            }
            "--tier" | "--quality" => {
                i += 1;
                req.tier = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("missing value after --tier"))?
                        .clone(),
                );
            }
            "--codec" => {
                i += 1;
                req.codec = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("missing value after --codec"))?
                        .clone(),
                );
            }
            "--backend" => {
                i += 1;
                req.backend = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("missing value after --backend"))?
                        .clone(),
                );
            }
            "--container" | "--format" => {
                i += 1;
                req.container = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("missing value after --container"))?
                        .clone(),
                );
            }
            "--audio" => {
                i += 1;
                req.audio = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("missing value after --audio"))?
                        .clone(),
                );
            }
            "--audio-codec" => {
                i += 1;
                req.audio_codec = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("missing value after --audio-codec"))?
                        .clone(),
                );
            }
            "--mic" => req.mic = Some(true),
            "--no-mic" => req.mic = Some(false),
            "--cursor" => req.cursor = Some(true),
            "--no-cursor" => req.cursor = Some(false),
            "--border" => req.border = Some(true),
            "--out" | "-o" => {
                i += 1;
                req.out = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow::anyhow!("missing value after --out"))?
                        .clone(),
                );
            }
            other => bail!("unknown flag: {other}"),
        }
        i += 1;
    }

    Ok((req, duration_secs, json_output))
}

/// Ready-to-paste MCP client configuration JSON pointing to this executable.
pub fn mcp_config_json() -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "jettsr.exe".to_string());
    let escaped = serde_json::to_string(&exe).unwrap_or_else(|_| "\"jettsr.exe\"".to_string());
    format!(
        "{{\n  \"mcpServers\": {{\n    \"jettsr\": {{\n      \"command\": {escaped},\n      \"args\": [\"--mcp\"]\n    }}\n  }}\n}}"
    )
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}
