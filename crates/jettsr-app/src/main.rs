#![windows_subsystem = "windows"]

//! JettSR entry point:
//! - `jettsr`                        -> Native dark control panel + tray + hotkeys + local IPC
//! - `jettsr --tray`                 -> Pure Win32 tray daemon (0% GPU, ~10 MiB idle RAM) + IPC
//! - `jettsr --mcp` / `jettsr mcp`   -> Model Context Protocol (MCP) stdio server for AI agents
//! - `jettsr mcp-config`             -> Print ready-to-paste MCP client configuration JSON
//! - `jettsr start|stop|status|quit` -> Background recording control over local Named Pipe
//! - `jettsr record --seconds N`     -> Standalone timed capture CLI (supports `--json`)
//! - `jettsr sources [--json]`       -> List displays, open windows, and active foreground window
//! - `jettsr probe [--json]`         -> Hardware & encoder capability report
//! - `jettsr --bench <secs>`         -> Headless capture benchmark with exact floor metrics

mod cli;
mod hotkeys;
mod icons;
mod ipc;
mod mcp;
mod tray;
mod ui;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
use jettsr_core::config::RecordingConfig;
use jettsr_core::stats::AtomicStats;
use jettsr_win::enumerate::active_foreground_window;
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

use crate::cli::{
    StartInfoJson, apply_record_request, build_status_json, build_stop_summary,
    collect_hardware_probe, collect_sources, mcp_config_json, parse_record_cli_flags,
};
use crate::ipc::{
    IpcCommand, IpcResponse, IpcServerHandle, send_command_or_spawn_daemon, spawn_ipc_server,
    try_send_command,
};

fn ensure_ai_cli_enabled(json_out: bool) -> Result<()> {
    let config_path = RecordingConfig::default_config_path();
    let cfg = RecordingConfig::load_or_default(&config_path);
    if cfg.allow_ai_cli_control {
        return Ok(());
    }
    let msg = format!(
        "AI & CLI control is disabled (off by default). Open JettSR -> ? -> AI & CLI and turn on 'Allow AI & CLI control', or set allow_ai_cli_control = true in {}.",
        config_path.display()
    );
    if json_out {
        println!("{}", serde_json::json!({ "error": msg }));
    }
    bail!("{msg}");
}

