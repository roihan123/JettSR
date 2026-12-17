#![windows_subsystem = "windows"]

//! JettSR entry point:
//! - `jettsr`                -> Native dark control panel + tray + global hotkeys
//! - `jettsr --tray`         -> Pure Win32 tray daemon (zero GPU / zero OpenGL / <15 MB RAM!)
//! - `jettsr --probe`        -> Hardware & encoder capability report
//! - `jettsr --bench <secs>` -> Real headless capture benchmark with exact floor metrics

mod hotkeys;
mod icons;
mod tray;
mod ui;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
use jettsr_core::config::{
    AudioCaptureMode, CaptureTargetConfig, ContainerFormat, EncoderPreference,
    PreferredAudioCodec, PreferredVideoCodec, QualityTier, RecordingConfig,
};
use jettsr_core::stats::AtomicStats;
use jettsr_win::enumerate::{active_foreground_window, enumerate_windows, probe_hardware};
use jettsr_win::runtime::{disable_power_throttling, query_working_set_mb};
use jettsr_win::{ActiveRecording, start_recording};
use tracing_subscriber::EnvFilter;
use tray_icon::TrayIconEvent;
use tray_icon::menu::MenuEvent;
use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows::Win32::Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
};

/// For CLI invocations (`--probe`, `--bench`, `--bench-floor`, `--help`), attach to the parent
/// terminal only when stdout is not already redirected to a pipe or file (e.g. `bench.py`).
fn attach_parent_console_if_cli(args: &[String]) {
    let is_cli = args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--help" | "-h" | "--probe" | "--bench" | "--bench-floor"
        )
    });
    if !is_cli {
        return;
    }
    unsafe {
        let has_stdout = match GetStdHandle(STD_OUTPUT_HANDLE) {
            Ok(h) if !h.0.is_null() && h != INVALID_HANDLE_VALUE => {
                GetFileType(h) != FILE_TYPE_UNKNOWN
            }
            _ => false,
        };
        if !has_stdout {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    attach_parent_console_if_cli(&args);

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let _ = disable_power_throttling();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }
    if args.iter().any(|a| a == "--probe") {
        return run_probe();
    }
    if args.iter().any(|a| a == "--bench-floor") {
        println!("=== JettSR Silicon Hardware Floor Proof ===");
        print!("{}", jettsr_win::run_silicon_floor_bench()?);
        return Ok(());
    }
    if let Some(pos) = args.iter().position(|a| a == "--bench") {
        return run_bench(&args[pos + 1..]);
    }

    let config_path = RecordingConfig::default_config_path();
    let config = RecordingConfig::load_or_default(&config_path);

    if args.iter().any(|a| a == "--tray") {
        return run_pure_tray_daemon(config, config_path);
    }

    ui::run_gui(config, config_path)
}

fn print_help() {
    println!("JettSR v{}", jettsr_core::version());
    println!("Usage:");
    println!("  jettsr                         Launch compact native UI + tray + hotkeys");
    println!("  jettsr --tray                  Pure Win32 tray daemon (0% GPU, <15 MB idle RAM)");
    println!("  jettsr --probe                 Inspect GPUs, Direct AMF, NVENC, MF HW MFTs, monitors");
    println!("  jettsr --bench-floor           Measure exact CPU, D3D11, VCN silicon & RAM floors");
    println!("  jettsr --bench <secs> [opts]   Headless capture benchmark");
    println!("    --fps <N>                    FPS cap (default 120; 0 = uncapped)");
    println!("    --codec <auto|hevc|h264|av1> Preferred codec");
    println!("    --backend <auto|amf|mf|raw>  Encoder backend");
    println!("    --tier <visual|qp0|raw>      Quality tier");
    println!("    --qp <10..35>                CQP value (default 16)");
    println!("    --container <mkv|mp4>        Output container (default mkv)");
    println!("    --audio <system|app|none>    Desktop audio mode (default system)");
    println!("    --audio-codec <auto|pcm|flac|aac>");
    println!("    --window <substring>         Capture matching window instead of primary monitor");
    println!("    --out <path>                 Explicit output file path");
}

