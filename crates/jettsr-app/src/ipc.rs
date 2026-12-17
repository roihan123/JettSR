//! Local-only Windows Named Pipe control channel (`\\.\pipe\JettSR-Control-v1`).
//!
//! Only started when the user explicitly enables `allow_ai_cli_control` (off by default).
//! Allows CLI commands (`jettsr start`, `jettsr stop`, `jettsr status`, `jettsr quit`)
//! and MCP clients to control a running JettSR GUI or `--tray` instance with zero network
//! sockets, zero Windows Firewall prompts, and 0% idle CPU.

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::mem::size_of;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, Sender};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    FlushFileBuffers, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessW, DETACHED_PROCESS, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::core::{PCWSTR, PWSTR};

use crate::cli::{RecordRequest, StartInfoJson, StatusJson, StopSummaryJson};

pub const PIPE_NAME: &str = r"\\.\pipe\JettSR-Control-v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcCommand {
    Start { request: RecordRequest },
    Stop,
    Status,
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    Started { data: StartInfoJson },
    Stopped { data: StopSummaryJson },
    Status { data: StatusJson },
    Quitting,
    Error { message: String },
}

pub struct IncomingIpc {
    pub command: IpcCommand,
    pub reply: Sender<IpcResponse>,
}

/// Active local Named Pipe server. Dropping it cleanly wakes and terminates the listener thread
/// so turning AI/CLI control OFF leaves zero open pipes and zero background IPC threads.
pub struct IpcServerHandle {
    pub rx: Receiver<IncomingIpc>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for IpcServerHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Unblock `ConnectNamedPipe` cleanly so the listener thread exits immediately.
        let _ = OpenOptions::new().read(true).write(true).open(PIPE_NAME);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Start a background listener thread serving `PIPE_NAME` for the active GUI or tray loop.
/// Optional `wake` callback runs whenever a command arrives (used by `egui` to repaint immediately).
pub fn spawn_ipc_server(wake: Option<Box<dyn Fn() + Send + Sync>>) -> IpcServerHandle {
    let (tx, rx) = crossbeam_channel::unbounded::<IncomingIpc>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);

    let thread = std::thread::Builder::new()
        .name("jettsr-ipc".to_string())
        .spawn(move || {
            let wide_name: Vec<u16> = PIPE_NAME.encode_utf16().chain(std::iter::once(0)).collect();
            while !stop_bg.load(Ordering::Acquire) {
                let pipe = unsafe {
                    CreateNamedPipeW(
                        PCWSTR(wide_name.as_ptr()),
                        PIPE_ACCESS_DUPLEX,
                        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                        PIPE_UNLIMITED_INSTANCES,
                        65_536,
                        65_536,
                        0,
                        None,
                    )
                };
                if pipe == INVALID_HANDLE_VALUE {
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }

                let connected = unsafe {
                    match ConnectNamedPipe(pipe, None) {
                        Ok(()) => true,
                        Err(err) => err.code() == ERROR_PIPE_CONNECTED.to_hresult(),
                    }
                };

                if stop_bg.load(Ordering::Acquire) {
                    unsafe {
                        let _ = DisconnectNamedPipe(pipe);
                        let _ = CloseHandle(pipe);
                    }
                    break;
                }

                if connected {
                    let response = match read_line_from_pipe(pipe) {
                        Ok(line) if !line.trim().is_empty() => {
                            match serde_json::from_str::<IpcCommand>(line.trim()) {
                                Ok(command) => {
                                    let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
                                    if tx.send(IncomingIpc { command, reply: reply_tx }).is_ok() {
                                        if let Some(ref w) = wake {
                                            w();
                                        }
                                        reply_rx
                                            .recv_timeout(Duration::from_secs(20))
                                            .unwrap_or_else(|_| IpcResponse::Error {
                                                message: "JettSR timed out handling control command"
                                                    .into(),
                                            })
                                    } else {
                                        IpcResponse::Error {
                                            message: "JettSR is shutting down".into(),
                                        }
                                    }
                                }
                                Err(e) => IpcResponse::Error {
                                    message: format!("invalid control command JSON: {e}"),
                                },
                            }
                        }
                        Ok(_) => IpcResponse::Error {
                            message: "empty control request".into(),
                        },
                        Err(e) => IpcResponse::Error {
                            message: format!("failed to read control request: {e}"),
                        },
                    };

                    if let Ok(mut payload) = serde_json::to_string(&response) {
                        payload.push('\n');
                        let _ = write_all_to_pipe(pipe, payload.as_bytes());
                        unsafe {
                            let _ = FlushFileBuffers(pipe);
                        }
                    }
                }

                unsafe {
                    let _ = DisconnectNamedPipe(pipe);
                    let _ = CloseHandle(pipe);
                }
            }
        })
        .expect("failed to spawn JettSR IPC listener thread");