/// For human-facing CLI invocations, attach to the parent terminal only when stdout is not
/// already redirected to a pipe or file. Never attaches for GUI, `--tray`, or `--mcp`.
fn attach_parent_console_if_cli(args: &[String]) {
    let first = args.first().map(|s| s.as_str()).unwrap_or_default();
    let is_cli = matches!(
        first,
        "--help"
            | "-h"
            | "help"
            | "--probe"
            | "probe"
            | "--bench"
            | "--bench-floor"
            | "sources"
            | "start"
            | "stop"
            | "status"
            | "quit"
            | "record"
            | "mcp-config"
    ) || args.iter().any(|a| {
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
    let is_mcp = matches!(args.first().map(String::as_str), Some("--mcp" | "mcp"))
        || args.iter().any(|a| a == "--mcp");
    let is_json = args.iter().any(|a| a == "--json");

    if !is_mcp {
        attach_parent_console_if_cli(&args);
    }

    // Keep stdout clean for JSON-RPC (MCP) and `--json` CLI commands by logging to stderr.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(!(is_mcp || is_json))
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                if is_mcp {
                    EnvFilter::new("warn")
                } else {
                    EnvFilter::new("info")
                }
            }),
        )
        .init();

    let _ = disable_power_throttling();

    if is_mcp {
        return mcp::run_mcp_server();
    }

    let first = args.first().map(String::as_str).unwrap_or_default();
    match first {
        "--help" | "-h" | "help" => {
            print_help();
            return Ok(());
        }
        "mcp-config" => {
            println!("{}", mcp_config_json());
            return Ok(());
        }
        "sources" => {
            ensure_ai_cli_enabled(is_json)?;
            return run_sources_cmd(is_json);
        }
        "probe" | "--probe" => return run_probe(is_json),
        "start" => {
            ensure_ai_cli_enabled(is_json)?;
            return run_start_cmd(&args[1..]);
        }
        "stop" => {
            ensure_ai_cli_enabled(is_json)?;
            return run_stop_cmd(is_json);
        }
        "status" => {
            ensure_ai_cli_enabled(is_json)?;
            return run_status_cmd(is_json);
        }
        "quit" => {
            ensure_ai_cli_enabled(is_json)?;
            return run_quit_cmd(is_json);
        }
        "record" => {
            ensure_ai_cli_enabled(is_json)?;
            return run_record_cmd(&args[1..]);
        }
        "--bench-floor" => {
            println!("=== JettSR Silicon Hardware Floor Proof ===");
            print!("{}", jettsr_win::run_silicon_floor_bench()?);
            return Ok(());
        }
        _ => {}
    }

    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }
    if args.iter().any(|a| a == "--probe") {
        return run_probe(is_json);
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
    println!("  jettsr                         Launch native UI + tray + global hotkeys");
    println!("  jettsr --tray                  Pure Win32 tray daemon (0% GPU, ~10 MiB RAM)");
    println!("  jettsr --mcp                   Run MCP stdio server for AI tools");
    println!("  jettsr mcp-config              Print ready-to-paste MCP config JSON");
    println!("  jettsr sources [--json]        List monitors, open windows, and active window");
    println!("  jettsr probe [--json]          Inspect GPUs, AMF, NVENC, and MF HW encoders");
    println!("  jettsr start [opts] [--json]   Start background recording (reuses UI or tray)");
    println!("  jettsr stop [--json]           Stop background recording and print saved path");
    println!("  jettsr status [--json]         Show live recording state and metrics");
    println!("  jettsr quit [--json]           Exit running background tray/UI instance");
    println!("  jettsr record --seconds N [opts] [--json]");
    println!("                                 Record a timed clip and exit");
    println!("  jettsr --bench <secs> [opts]   Headless capture benchmark");
    println!("  jettsr --bench-floor           Measure CPU, D3D11, VCN silicon & RAM floors");
    println!();
    println!("Recording Options (start / record / --bench):");
    println!("  --target <primary|active_window|monitor:N|window:Name>");
    println!("  --monitor <index>              Capture display by zero-based index");
    println!("  --window <substring>           Capture matching app window");
    println!("  --active-window                Capture currently focused foreground window");
    println!("  --fps <N>                      Locked CFR FPS (0 = uncapped native rate)");
    println!("  --tier <visual|qp0|raw>        Quality tier");
    println!("  --qp <10..35>                  CQP value for visual tier");
    println!("  --codec <auto|hevc|h264|av1>   Preferred hardware video codec");
    println!("  --backend <auto|amf|nvenc|mf|raw>");
    println!("  --container <mkv|mp4>          Crash-safe output container");
    println!("  --audio <system|app|none>      Desktop audio capture mode");
    println!("  --audio-codec <auto|flac|pcm|aac>");
    println!("  --mic / --no-mic               Separate microphone audio track");
    println!("  --cursor / --no-cursor         Include mouse cursor");
    println!("  --out <path>                   Explicit output file path");
    println!("  --json                         Machine-readable JSON output");
}

fn run_sources_cmd(json_out: bool) -> Result<()> {
    let sources = collect_sources()?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&sources)?);
        return Ok(());
    }
    println!("Monitors:");
    for m in &sources.monitors {
        println!(
            "  [{}] {} {}x{} @ {}Hz{}",
            m.index,
            m.device_name,
            m.width,
            m.height,
            m.refresh_hz,
            if m.is_primary { " [PRIMARY]" } else { "" }
        );
    }
    if let Some(ref fg) = sources.foreground_window {
        println!(
            "\nForeground Window:\n  PID {:<6} [{}] {} ({}x{})",
            fg.pid, fg.process_name, fg.title, fg.width, fg.height
        );
    }
    println!("\nVisible App Windows:");
    for w in &sources.windows {
        println!(
            "  PID {:<6} [{}] {} ({}x{})",
            w.pid, w.process_name, w.title, w.width, w.height
        );
    }
    Ok(())
}

fn run_probe(json_out: bool) -> Result<()> {
    let report = collect_hardware_probe()?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!("=== JettSR v{} Hardware Probe ===", report.version);
    println!("Working Set RAM: {:.1} MiB", report.ram_mb);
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
            "  [{}] {} {}x{} @ {}Hz{}",
            m.index,
            m.device_name,
            m.width,
            m.height,
            m.refresh_hz,
            if m.is_primary { " [PRIMARY]" } else { "" }
        );
    }
    Ok(())
}

fn run_start_cmd(args: &[String]) -> Result<()> {
    let (req, _dur, json_out) = parse_record_cli_flags(args)?;
    let resp = send_command_or_spawn_daemon(&IpcCommand::Start { request: req })?;
    match resp {
        IpcResponse::Started { data } => {
            if json_out {
                println!("{}", serde_json::to_string_pretty(&data)?);
            } else {
                println!(
                    "Recording started -> {} ({} FPS, {})",
                    data.output_path,
                    if data.fps_cap == 0 {
                        "Uncapped".to_string()
                    } else {
                        data.fps_cap.to_string()
                    },
                    data.container
                );
            }
            Ok(())
        }
        IpcResponse::Error { message } => bail!("{message}"),
        other => bail!("unexpected response from JettSR: {other:?}"),
    }
}