fn run_probe() -> Result<()> {
    let report = probe_hardware()?;
    println!("=== JettSR v{} Hardware Probe ===", jettsr_core::version());
    println!("Working Set RAM: {:.1} MiB", query_working_set_mb());
    println!("\nGPUs:");
    for (i, g) in report.gpus.iter().enumerate() {
        println!("  [{i}] {g}");
    }
    println!("\nHardware Encoders:");
    println!(
        "  AMD AMF Direct (amfrt64.dll):      {} {}",
        if report.amf_available { "YES" } else { "NO" },
        report
            .amf_version
            .as_deref()
            .map(|v| format!("(v{v})"))
            .unwrap_or_default()
    );
    println!(
        "  NVIDIA NVENC (nvEncodeAPI64.dll):  {}",
        if report.nvenc_dll_present { "YES" } else { "NO" }
    );
    println!(
        "  Media Foundation HW MFTs:          H.264={}  HEVC={}  AV1={}",
        report.mf_hw_h264, report.mf_hw_hevc, report.mf_hw_av1
    );
    println!("\nMonitors:");
    for m in &report.monitors {
        println!(
            "  [{}] {} — {}x{} @ {}Hz{}",
            m.index,
            m.device_name,
            m.width,
            m.height,
            m.refresh_hz,
            if m.is_primary { " [PRIMARY]" } else { "" }
        );
    }
    println!("\nVisible App Windows (top 10):");
    for w in enumerate_windows().into_iter().take(10) {
        println!(
            "  PID {:<6} [{}] {} ({}x{})",
            w.pid, w.process_name, w.title, w.width, w.height
        );
    }
    Ok(())
}

fn run_bench(args: &[String]) -> Result<()> {
    let secs: u64 = args
        .first()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);

    let mut cfg = RecordingConfig::default();
    let mut out_path: Option<PathBuf> = None;

    let mut i = if args.first().and_then(|s| s.parse::<u64>().ok()).is_some() {
        1
    } else {
        0
    };
    while i < args.len() {
        match args[i].as_str() {
            "--fps" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    cfg.fps_cap = v.parse()?;
                }
            }
            "--qp" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    cfg.cqp = v.parse()?;
                }
            }
            "--codec" => {
                i += 1;
                cfg.video_codec = match args.get(i).map(|s| s.as_str()) {
                    Some("hevc") | Some("h265") => PreferredVideoCodec::Hevc,
                    Some("h264") | Some("avc") => PreferredVideoCodec::H264,
                    Some("av1") => PreferredVideoCodec::Av1,
                    _ => PreferredVideoCodec::Auto,
                };
            }
            "--backend" => {
                i += 1;
                cfg.encoder_preference = match args.get(i).map(|s| s.as_str()) {
                    Some("amf") => EncoderPreference::AmdAmf,
                    Some("nvenc") => EncoderPreference::NvidiaNvenc,
                    Some("mf") => EncoderPreference::MediaFoundation,
                    Some("raw") => EncoderPreference::RawRgb,
                    _ => EncoderPreference::Auto,
                };
            }
            "--tier" => {
                i += 1;
                cfg.quality_tier = match args.get(i).map(|s| s.as_str()) {
                    Some("qp0") => QualityTier::HardwareQp0,
                    Some("raw") => QualityTier::BitExactRgb,
                    _ => QualityTier::VisuallyLossless,
                };
            }
            "--container" => {
                i += 1;
                cfg.container = match args.get(i).map(|s| s.as_str()) {
                    Some("mp4") | Some("fmp4") => ContainerFormat::Fmp4,
                    _ => ContainerFormat::Mkv,
                };
            }
            "--audio" => {
                i += 1;
                cfg.audio_mode = match args.get(i).map(|s| s.as_str()) {
                    Some("none") => AudioCaptureMode::None,
                    Some("app") => AudioCaptureMode::TargetAppLoopback,
                    _ => AudioCaptureMode::SystemLoopback,
                };
            }
            "--audio-codec" => {
                i += 1;
                cfg.audio_codec = match args.get(i).map(|s| s.as_str()) {
                    Some("pcm") => PreferredAudioCodec::Pcm,
                    Some("flac") => PreferredAudioCodec::Flac,
                    Some("aac") => PreferredAudioCodec::Aac,
                    _ => PreferredAudioCodec::Auto,
                };
            }
            "--window" => {
                i += 1;
                if let Some(title) = args.get(i) {
                    cfg.target = CaptureTargetConfig::WindowTitle(title.clone());
                }
            }
            "--out" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    out_path = Some(PathBuf::from(p));
                }
            }
            other => bail!("unknown --bench flag: {other}"),
        }
        i += 1;
    }

    let stats = Arc::new(AtomicStats::new());
    let ram_before = query_working_set_mb();
    let rec = start_recording(cfg, out_path, None, Arc::clone(&stats))?;
    println!(
        "Recording for {secs}s -> {} (idle RAM before start: {:.1} MiB)",
        rec.output_path().display(),
        ram_before
    );

    let mut peak_ram = ram_before;
    for s in 1..=secs {
        std::thread::sleep(Duration::from_secs(1));
        let snap = stats.snapshot();
        let ram_now = query_working_set_mb();
        peak_ram = peak_ram.max(ram_now);
        println!(
            "  [{s}/{secs}s] cap={} enc={} drop={} audio={} avg_enc={:.2}ms disk={:.2} MB/s RAM={:.1} MiB{}",
            snap.frames_captured,
            snap.frames_encoded,
            snap.frames_dropped,
            snap.audio_packets,
            snap.avg_encode_ms,
            snap.avg_mb_s,
            ram_now,
            if snap.gpu_starved { " [GPU STARVED]" } else { "" }
        );
    }

    let result = rec.stop()?;
    let snap = stats.snapshot();
    println!("\n=== Benchmark Summary ===");
    println!("  Output:           {}", result.output_path.display());
    println!("  Backend:          {}", result.backend_name);
    println!("  GPU Prio +7:      {}", result.gpu_priority_boosted);
    println!("  Video Packets:    {}", result.summary.video_packets);
    println!("  Audio Packets:    {}", result.summary.audio_packets);
    println!("  Dropped Frames:   {}", snap.frames_dropped);
    println!("  Avg Encode Time:  {:.2} ms", snap.avg_encode_ms);
    println!("  Duration:         {:.2} s", result.summary.duration_ms as f64 / 1000.0);
    println!(
        "  File Size:        {:.2} MiB",
        result.summary.bytes_written as f64 / (1024.0 * 1024.0)
    );
    println!("  Peak Working Set: {:.1} MiB", peak_ram);
    Ok(())
}