    IpcServerHandle {
        rx,
        stop,
        thread: Some(thread),
    }
}

fn read_line_from_pipe(pipe: windows::Win32::Foundation::HANDLE) -> Result<String> {
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        let mut read = 0u32;
        unsafe {
            ReadFile(pipe, Some(&mut byte), Some(&mut read), None)
                .context("ReadFile on control pipe failed")?;
        }
        if read == 0 || byte[0] == b'\n' {
            break;
        }
        buf.push(byte[0]);
        if buf.len() > 64 * 1024 {
            return Err(anyhow!("control command exceeded 64 KiB limit"));
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn write_all_to_pipe(pipe: windows::Win32::Foundation::HANDLE, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        let mut written = 0u32;
        unsafe {
            WriteFile(pipe, Some(data), Some(&mut written), None)
                .context("WriteFile on control pipe failed")?;
        }
        if written == 0 {
            break;
        }
        data = &data[written as usize..];
    }
    Ok(())
}

/// Send a single command to a running JettSR GUI or tray daemon if one is listening.
pub fn try_send_command(cmd: &IpcCommand) -> Result<Option<IpcResponse>> {
    let file = match OpenOptions::new().read(true).write(true).open(PIPE_NAME) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("failed to connect to running JettSR control pipe"),
    };

    let mut payload = serde_json::to_string(cmd)?;
    payload.push('\n');
    (&file).write_all(payload.as_bytes())?;
    (&file).flush()?;

    let mut reader = BufReader::new(file);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let resp: IpcResponse =
        serde_json::from_str(line.trim()).context("invalid JSON response from JettSR")?;
    Ok(Some(resp))
}

/// Spawn a detached Windows child process with `bInheritHandles = FALSE` so the caller's
/// stdout/stderr pipes are NEVER held open by a long-lived background `--tray` or UI process.
pub fn spawn_detached_no_inherit(exe: &Path, arg: Option<&str>) -> Result<()> {
    let mut cmd_str = format!("\"{}\"", exe.display());
    if let Some(a) = arg {
        cmd_str.push(' ');
        cmd_str.push_str(a);
    }
    let mut cmd_wide: Vec<u16> = cmd_str.encode_utf16().chain(std::iter::once(0)).collect();
    let app_wide: Vec<u16> = exe
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut si = STARTUPINFOW::default();
    si.cb = size_of::<STARTUPINFOW>() as u32;
    let mut pi = PROCESS_INFORMATION::default();

    unsafe {
        CreateProcessW(
            PCWSTR(app_wide.as_ptr()),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false, // CRITICAL: zero handle inheritance so CLI callers get instant EOF!
            DETACHED_PROCESS | CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
        .context("CreateProcessW failed spawning detached JettSR process")?;
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(())
}

/// Send a command to a running JettSR instance, auto-starting a lightweight `--tray` daemon
/// (0% GPU, ~10 MiB RAM) first if none is currently running.
pub fn send_command_or_spawn_daemon(cmd: &IpcCommand) -> Result<IpcResponse> {
    if let Some(resp) = try_send_command(cmd)? {
        return Ok(resp);
    }

    let exe = std::env::current_exe().context("cannot resolve jettsr executable path")?;
    spawn_detached_no_inherit(&exe, Some("--tray"))
        .context("failed to start background JettSR tray daemon")?;

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(60));
        if let Ok(Some(resp)) = try_send_command(cmd) {
            return Ok(resp);
        }
    }

    Err(anyhow!(
        "started JettSR background daemon but its control pipe did not become ready in time"
    ))
}
