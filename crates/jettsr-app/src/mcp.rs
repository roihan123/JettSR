//! Model Context Protocol (MCP) stdio server for JettSR (`jettsr --mcp` / `jettsr mcp`).
//!
//! Speaks standard JSON-RPC 2.0 over newline-delimited stdin/stdout so any MCP-compatible AI
//! (Claude Desktop, Claude Code, Cursor, Antigravity, Codex, Windsurf, Cline, etc.) can inspect
//! monitors/windows, start/stop recordings, or record timed clips locally with zero overhead.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use jettsr_core::config::RecordingConfig;
use jettsr_core::stats::AtomicStats;
use jettsr_win::{ActiveRecording, start_recording};
use serde_json::{Value, json};

use crate::cli::{
    RecordRequest, StartInfoJson, apply_record_request, build_status_json, build_stop_summary,
    collect_hardware_probe, collect_sources,
};
use crate::ipc::{self, IpcCommand, IpcResponse};

struct McpState {
    config_path: PathBuf,
    stats: Arc<AtomicStats>,
    active: Option<ActiveRecording>,
    last_saved: Option<PathBuf>,
}

impl McpState {
    fn new() -> Self {
        Self {
            config_path: RecordingConfig::default_config_path(),
            stats: Arc::new(AtomicStats::new()),
            active: None,
            last_saved: None,
        }
    }

    fn base_config(&self) -> RecordingConfig {
        RecordingConfig::load_or_default(&self.config_path)
    }
}

impl Drop for McpState {
    fn drop(&mut self) {
        if let Some(rec) = self.active.take() {
            let _ = rec.stop();
        }
    }
}

pub fn run_mcp_server() -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut state = McpState::new();

    for line_res in stdin.lock().lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                write_json_line(&mut out, &err)?;
                continue;
            }
        };

        let id = req.get("id").cloned();
        let method = req
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = req.get("params").cloned().unwrap_or(Value::Null);

        // Notifications have no `id` and must not receive a JSON-RPC response.
        if id.is_none() {
            continue;
        }
        let id = id.unwrap();

        let response = match method {
            "initialize" => handle_initialize(&id, &params),
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_definitions() }
            }),
            "tools/call" => handle_tool_call(&id, &params, &mut state),
            "resources/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "resources": [] }
            }),
            "prompts/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "prompts": [] }
            }),
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        write_json_line(&mut out, &response)?;
    }

    Ok(())
}

fn write_json_line(out: &mut impl Write, val: &Value) -> Result<()> {
    serde_json::to_writer(&mut *out, val)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn handle_initialize(id: &Value, params: &Value) -> Value {
    let client_ver = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or("2024-11-05");
    let negotiated = match client_ver {
        "2025-03-26" | "2024-11-05" => client_ver,
        _ => "2024-11-05",
    };

    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": { "listChanged": false }
            },
            "serverInfo": {
                "name": "jettsr",
                "version": jettsr_core::version()
            },
            "instructions": "JettSR records Windows displays and app windows locally using zero-copy hardware encoders. AI/CLI control is off by default; if a tool reports it is disabled, ask the user to enable 'Allow AI & CLI control' in JettSR (? -> AI & CLI). Call list_sources to inspect monitors and windows, start_recording + stop_recording for open-ended captures, or record_clip for a timed capture."
        }
    })
}

