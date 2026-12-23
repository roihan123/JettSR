<p align="center">
  <img src="assets/jettsr_icon.png" alt="JettSR Icon" width="112" />
</p>

<h1 align="center">JettSR</h1>

<p align="center">
  Lightweight, zero-copy, crash-safe local Windows 10/11 screen and window recorder written in Rust.
</p>

<p align="center">
  <strong><a href="https://github.com/roihan123/JettSR/releases/latest">Download JettSR v0.2.0 for Windows (x64)</a></strong>
</p>

<p align="center">
  <img src="assets/screenshot.png" alt="JettSR Native UI" width="460" />
</p>

---

## Architecture & Highlights

- **100% Zero-Copy GPU Video Pipeline:** `Windows.Graphics.Capture` -> Cached Hardware `ID3D11VideoProcessor` (`BGRA -> NV12`, aspect-preserving on window resize, 1:1 crop on odd dimensions) -> Direct driver-loaded hardware encoders (**AMD AMF** via `amfrt64.dll`, **NVIDIA NVENC** detection, **Async Media Foundation HW MFT** universal fallback). Zero bundled FFmpeg DLLs; single native Windows GUI executable (no background terminal window).
- **Anti-1-FPS iGPU Defenses:** Explicitly disables Windows 11 EcoQoS background power throttling (`SetProcessInformation`), registers capture/encode/audio threads with Windows MMCSS (`"Capture"` / `"Pro Audio"`, no Admin needed), requests `IDXGIDevice::SetGPUThreadPriority(+7)` when elevated, and halts UI GPU rendering completely when hidden to tray.
- **100.0% Stable CFR & Uncapped Game-FPS Modes:** Precision high-resolution waitable-timer CFR scheduler reuses the last converted VRAM NV12 surface on static ticks (zero duplicate color conversion, locked frame cadence, zero VFR editor desync) or runs uncapped (`fps = 0`) to capture 100% of game frames as presented.
- **Three Quality Tiers:**
  - **Visually Lossless (Default):** Hardware HEVC / H.264 Constant QP (`CQP 16`, 0 B-frames, IDR-aligned headers).
  - **Hardware `QP=0`:** Zero-quantization hardware encoding.
  - **Bit-Exact Raw BGR24 (`BI_RGB` MKV):** 100% bit-exact pixels via a 3-slot D3D11 staging ring buffer with resize-safe `CopySubresourceRegion` and 4-pixel word-packed BGR24 conversion.
