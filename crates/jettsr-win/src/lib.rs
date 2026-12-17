//! JettSR Windows native recording engine.
//!
//! Architecture highlights:
//! - Anti-EcoQoS + MMCSS scheduling + D3D11 GPU priority boost + high-res waitable timer
//! - Precision Stable CFR mode (`fps_cap > 0`) reusing last VRAM NV12 texture on static ticks
//!   (100.0% exact target FPS & zero VFR judder) + Uncapped 100% Native Game-FPS mode (`fps_cap == 0`)
//! - Zero-copy WGC -> Cached `ID3D11VideoProcessor` (`BGRA -> NV12`) -> Direct AMF / NVENC / MF HW / Raw BGR24
//! - Continuous sample-clock QPC-locked WASAPI system loopback, per-app process loopback, and mic
//! - Zero-allocation streaming `MkvFileSink` / exact-`tfdt` `Fmp4FileSink`

pub mod audio;
pub mod capture;
pub mod encode;
pub mod enumerate;
pub mod gpu;
pub mod runtime;

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use jettsr_core::clock::MasterClock;
use jettsr_core::config::{
    AudioCaptureMode, CaptureTargetConfig, ContainerFormat, RecordingConfig,
};
use jettsr_core::mux::fmp4::Fmp4FileSink;
use jettsr_core::mux::mkv::MkvFileSink;
use jettsr_core::packet::{
    AudioTrackConfig, EncodedPacket, TrackId, VideoCodec, VideoTrackConfig,
};
use jettsr_core::seams::{PacketSink, SinkSummary};
use jettsr_core::stats::AtomicStats;
use tracing::{error, info, warn};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::audio::wasapi::{WasapiCaptureHandle, WasapiSourceKind};
use crate::capture::wgc::{
    CapturedFrame, WgcCaptureConfig, WgcCaptureSession, WgcFrameDelivery, WgcTarget,
};
use crate::encode::{EncoderInputFormat, VideoEncoder, create_video_encoder};
use crate::enumerate::{active_foreground_window, enumerate_monitors, enumerate_windows};
use crate::gpu::device::GpuContext;
use crate::gpu::processor::Nv12VideoProcessor;
use crate::runtime::{
    ComGuard, HighResTimerGuard, HighResWaitTimer, MfGuard, MmcssGuard, disable_power_throttling,
    qpc_now_100ns, query_working_set_mb,
};

#[derive(Debug, Clone)]
pub struct RecordingResult {
    pub output_path: PathBuf,
    pub backend_name: String,
    pub gpu_priority_boosted: bool,
    pub summary: SinkSummary,
}

/// Active handle to a running background recording session.
pub struct ActiveRecording {
    stop_flag: Arc<AtomicBool>,
    output_path: PathBuf,
    worker: Option<JoinHandle<Result<RecordingResult>>>,
}

impl ActiveRecording {
    pub fn output_path(&self) -> &PathBuf {
        &self.output_path
    }

    pub fn is_running(&self) -> bool {
        !self.stop_flag.load(Ordering::Acquire)
    }

    pub fn stop(mut self) -> Result<RecordingResult> {
        self.stop_flag.store(true, Ordering::Release);
        match self.worker.take() {
            Some(handle) => handle
                .join()
                .map_err(|_| anyhow!("recording worker thread panicked"))?,
            None => anyhow::bail!("recording already stopped"),
        }
    }
}