fn tool_definitions() -> Value {
    let record_props = json!({
        "target": {
            "type": "string",
            "description": "Target shorthand: 'primary', 'active_window', 'monitor:0', or 'window:<title substring>'."
        },
        "monitor_index": {
            "type": "integer",
            "minimum": 0,
            "description": "Zero-based display index from list_sources."
        },
        "window_title": {
            "type": "string",
            "description": "Case-insensitive window title or process substring from list_sources."
        },
        "active_window": {
            "type": "boolean",
            "description": "Record the currently focused foreground window."
        },
        "fps": {
            "type": "integer",
            "minimum": 0,
            "maximum": 240,
            "description": "Locked CFR FPS cap (e.g. 60, 120) or 0 for uncapped native refresh rate."
        },
        "tier": {
            "type": "string",
            "enum": ["visual", "qp0", "raw"],
            "description": "Quality tier: 'visual' (HW CQP default), 'qp0' (zero quantization), or 'raw' (bit-exact BGR24 MKV)."
        },
        "qp": {
            "type": "integer",
            "minimum": 10,
            "maximum": 35,
            "description": "Constant QP for 'visual' tier (lower = higher quality; 14-18 recommended)."
        },
        "codec": {
            "type": "string",
            "enum": ["auto", "hevc", "h264", "av1"],
            "description": "Preferred hardware video codec."
        },
        "container": {
            "type": "string",
            "enum": ["mkv", "mp4"],
            "description": "Output container: crash-safe 'mkv' (default) or fragmented 'mp4'."
        },
        "audio": {
            "type": "string",
            "enum": ["system", "app", "none"],
            "description": "Desktop audio capture: 'system' (all audio), 'app' (target window process only), or 'none'."
        },
        "audio_codec": {
            "type": "string",
            "enum": ["auto", "flac", "pcm", "aac"],
            "description": "Audio codec."
        },
        "mic": {
            "type": "boolean",
            "description": "Record default microphone on a separate audio track."
        },
        "cursor": {
            "type": "boolean",
            "description": "Include mouse cursor (default true)."
        },
        "out": {
            "type": "string",
            "description": "Optional explicit output file path."
        }
    });

    let mut clip_props = record_props.as_object().cloned().unwrap_or_default();
    clip_props.insert(
        "duration_secs".to_string(),
        json!({
            "type": "integer",
            "minimum": 1,
            "maximum": 3600,
            "description": "How many seconds to record before automatically stopping and finalizing."
        }),
    );

    json!([
        {
            "name": "list_sources",
            "description": "List connected monitors, visible Windows application windows, and the currently focused foreground window.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "probe_hardware",
            "description": "Inspect available GPUs and Windows hardware video encoders (AMD AMF, NVIDIA NVENC, Media Foundation).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "start_recording",
            "description": "Start recording a display or window in the background until stop_recording is called. Returns the output file path immediately.",
            "inputSchema": {
                "type": "object",
                "properties": record_props,
                "additionalProperties": false
            }
        },
        {
            "name": "stop_recording",
            "description": "Stop the active recording, flush and finalize the video file, and return the saved path and capture stats.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "record_clip",
            "description": "Record a display or window for a fixed duration (duration_secs), stop automatically, and return the saved file path and stats.",
            "inputSchema": {
                "type": "object",
                "properties": Value::Object(clip_props),
                "required": ["duration_secs"],
                "additionalProperties": false
            }
        },
        {
            "name": "get_status",
            "description": "Check whether JettSR is currently recording and return live FPS, elapsed seconds, dropped frames, encoder backend, RAM usage, and output path.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }
    ])
}

fn handle_tool_call(id: &Value, params: &Value, state: &mut McpState) -> Value {
    if !state.base_config().allow_ai_cli_control {
        return json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{
                    "type": "text",
                    "text": format!(
                        "Error: AI & CLI control is disabled in JettSR (off by default). Open JettSR -> ? -> AI & CLI and turn on 'Allow AI & CLI control', or set allow_ai_cli_control = true in {}.",
                        state.config_path.display()
                    )
                }],
                "isError": true
            }
        });
    }

    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let outcome: Result<Value> = match name {
        "list_sources" => collect_sources().and_then(|v| Ok(serde_json::to_value(v)?)),
        "probe_hardware" => collect_hardware_probe().and_then(|v| Ok(serde_json::to_value(v)?)),
        "start_recording" => tool_start_recording(&args, state),
        "stop_recording" => tool_stop_recording(state),
        "record_clip" => tool_record_clip(&args, state),
        "get_status" => tool_get_status(state),
        other => Err(anyhow::anyhow!("unknown tool: {other}")),
    };

    match outcome {
        Ok(data) => {
            let text = serde_json::to_string_pretty(&data).unwrap_or_else(|_| data.to_string());
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }
            })
        }
        Err(err) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": format!("Error: {err:#}") }],
                "isError": true
            }
        }),
    }
}

fn tool_start_recording(args: &Value, state: &mut McpState) -> Result<Value> {
    if state.active.is_some() {
        anyhow::bail!("already recording; call stop_recording before starting a new session");
    }
    let req: RecordRequest = serde_json::from_value(args.clone())?;
    let base = state.base_config();
    let (cfg, out_path, window_override) = apply_record_request(&base, &req)?;
    let fps_cap = cfg.fps_cap;
    let container = cfg.effective_container().extension().to_string();

    let rec = start_recording(cfg, out_path, window_override, Arc::clone(&state.stats))?;
    let info = StartInfoJson {
        recording: true,
        output_path: rec.output_path().display().to_string(),
        fps_cap,
        container,
    };
    state.active = Some(rec);
    Ok(serde_json::to_value(info)?)
}

fn tool_stop_recording(state: &mut McpState) -> Result<Value> {
    if let Some(rec) = state.active.take() {
        let res = rec.stop()?;
        let snap = state.stats.snapshot();
        state.last_saved = Some(res.output_path.clone());
        return Ok(serde_json::to_value(build_stop_summary(&res, &snap))?);
    }

    // If the user started recording manually in the JettSR GUI/tray, stop it via local IPC.
    if let Ok(Some(resp)) = ipc::try_send_command(&IpcCommand::Stop) {
        match resp {
            IpcResponse::Stopped { data } => return Ok(serde_json::to_value(data)?),
            IpcResponse::Error { message } => anyhow::bail!("{message}"),
            _ => {}
        }
    }

    anyhow::bail!("no active recording to stop")
}

fn tool_record_clip(args: &Value, state: &mut McpState) -> Result<Value> {
    if state.active.is_some() {
        anyhow::bail!("already recording; call stop_recording first");
    }
    let duration_secs = args
        .get("duration_secs")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("duration_secs (1..=3600) is required"))?
        .clamp(1, 3600);

    let req: RecordRequest = serde_json::from_value(args.clone())?;
    let base = state.base_config();
    let (cfg, out_path, window_override) = apply_record_request(&base, &req)?;

    let rec = start_recording(cfg, out_path, window_override, Arc::clone(&state.stats))?;
    std::thread::sleep(Duration::from_secs(duration_secs));
    let res = rec.stop()?;
    let snap = state.stats.snapshot();
    state.last_saved = Some(res.output_path.clone());
    Ok(serde_json::to_value(build_stop_summary(&res, &snap))?)
}

fn tool_get_status(state: &McpState) -> Result<Value> {
    if let Some(ref rec) = state.active {
        let snap = state.stats.snapshot();
        let st = build_status_json(
            true,
            &snap,
            Some(rec.output_path().as_path()),
            state.last_saved.as_deref(),
        );
        return Ok(serde_json::to_value(st)?);
    }

    // Check if an open GUI or tray instance is currently recording.
    if let Ok(Some(IpcResponse::Status { data })) = ipc::try_send_command(&IpcCommand::Status) {
        return Ok(serde_json::to_value(data)?);
    }

    let snap = state.stats.snapshot();
    let st = build_status_json(false, &snap, None, state.last_saved.as_deref());
    Ok(serde_json::to_value(st)?)
}