- **Zero-Dependency Crash-Safe Containers:** Custom streaming EBML/Matroska (`.mkv`) with keyframe `Cues` and custom exact-`tfdt` Fragmented MP4 (`.mp4`). Both survive abrupt process termination mid-recording.
- **Drift-Free Continuous QPC Audio:** WASAPI system loopback, per-application process tree loopback (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`), and optional separate microphone track (PCM, pure-Rust lossless FLAC, or Windows built-in AAC-LC).
- **Optional AI (MCP) & CLI Control (Off by Default):** Built-in stdio **Model Context Protocol (MCP)** server (`jettsr --mcp`) and local-only Named Pipe CLI (`start`, `stop`, `status`, `record`, `sources`) so AI assistants (Claude, Cursor, Antigravity, Windsurf, or any shell agent) can record on demand once you turn on **Allow AI & CLI control** in `? -> AI & CLI`. Zero background pipes or threads when off.

---

## Verified Benchmarks & Proven Hardware Floor

Measured via [`bench.py`](bench.py) on **Windows 11 Pro (Build 26200)**, **AMD Ryzen 5 6600H / Radeon 660M iGPU (VCN 3.1)**, `1920x1080 @ 100 Hz` primary display, verified end-to-end with `ffprobe` and `ffmpeg -v error`:

| Workload (`1920x1080`) | Real FPS Delivery | Frame P50 / P99 / Max | Avg Submit/Encode | Total CPU | Peak RAM | Dropped | A/V Sync | Decode Errors |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **100 Hz HEVC MKV + FLAC** | **100.0 / 100 (100.0%)** | 10.0 / 10.0 / 10.0 ms | 0.39 ms | **0.73%** | 66.2 MiB | **0** | 80 ms | **0** |
| **60 FPS on 100 Hz Monitor** | **60.0 / 60 (100.0%)** | 17.0 / 17.0 / 17.0 ms | 0.38 ms | **0.48%** | 66.2 MiB | **0** | 32 ms | **0** |
| **100 Hz HW `QP=0` MKV + PCM** | **100.0 / 100 (100.0%)** | 10.0 / 10.0 / 10.0 ms | 0.31 ms | **0.68%** | 65.8 MiB | **0** | 11 ms | **0** |
| **100 Hz H.264 fMP4 + AAC** | **100.0 / 100 (100.0%)** | 10.0 / 10.0 / 10.0 ms | 0.26 ms | **0.73%** | 78.5 MiB | **0** | 32 ms | **0** |
| **Bit-Exact Raw BGR24 60 FPS** | **60.0 / 60 (100.0%)** | 17.0 / 17.0 / 17.0 ms | 2.26 ms | **2.34%** | 70.3 MiB | **0** | 12 ms | **0** |
| **Static Screen 60 FPS CFR** | **60.0 / 60 (100.0%)** | 17.0 / 17.0 / 17.0 ms | 0.20 ms | **0.79%** | 66.3 MiB | **0** | 24 ms | **0** |

### Silicon Hardware Floor (`jettsr --bench-floor`)

- **CPU Core NAL + MKV Mux Floor:** `3.52 us/frame` (**283,728 FPS** ceiling)
- **D3D11 Hardware VideoProcessor (`BGRA -> NV12`, 1080p):** `0.030 ms/frame` (**33,467 FPS** ceiling)
- **Radeon 660M VCN 3.1 Silicon Ceiling (500/500 1080p frames):** `2.909 ms/frame` (**344 FPS** max HEVC) / `2.636 ms/frame` (**379 FPS** max H.264)
- **OS/Driver RAM Floor:** Idle pure-tray `9.9 MiB` -> `+D3D11` `36.3 MiB` -> `+VideoProcessor` `40.4 MiB` -> Live 1080p AMF+WGC recording `~66 MiB`

---

## Build & Run

```powershell
# Build optimized release binary
cargo build --release --workspace

# Launch compact native UI + system tray + global hotkeys
.\target\release\jettsr.exe

# Pure Win32 tray daemon (0% GPU, ~10 MiB idle RAM)
.\target\release\jettsr.exe --tray

# Probe local GPUs, Direct AMF, Media Foundation HW MFTs, monitors, and windows
.\target\release\jettsr.exe --probe

# Prove local CPU / D3D11 / VCN hardware floor
.\target\release\jettsr.exe --bench-floor

# Run full automated benchmark + ffprobe/ffmpeg verification suite
python bench.py
```

### Default Global Hotkeys

- `Ctrl + Shift + R` — Start / Stop recording configured display or window
- `Ctrl + Shift + W` — Record the currently focused application window
- `F1` / `?` — Open the in-app Help menu (`Shortcuts`, `Guide`, and `AI & CLI`)

---

## AI (MCP) & CLI Control (Off by Default)

External AI and CLI recording control is **disabled by default** (zero background pipe, zero extra threads). To enable it, open **JettSR -> `?` -> `AI & CLI`** and toggle **Allow AI & CLI control** on (or set `allow_ai_cli_control = true` in `%LOCALAPPDATA%\JettSR\config.toml`).

### MCP Server (`jettsr --mcp`)

Click **Copy MCP JSON** inside `? -> AI & CLI`, or run `jettsr mcp-config` to print the exact config block for Claude Desktop, Claude Code, Cursor, Antigravity, or Windsurf:

```json
{
  "mcpServers": {
    "jettsr": {
      "command": "C:\\path\\to\\JettSR.exe",
      "args": ["--mcp"]
    }
  }
}
```

Exposed MCP tools: `list_sources`, `probe_hardware`, `start_recording`, `stop_recording`, `record_clip`, `get_status`.

### CLI Commands (Scripts & Shell Agents)

```powershell
# List monitors, open windows, and the currently focused window
jettsr sources --json

# Start/stop recording in the background (reuses open UI or spawns 0%-GPU --tray)
jettsr start --window Chrome --fps 60 --json
jettsr status --json
jettsr stop --json

# Record a timed clip and exit
jettsr record --seconds 15 --active-window --json
```

---

## License

Copyright (c) 2026 [roihan123](https://github.com/roihan123).

JettSR is licensed under a **[Non-Commercial License](LICENSE)** — free to use, edit, fork, and share with credit to **roihan123**. You are welcome to use JettSR to record any content (including monetized YouTube videos, streams, or tutorials), but **selling, reselling, paywalling, or bundling JettSR (or modified builds of it) in a paid product is not permitted** without prior written permission (see [`LICENSE`](LICENSE)).