pub fn start_recording(
    config: RecordingConfig,
    explicit_output_path: Option<PathBuf>,
    explicit_window_override: Option<(isize, u32)>,
    stats: Arc<AtomicStats>,
) -> Result<ActiveRecording> {
    let _ = disable_power_throttling();

    let (wgc_target, target_pid) = resolve_capture_target(&config, explicit_window_override)?;
    let container = config.effective_container();
    let output_path = explicit_output_path.unwrap_or_else(|| {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        config
            .output_dir
            .join(format!("JettSR_{ts}.{}", container.extension()))
    });

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop_flag);
    let out_for_worker = output_path.clone();
    let (startup_tx, startup_rx) = crossbeam_channel::bounded::<Result<()>>(1);

    let worker = thread::Builder::new()
        .name("jettsr-video-encode".to_string())
        .spawn(move || -> Result<RecordingResult> {
            let _com = ComGuard::init_mta();
            let _mf = MfGuard::startup()?;
            let _mmcss = MmcssGuard::enter("Capture");
            let _hi_res = HighResTimerGuard::enter();

            let use_cfr = config.fps_cap > 0;

            let setup = (|| -> Result<_> {
                let gpu = GpuContext::new()?;
                let wgc_cfg = WgcCaptureConfig {
                    target: wgc_target,
                    use_mailbox: use_cfr,
                    capture_cursor: config.capture_cursor,
                    capture_border: config.capture_border,
                };
                let wgc = WgcCaptureSession::start(&gpu.device, &wgc_cfg, Arc::clone(&stats))?;
                let (raw_w, raw_h) = wgc.initial_size;
                let enc_w = (raw_w & !1).max(2);
                let enc_h = (raw_h & !1).max(2);
                let target_fps = if config.fps_cap == 0 {
                    120
                } else {
                    config.fps_cap
                };

                let encoder = create_video_encoder(&gpu, enc_w, enc_h, target_fps, &config)?;
                let video_proc = if encoder.input_format() == EncoderInputFormat::Nv12Texture {
                    Some(Nv12VideoProcessor::new(
                        &gpu.device,
                        &gpu.context,
                        enc_w,
                        enc_h,
                        target_fps,
                    )?)
                } else {
                    None
                };

                let backend_name = encoder.backend_name();
                let video_cfg = encoder.track_config();
                let audio_codec = config.effective_audio_codec();

                let primary_audio_kind = match config.audio_mode {
                    AudioCaptureMode::SystemLoopback => Some(WasapiSourceKind::SystemLoopback),
                    AudioCaptureMode::TargetAppLoopback => match target_pid {
                        Some(pid) => Some(WasapiSourceKind::ProcessLoopback(pid)),
                        None => {
                            warn!("TargetAppLoopback requested for monitor; falling back to SystemLoopback");
                            Some(WasapiSourceKind::SystemLoopback)
                        }
                    },
                    AudioCaptureMode::None => None,
                };

                // Anchor shared QPC master clock right before starting audio & CFR tick 0.
                let start_qpc_100ns = qpc_now_100ns();
                let clock = Arc::new(MasterClock::with_origin_100ns(start_qpc_100ns));

                let (pkt_tx, pkt_rx): (Sender<EncodedPacket>, Receiver<EncodedPacket>) =
                    crossbeam_channel::bounded(512);

                // Start WASAPI audio threads ONCE and harvest their exact AudioTrackConfig (zero throwaway encoders!).
                let mut audio_handles: Vec<WasapiCaptureHandle> = Vec::new();
                let mut audio_tracks: Vec<AudioTrackConfig> = Vec::new();

                if let Some(kind) = primary_audio_kind {
                    match WasapiCaptureHandle::start(
                        kind,
                        TrackId::AUDIO_PRIMARY,
                        "Desktop Audio".to_string(),
                        audio_codec,
                        Arc::clone(&clock),
                        pkt_tx.clone(),
                        Arc::clone(&stats),
                    ) {
                        Ok(h) => {
                            audio_tracks.push(h.track_config.clone());
                            audio_handles.push(h);
                        }
                        Err(e) => {
                            warn!("Primary audio unavailable (continuing video-only): {e:#}");
                            stats.set_warning(format!("Audio unavailable: {e}"));
                        }
                    }
                }
                if config.capture_mic && container == ContainerFormat::Mkv {
                    match WasapiCaptureHandle::start(
                        WasapiSourceKind::Microphone,
                        TrackId::AUDIO_MIC,
                        "Microphone".to_string(),
                        audio_codec,
                        Arc::clone(&clock),
                        pkt_tx.clone(),
                        Arc::clone(&stats),
                    ) {
                        Ok(h) => {
                            audio_tracks.push(h.track_config.clone());
                            audio_handles.push(h);
                        }
                        Err(e) => warn!("Microphone capture failed: {e:#}"),
                    }
                }

                let sink: Box<dyn PacketSink> = match container {
                    ContainerFormat::Mkv => Box::new(MkvFileSink::create(
                        &out_for_worker,
                        video_cfg,
                        audio_tracks,
                    )?),
                    ContainerFormat::Fmp4 => {
                        let primary = audio_tracks.first().cloned();
                        Box::new(Fmp4FileSink::create(&out_for_worker, video_cfg, primary)?)
                    }
                };

                stats.reset_for_session(backend_name.clone());
                if !gpu.gpu_priority_boosted {
                    info!("Running unprivileged: EcoQoS disabled + MMCSS Capture active");
                }

                let stats_mux = Arc::clone(&stats);
                let mux_thread = thread::Builder::new()
                    .name("jettsr-mux-io".to_string())
                    .spawn(move || -> Result<SinkSummary> {
                        let mut sink = sink;
                        while let Ok(pkt) = pkt_rx.recv() {
                            let len = pkt.data.len() as u64;
                            sink.write_packet(&pkt)?;
                            stats_mux.bytes_written.fetch_add(len, Ordering::Relaxed);
                        }
                        sink.finish()
                    })
                    .context("failed to spawn muxer I/O thread")?;

                Ok((
                    gpu,
                    wgc,
                    encoder,
                    video_proc,
                    backend_name,
                    clock,
                    start_qpc_100ns,
                    pkt_tx,
                    mux_thread,
                    audio_handles,
                    target_fps,
                ))
            })();

                let (
                    gpu,
                    wgc,
                    mut encoder,
                    mut video_proc,
                    backend_name,
                    clock,
                    _start_qpc_100ns,
                    pkt_tx,
                    mux_thread,
                    audio_handles,
                    target_fps,
                ) = match setup {
                Ok(ok) => {
                    let _ = startup_tx.send(Ok(()));
                    ok
                }
                Err(e) => {
                    stats.mark_stopped();
                    let _ = startup_tx.send(Err(e));
                    return Err(anyhow!("recording startup failed"));
                }
            };

            let frame_budget_us = 1_000_000u64 / target_fps.max(1) as u64;

            match &wgc.delivery {
                WgcFrameDelivery::LatestMailbox(mailbox) => {
                    // =========================================================================
                    // STABLE CFR LOOP (100.0% exact target FPS, zero VFR judder, zero static stalls)
                    // =========================================================================
                    let timer = HighResWaitTimer::new();
                    let fps = config.fps_cap.max(1) as i128;

                    // Wait briefly for the first WGC frame, then anchor CFR tick 0 so cold-start
                    // WGC latency never triggers false dropped frames on tick 0.
                    let mut last_nv12: Option<ID3D11Texture2D> = None;
                    let mut last_bgra_frame: Option<CapturedFrame> = None;
                    if let Some(first) = mailbox.wait_first(Duration::from_millis(250)) {
                        if let Some(ref mut proc) = video_proc {
                            if let Ok(nv12) =
                                proc.convert_bgra_to_nv12(&first.texture, first.width, first.height)
                            {
                                last_nv12 = Some(nv12);
                            }
                        } else {
                            last_bgra_frame = Some(first);
                        }
                    }

                    let cfr_origin_qpc = qpc_now_100ns();
                    let mut tick: u64 = 0;
                    while !stop_worker.load(Ordering::Acquire) {
                        if wgc.closed.load(Ordering::Acquire) {
                            info!("Captured target window closed; stopping cleanly.");
                            break;
                        }

                        let target_qpc =
                            cfr_origin_qpc + ((tick as i128) * 10_000_000i128 / fps) as i64;
                        timer.wait_until_100ns(target_qpc);
                        if stop_worker.load(Ordering::Acquire) {
                            break;
                        }

                        let pts_ns = ((tick as i128) * 1_000_000_000i128 / fps) as i64;
                        let fresh = mailbox.take_latest();

                        let t0 = Instant::now();
                        let encoded_res = if let Some(ref mut proc) = video_proc {
                            if let Some(frame) = fresh {
                                match proc.convert_bgra_to_nv12(
                                    &frame.texture,
                                    frame.width,
                                    frame.height,
                                ) {
                                    Ok(nv12) => {
                                        last_nv12 = Some(nv12);
                                        encoder.encode_texture(
                                            last_nv12.as_ref().unwrap(),
                                            pts_ns,
                                            tick == 0,
                                        )
                                    }
                                    Err(e) => Err(e),
                                }
                            } else if let Some(ref cached_nv12) = last_nv12 {
                                // Static screen / lower game FPS: skip VideoProcessorBlt completely
                                // and re-submit the cached VRAM NV12 surface directly to HW encoder!
                                encoder.encode_texture(cached_nv12, pts_ns, tick == 0)
                            } else {
                                tick += 1;
                                continue;
                            }
                        } else {
                            if let Some(frame) = fresh {
                                last_bgra_frame = Some(frame);
                            }
                            if let Some(ref frame) = last_bgra_frame {
                                encoder.encode_texture(&frame.texture, pts_ns, tick == 0)
                            } else {
                                tick += 1;
                                continue;
                            }
                        };

                        let elapsed_us = t0.elapsed().as_micros() as u64;
                        stats.record_encode_time_us(elapsed_us, frame_budget_us);

                        match encoded_res {
                            Ok(packets) => {
                                for pkt in packets {
                                    stats.frames_encoded.fetch_add(1, Ordering::Relaxed);
                                    if pkt_tx.send(pkt).is_err() {
                                        error!("Muxer channel closed unexpectedly");
                                        stop_worker.store(true, Ordering::Release);
                                        break;
                                    }
                                }
                            }
                            Err(e) => {
                                error!("Video encode failed: {e:#}");
                                stats.set_warning(format!("Encode error: {e}"));
                                break;
                            }
                        }

                        tick += 1;
                        let now_qpc = qpc_now_100ns();
                        let next_target =
                            cfr_origin_qpc + ((tick as i128) * 10_000_000i128 / fps) as i64;
                        let step_100ns = (10_000_000i128 / fps) as i64;
                        if now_qpc > next_target + step_100ns * 2 {
                            let missed = ((now_qpc - next_target) / step_100ns.max(1)) as u64;
                            tick += missed;
                            stats.frames_dropped.fetch_add(missed, Ordering::Relaxed);
                        }
                    }
                }
                WgcFrameDelivery::FifoStream(frames_rx) => {
                    // =========================================================================
                    // UNCAPPED 100% NATIVE GAME-FPS LOOP (`fps_cap == 0`)
                    // =========================================================================
                    let mut encoded_count = 0u64;
                    let mut last_pts_ns = -1i64;
                    while !stop_worker.load(Ordering::Acquire) {
                        if wgc.closed.load(Ordering::Acquire) {
                            info!("Captured target window closed; stopping cleanly.");
                            break;
                        }
                        match frames_rx.recv_timeout(Duration::from_millis(50)) {
                            Ok(frame) => {
                                let raw_pts = clock.to_pts_ns(frame.qpc_100ns);
                                let pts_ns = if raw_pts <= last_pts_ns {
                                    last_pts_ns + 1_000_000
                                } else {
                                    raw_pts
                                };
                                last_pts_ns = pts_ns;

                                let t0 = Instant::now();
                                let encoded_res = if let Some(ref mut proc) = video_proc {
                                    match proc.convert_bgra_to_nv12(
                                        &frame.texture,
                                        frame.width,
                                        frame.height,
                                    ) {
                                        Ok(nv12_tex) => encoder.encode_texture(
                                            &nv12_tex,
                                            pts_ns,
                                            encoded_count == 0,
                                        ),
                                        Err(e) => Err(e),
                                    }
                                } else {
                                    encoder.encode_texture(&frame.texture, pts_ns, encoded_count == 0)
                                };

                                let elapsed_us = t0.elapsed().as_micros() as u64;
                                stats.record_encode_time_us(elapsed_us, frame_budget_us);

                                match encoded_res {
                                    Ok(packets) => {
                                        encoded_count += 1;
                                        for pkt in packets {
                                            stats.frames_encoded.fetch_add(1, Ordering::Relaxed);
                                            if pkt_tx.send(pkt).is_err() {
                                                stop_worker.store(true, Ordering::Release);
                                                break;
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        error!("Video encode failed: {e:#}");
                                        stats.set_warning(format!("Encode error: {e}"));
                                        break;
                                    }
                                }
                            }
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                }
            }

            // Clean ordered shutdown: capture -> audio -> encoder flush -> close channel -> finalize file.
            wgc.stop();
            for h in audio_handles {
                h.stop();
            }
            if let Ok(tail) = encoder.flush() {
                for pkt in tail {
                    stats.frames_encoded.fetch_add(1, Ordering::Relaxed);
                    let _ = pkt_tx.send(pkt);
                }
            }
            drop(pkt_tx);

            let summary = mux_thread
                .join()
                .map_err(|_| anyhow!("muxer thread panicked"))??;
            stats.mark_stopped();

            Ok(RecordingResult {
                output_path: out_for_worker,
                backend_name,
                gpu_priority_boosted: gpu.gpu_priority_boosted,
                summary,
            })
        })
        .context("failed to spawn video encode worker")?;

    startup_rx
        .recv()
        .map_err(|_| anyhow!("recording worker exited during startup"))??;

    Ok(ActiveRecording {
        stop_flag,
        output_path,
        worker: Some(worker),
    })
}

/// Measure and prove the exact physical hardware & OS floor on this machine:
/// 1) Core CPU NAL + MKV muxing floor (10,000 frames)
/// 2) Pure D3D11 Hardware VideoProcessor BGRA->NV12 silicon floor (500 x 1080p frames)
/// 3) Pure Direct AMD AMF VCN HEVC & H.264 silicon ceiling (500 x 1080p frames uncapped)
/// 4) Exact OS/Driver RAM floor breakdown (Idle -> +D3D11 -> +VideoProcessor -> +AMF)
pub fn run_silicon_floor_bench() -> Result<String> {
    let _com = ComGuard::init_mta();
    let _mf = MfGuard::startup()?;
    let _ = disable_power_throttling();

    let mut report = String::new();
    let ram_idle = query_working_set_mb();

    // 1. Pure CPU Core NAL + MKV Muxer ceiling (10,000 synthetic H.264 Annex-B frames into RAM)
    {
        let mut annex_b = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2A, // SPS
            0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, // PPS
            0x00, 0x00, 0x00, 0x01, 0x65, // IDR start
        ];
        annex_b.extend(std::iter::repeat_n(0xAAu8, 8192));
        let mut p_frame = vec![0x00, 0x00, 0x00, 0x01, 0x41];
        p_frame.extend(std::iter::repeat_n(0x55u8, 4096));

        let vcfg = VideoTrackConfig {
            width: 1920,
            height: 1080,
            fps_num: 120,
            fps_den: 1,
            codec: VideoCodec::H264,
            codec_private: Vec::new(),
        };
        let mut sink = Box::new(MkvFileSink::from_writer(Cursor::new(Vec::<u8>::new()), vcfg, vec![]));
        let n = 10_000u64;
        let t0 = Instant::now();
        for i in 0..n {
            let is_kf = i % 240 == 0;
            sink.write_packet(&EncodedPacket {
                track_id: TrackId::VIDEO,
                pts_ns: (i * 8_333_333) as i64,
                dts_ns: (i * 8_333_333) as i64,
                duration_ns: 8_333_333,
                is_keyframe: is_kf,
                data: if is_kf { annex_b.clone() } else { p_frame.clone() },
            })?;
        }
        let _ = sink.finish()?;
        let dt = t0.elapsed().as_secs_f64();
        let fps = n as f64 / dt;
        let us = (dt * 1_000_000.0) / n as f64;
        report.push_str(&format!(
            "  [1] CPU Core NAL + MKV Mux Floor:       {us:.2} us/frame  ({fps:.0} FPS ceiling)\n"
        ));
    }

    // 2. D3D11 Hardware VideoProcessor BGRA -> NV12 Floor (500 x 1920x1080 frames)
    let gpu = GpuContext::new()?;
    let ram_d3d11 = query_working_set_mb();

    let bgra_desc = D3D11_TEXTURE2D_DESC {
        Width: 1920,
        Height: 1080,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut bgra_tex = None;
    unsafe {
        gpu.device
            .CreateTexture2D(&bgra_desc, None, Some(&mut bgra_tex))?;
    }
    let bgra_tex = bgra_tex.context("CreateTexture2D(BGRA bench) null")?;

    let mut proc = Nv12VideoProcessor::new(&gpu.device, &gpu.context, 1920, 1080, 120)?;
    let ram_vp = query_working_set_mb();
    // Warmup
    let mut last_nv12 = proc.convert_bgra_to_nv12(&bgra_tex, 1920, 1080)?;
    let t_vp = Instant::now();
    let vp_iters = 500u64;
    for _ in 0..vp_iters {
        last_nv12 = proc.convert_bgra_to_nv12(&bgra_tex, 1920, 1080)?;
    }
    unsafe { gpu.context.Flush() };
    let vp_dt = t_vp.elapsed().as_secs_f64();
    report.push_str(&format!(
        "  [2] D3D11 VideoProcessor BGRA->NV12:    {:.3} ms/frame ({:.0} FPS ceiling, 1080p)\n",
        (vp_dt * 1000.0) / vp_iters as f64,
        vp_iters as f64 / vp_dt
    ));

    // 3. Direct AMD AMF VCN Silicon Ceiling (HEVC & H.264, 500 x 1080p frames, TRUE all-500 drain!)
    for codec in [VideoCodec::Hevc, VideoCodec::H264] {
        if let Ok(mut enc) = crate::encode::amf::AmfEncoder::new(&gpu.device, 1920, 1080, 120, codec, 16)
        {
            let iters = 500u64;
            let t_enc = Instant::now();
            let mut out_pkts = 0usize;
            for i in 0..iters {
                let pkts = enc.encode_texture_blocking(&last_nv12, (i * 8_333_333) as i64, i == 0)?;
                out_pkts += pkts.len();
            }
            out_pkts += enc.flush()?.len();
            let dt = t_enc.elapsed().as_secs_f64();
            report.push_str(&format!(
                "  [3] VCN HW Silicon Ceiling ({:<11}): {:.3} ms/frame ({:.0} FPS max, {out_pkts}/{iters} frames encoded)\n",
                codec.display_name(),
                (dt * 1000.0) / out_pkts.max(1) as f64,
                out_pkts as f64 / dt,
            ));
        }
    }

    let ram_amf = query_working_set_mb();
    report.push_str(&format!(
        "  [4] Unavoidable OS/Driver RAM Floor:    Idle={ram_idle:.1} MiB -> +D3D11={ram_d3d11:.1} MiB -> +VideoProc={ram_vp:.1} MiB -> +AMF={ram_amf:.1} MiB\n"
    ));

    Ok(report)
}

fn resolve_capture_target(
    config: &RecordingConfig,
    explicit_window: Option<(isize, u32)>,
) -> Result<(WgcTarget, Option<u32>)> {
    if let Some((hwnd, pid)) = explicit_window {
        return Ok((WgcTarget::Window(hwnd), Some(pid)));
    }
    match &config.target {
        CaptureTargetConfig::PrimaryMonitor => {
            let monitors = enumerate_monitors()?;
            let mon = monitors
                .first()
                .ok_or_else(|| anyhow!("no display monitors found"))?;
            Ok((WgcTarget::Monitor(mon.hmonitor), None))
        }
        CaptureTargetConfig::MonitorIndex(idx) => {
            let monitors = enumerate_monitors()?;
            let mon = monitors
                .get(*idx)
                .or_else(|| monitors.first())
                .ok_or_else(|| anyhow!("no display monitors found"))?;
            Ok((WgcTarget::Monitor(mon.hmonitor), None))
        }
        CaptureTargetConfig::WindowTitle(needle) => {
            let needle_lower = needle.to_lowercase();
            let wins = enumerate_windows();
            if let Some(w) = wins
                .into_iter()
                .find(|w| w.title.to_lowercase().contains(&needle_lower))
            {
                return Ok((WgcTarget::Window(w.hwnd), Some(w.pid)));
            }
            if let Some(fg) = active_foreground_window() {
                return Ok((WgcTarget::Window(fg.hwnd), Some(fg.pid)));
            }
            anyhow::bail!("could not find visible window matching '{needle}'")
        }
    }
}