/// Pure Win32 tray + global hotkeys daemon: zero `eframe`/OpenGL context -> <15 MiB idle RAM.
fn run_pure_tray_daemon(config: RecordingConfig, config_path: PathBuf) -> Result<()> {
    let tray = tray::TrayController::new()?;
    let hotkeys = hotkeys::HotkeyController::register_defaults()?;
    let stats = Arc::new(AtomicStats::new());
    let mut active: Option<ActiveRecording> = None;

    tracing::info!(
        "JettSR tray daemon running (RAM: {:.1} MiB, 0% GPU). Press Ctrl+Shift+R to record.",
        query_working_set_mb()
    );

    let mut msg = MSG::default();
    loop {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        while let Ok(ev) = GlobalHotKeyEvent::receiver().try_recv() {
            if ev.state == HotKeyState::Pressed {
                if ev.id == hotkeys.toggle_record_id {
                    toggle_daemon_recording(&config_path, &config, None, &stats, &mut active, &tray);
                } else if ev.id == hotkeys.record_active_win_id {
                    let ov = active_foreground_window().map(|w| (w.hwnd, w.pid));
                    toggle_daemon_recording(&config_path, &config, ov, &stats, &mut active, &tray);
                }
            }
        }

        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if matches!(ev, TrayIconEvent::DoubleClick { .. }) {
                spawn_ui_process();
            }
        }

        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == tray.id_toggle_record {
                toggle_daemon_recording(&config_path, &config, None, &stats, &mut active, &tray);
            } else if ev.id == tray.id_record_active_win {
                let ov = active_foreground_window().map(|w| (w.hwnd, w.pid));
                toggle_daemon_recording(&config_path, &config, ov, &stats, &mut active, &tray);
            } else if ev.id == tray.id_open_ui {
                spawn_ui_process();
            } else if ev.id == tray.id_open_folder {
                let fresh = RecordingConfig::load_or_default(&config_path);
                let _ = std::fs::create_dir_all(&fresh.output_dir);
                let _ = std::process::Command::new("explorer.exe")
                    .arg(&fresh.output_dir)
                    .spawn();
            } else if ev.id == tray.id_quit {
                if let Some(rec) = active.take() {
                    let _ = rec.stop();
                }
                return Ok(());
            }
        }

        std::thread::sleep(Duration::from_millis(20));
    }
}

fn toggle_daemon_recording(
    config_path: &PathBuf,
    _fallback: &RecordingConfig,
    window_override: Option<(isize, u32)>,
    stats: &Arc<AtomicStats>,
    active: &mut Option<ActiveRecording>,
    tray: &tray::TrayController,
) {
    if let Some(rec) = active.take() {
        match rec.stop() {
            Ok(res) => tracing::info!("Saved {}", res.output_path.display()),
            Err(e) => tracing::error!("Stop error: {e:#}"),
        }
        tray.set_recording(false);
    } else {
        let cfg = RecordingConfig::load_or_default(config_path);
        match start_recording(cfg, None, window_override, Arc::clone(stats)) {
            Ok(rec) => {
                tracing::info!("Recording -> {}", rec.output_path().display());
                *active = Some(rec);
                tray.set_recording(true);
            }
            Err(e) => tracing::error!("Start failed: {e:#}"),
        }
    }
}

fn spawn_ui_process() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).spawn();
    }
}