fn run_stop_cmd(json_out: bool) -> Result<()> {
    let Some(resp) = try_send_command(&IpcCommand::Stop)? else {
        bail!("no running JettSR instance found");
    };
    match resp {
        IpcResponse::Stopped { data } => {
            if json_out {
                println!("{}", serde_json::to_string_pretty(&data)?);
            } else {
                println!(
                    "Saved {} ({:.2}s, {:.1} FPS, {:.2} MiB, {} dropped, {})",
                    data.output_path,
                    data.duration_secs,
                    data.avg_fps,
                    data.file_size_mb,
                    data.dropped_frames,
                    data.backend
                );
            }
            Ok(())
        }
        IpcResponse::Error { message } => bail!("{message}"),
        other => bail!("unexpected response from JettSR: {other:?}"),
    }
}

fn run_status_cmd(json_out: bool) -> Result<()> {
    let status = match try_send_command(&IpcCommand::Status)? {
        Some(IpcResponse::Status { data }) => data,
        Some(IpcResponse::Error { message }) => bail!("{message}"),
        _ => {
            let empty = AtomicStats::new().snapshot();
            build_status_json(false, &empty, None, None)
        }
    };
    if json_out {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else if status.recording {
        println!(
            "RECORDING {:.1}s | {:.1} FPS | {:.2} ms enc | {} dropped | {} | {}",
            status.elapsed_secs,
            status.avg_fps,
            status.avg_encode_ms,
            status.frames_dropped,
            status.active_backend,
            status.output_path.as_deref().unwrap_or("")
        );
    } else {
        println!("IDLE (RAM: {:.1} MiB)", status.ram_mb);
    }
    Ok(())
}

fn run_quit_cmd(json_out: bool) -> Result<()> {
    match try_send_command(&IpcCommand::Quit)? {
        Some(IpcResponse::Quitting) => {
            if json_out {
                println!("{}", serde_json::json!({ "ok": true, "quitting": true }));
            } else {
                println!("JettSR exited.");
            }
            Ok(())
        }
        Some(IpcResponse::Error { message }) => bail!("{message}"),
        None => {
            if json_out {
                println!("{}", serde_json::json!({ "ok": true, "quitting": false }));
            } else {
                println!("JettSR is not running.");
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn run_record_cmd(args: &[String]) -> Result<()> {
    let (req, duration_secs, json_out) = parse_record_cli_flags(args)?;
    let secs = duration_secs.unwrap_or(10).clamp(1, 3600);
    let config_path = RecordingConfig::default_config_path();
    let base = RecordingConfig::load_or_default(&config_path);
    let (cfg, out_path, window_override) = apply_record_request(&base, &req)?;

    let stats = Arc::new(AtomicStats::new());
    let rec = start_recording(cfg, out_path, window_override, Arc::clone(&stats))?;
    if !json_out {
        println!("Recording for {secs}s -> {}", rec.output_path().display());
    }
    std::thread::sleep(Duration::from_secs(secs));
    let res = rec.stop()?;
    let snap = stats.snapshot();
    let summary = build_stop_summary(&res, &snap);
    if json_out {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "Saved {} ({:.2}s, {:.1} FPS, {:.2} MiB, {} dropped, {})",
            summary.output_path,
            summary.duration_secs,
            summary.avg_fps,
            summary.file_size_mb,
            summary.dropped_frames,
            summary.backend
        );
    }
    Ok(())
}

fn run_bench(args: &[String]) -> Result<()> {
    let secs: u64 = args
        .first()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let rest = if args.first().and_then(|s| s.parse::<u64>().ok()).is_some() {
        &args[1..]
    } else {
        args
    };
    let (req, _dur, _json) = parse_record_cli_flags(rest)?;
    let base = RecordingConfig::default();
    let (cfg, out_path, window_override) = apply_record_request(&base, &req)?;

    let stats = Arc::new(AtomicStats::new());
    let ram_before = query_working_set_mb();
    let rec = start_recording(cfg, out_path, window_override, Arc::clone(&stats))?;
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
    println!(
        "  Duration:         {:.2} s",
        result.summary.duration_ms as f64 / 1000.0
    );
    println!(
        "  File Size:        {:.2} MiB",
        result.summary.bytes_written as f64 / (1024.0 * 1024.0)
    );
    println!("  Peak Working Set: {:.1} MiB", peak_ram);
    Ok(())
}

/// Pure Win32 tray + global hotkeys (+ optional local IPC when `allow_ai_cli_control = true`).
fn run_pure_tray_daemon(config: RecordingConfig, config_path: PathBuf) -> Result<()> {
    let tray = tray::TrayController::new()?;
    let hotkeys = hotkeys::HotkeyController::register_defaults()?;
    let ipc_server: Option<IpcServerHandle> = if config.allow_ai_cli_control {
        Some(spawn_ipc_server(None))
    } else {
        None
    };
    let stats = Arc::new(AtomicStats::new());
    let mut active: Option<ActiveRecording> = None;
    let mut last_saved: Option<PathBuf> = None;

    tracing::info!(
        "JettSR tray daemon running (RAM: {:.1} MiB, 0% GPU, AI/CLI: {}).",
        query_working_set_mb(),
        if config.allow_ai_cli_control { "on" } else { "off" }
    );

    let mut msg = MSG::default();
    loop {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        if let Some(ref srv) = ipc_server {
            while let Ok(inc) = srv.rx.try_recv() {
            match inc.command {
                IpcCommand::Start { request } => {
                    let reply = if active.is_some() {
                        IpcResponse::Error {
                            message: "already recording".into(),
                        }
                    } else {
                        let base = RecordingConfig::load_or_default(&config_path);
                        match apply_record_request(&base, &request).and_then(|(cfg, out, ov)| {
                            let fps_cap = cfg.fps_cap;
                            let container = cfg.effective_container().extension().to_string();
                            let rec = start_recording(cfg, out, ov, Arc::clone(&stats))?;
                            Ok((rec, fps_cap, container))
                        }) {
                            Ok((rec, fps_cap, container)) => {
                                let info = StartInfoJson {
                                    recording: true,
                                    output_path: rec.output_path().display().to_string(),
                                    fps_cap,
                                    container,
                                };
                                active = Some(rec);
                                tray.set_recording(true);
                                IpcResponse::Started { data: info }
                            }
                            Err(e) => IpcResponse::Error {
                                message: format!("{e:#}"),
                            },
                        }
                    };
                    let _ = inc.reply.send(reply);
                }
                IpcCommand::Stop => {
                    let reply = if let Some(rec) = active.take() {
                        tray.set_recording(false);
                        match rec.stop() {
                            Ok(res) => {
                                let snap = stats.snapshot();
                                last_saved = Some(res.output_path.clone());
                                IpcResponse::Stopped {
                                    data: build_stop_summary(&res, &snap),
                                }
                            }
                            Err(e) => IpcResponse::Error {
                                message: format!("{e:#}"),
                            },
                        }
                    } else {
                        IpcResponse::Error {
                            message: "no active recording to stop".into(),
                        }
                    };
                    let _ = inc.reply.send(reply);
                }
                IpcCommand::Status => {
                    let snap = stats.snapshot();
                    let st = build_status_json(
                        active.is_some(),
                        &snap,
                        active.as_ref().map(|r| r.output_path().as_path()),
                        last_saved.as_deref(),
                    );
                    let _ = inc.reply.send(IpcResponse::Status { data: st });
                }
                IpcCommand::Quit => {
                    if let Some(rec) = active.take() {
                        let _ = rec.stop();
                    }
                    let _ = inc.reply.send(IpcResponse::Quitting);
                    return Ok(());
                }
            }
        }
        }

        while let Ok(ev) = GlobalHotKeyEvent::receiver().try_recv() {
            if ev.state == HotKeyState::Pressed {
                if ev.id == hotkeys.toggle_record_id {
                    toggle_daemon_recording(
                        &config_path,
                        &config,
                        None,
                        &stats,
                        &mut active,
                        &mut last_saved,
                        &tray,
                    );
                } else if ev.id == hotkeys.record_active_win_id {
                    let ov = active_foreground_window().map(|w| (w.hwnd, w.pid));
                    toggle_daemon_recording(
                        &config_path,
                        &config,
                        ov,
                        &stats,
                        &mut active,
                        &mut last_saved,
                        &tray,
                    );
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
                toggle_daemon_recording(
                    &config_path,
                    &config,
                    None,
                    &stats,
                    &mut active,
                    &mut last_saved,
                    &tray,
                );
            } else if ev.id == tray.id_record_active_win {
                let ov = active_foreground_window().map(|w| (w.hwnd, w.pid));
                toggle_daemon_recording(
                    &config_path,
                    &config,
                    ov,
                    &stats,
                    &mut active,
                    &mut last_saved,
                    &tray,
                );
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
    last_saved: &mut Option<PathBuf>,
    tray: &tray::TrayController,
) {
    if let Some(rec) = active.take() {
        match rec.stop() {
            Ok(res) => {
                tracing::info!("Saved {}", res.output_path.display());
                *last_saved = Some(res.output_path);
            }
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
        let _ = ipc::spawn_detached_no_inherit(&exe, None);
    }
}
