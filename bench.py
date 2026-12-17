"""
JettSR End-to-End Performance, Stability, Resolution, Audio & Floor Benchmark Harness.

Measures BEFORE and AFTER on the exact same workloads:
- Real 100 Hz DWM-driven primary monitor capture (HEVC MKV+FLAC, 60fps-on-100Hz pacing, QP=0, H.264 fMP4+AAC, Raw BGR24)
- Static desktop stability test (verifies stable target FPS vs VFR stall)
- Exact CPU% via Win32 GetProcessTimes, Peak RAM (MiB), Avg Encode ms, Dropped frames
- Exact ffprobe frame-interval stability (real FPS, P50/P95/P99 ms, max gap ms), resolution, A/V sync delta (ms)
- Full ffmpeg zero-error decode verification
"""

import argparse
import ctypes
from ctypes import wintypes
import json
import os
import re
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

EXE = Path(r"C:\Users\kiagu\JettSR\target\release\jettsr.exe")
ROOT = Path(r"C:\Users\kiagu\JettSR")


# ---------------------------------------------------------------------------
# High-rate Win32 DWM Frame Driver (forces 100% native monitor refresh rate!)
# ---------------------------------------------------------------------------

class DwmFrameDriver:
    """Spawns a lightweight Win32 window repainted continuously so DWM composites at 100% refresh Hz."""

    def __init__(self):
        self._stop = threading.Event()
        self._ready = threading.Event()
        self._thread = None

    def start(self):
        self._stop.clear()
        self._ready.clear()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()
        self._ready.wait(timeout=3.0)
        time.sleep(0.15)

    def stop(self):
        self._stop.set()
        if self._thread:
            self._thread.join(timeout=2.0)
            self._thread = None

    def _run(self):
        user32 = ctypes.windll.user32
        gdi32 = ctypes.windll.gdi32
        kernel32 = ctypes.windll.kernel32
        winmm = ctypes.windll.winmm
        winmm.timeBeginPeriod(1)

        WNDPROCTYPE = ctypes.WINFUNCTYPE(
            ctypes.c_ssize_t, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM
        )

        class WNDCLASSEXW(ctypes.Structure):
            _fields_ = [
                ("cbSize", wintypes.UINT),
                ("style", wintypes.UINT),
                ("lpfnWndProc", WNDPROCTYPE),
                ("cbClsExtra", ctypes.c_int),
                ("cbWndExtra", ctypes.c_int),
                ("hInstance", wintypes.HINSTANCE),
                ("hIcon", wintypes.HICON),
                ("hCursor", wintypes.HANDLE),
                ("hbrBackground", wintypes.HBRUSH),
                ("lpszMenuName", wintypes.LPCWSTR),
                ("lpszClassName", wintypes.LPCWSTR),
                ("hIconSm", wintypes.HICON),
            ]

        class PAINTSTRUCT(ctypes.Structure):
            _fields_ = [
                ("hdc", wintypes.HDC),
                ("fErase", wintypes.BOOL),
                ("rcPaint", wintypes.RECT),
                ("fRestore", wintypes.BOOL),
                ("fIncUpdate", wintypes.BOOL),
                ("rgbReserved", ctypes.c_byte * 32),
            ]

        user32.DefWindowProcW.argtypes = [
            wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM
        ]
        user32.DefWindowProcW.restype = ctypes.c_ssize_t

        frame_counter = [0]

        def wnd_proc(hwnd, msg, wparam, lparam):
            if msg == 0x000F:  # WM_PAINT
                ps = PAINTSTRUCT()
                hdc = user32.BeginPaint(hwnd, ctypes.byref(ps))
                n = frame_counter[0]
                # Paint a moving high-contrast bar so every single DWM frame has real visual motion
                r = (n * 7) % 256
                g = (n * 13 + 80) % 256
                b = (n * 19 + 160) % 256
                brush = gdi32.CreateSolidBrush(r | (g << 8) | (b << 16))
                rect = wintypes.RECT(0, 0, 240, 80)
                user32.FillRect(hdc, ctypes.byref(rect), brush)
                gdi32.DeleteObject(brush)

                bar_x = (n * 5) % 200
                bar_brush = gdi32.CreateSolidBrush(0x00FFFFFF)
                bar_rect = wintypes.RECT(bar_x, 10, bar_x + 30, 70)
                user32.FillRect(hdc, ctypes.byref(bar_rect), bar_brush)
                gdi32.DeleteObject(bar_brush)

                user32.EndPaint(hwnd, ctypes.byref(ps))
                return 0
            return user32.DefWindowProcW(hwnd, msg, wparam, lparam)

        proc = WNDPROCTYPE(wnd_proc)
        hinst = kernel32.GetModuleHandleW(None)
        cls_name = f"JettSRBenchDriver_{os.getpid()}_{id(self)}"

        wc = WNDCLASSEXW()
        wc.cbSize = ctypes.sizeof(WNDCLASSEXW)
        wc.lpfnWndProc = proc
        wc.hInstance = hinst
        wc.lpszClassName = cls_name
        user32.RegisterClassExW(ctypes.byref(wc))

        # WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW
        hwnd = user32.CreateWindowExW(
            0x08000088,
            cls_name,
            "JettSR Bench Motion Driver",
            0x90000000,  # WS_POPUP | WS_VISIBLE
            20,
            20,
            240,
            80,
            None,
            None,
            hinst,
            None,
        )
        self._ready.set()

        msg = wintypes.MSG()
        while not self._stop.is_set():
            frame_counter[0] += 1
            user32.InvalidateRect(hwnd, None, False)
            user32.UpdateWindow(hwnd)
            while user32.PeekMessageW(ctypes.byref(msg), hwnd, 0, 0, 1):
                user32.TranslateMessage(ctypes.byref(msg))
                user32.DispatchMessageW(ctypes.byref(msg))
            time.sleep(0.004)  # ~250 repaints/sec -> saturates 100Hz / 120Hz / 144Hz DWM cleanly

        user32.DestroyWindow(hwnd)
        user32.UnregisterClassW(cls_name, hinst)
        winmm.timeEndPeriod(1)


# ---------------------------------------------------------------------------
# Process CPU & Output Measurement
# ---------------------------------------------------------------------------

def get_process_cpu_seconds(handle) -> float:
    creation = wintypes.FILETIME()
    exit_t = wintypes.FILETIME()
    kernel = wintypes.FILETIME()
    user = wintypes.FILETIME()
    ok = ctypes.windll.kernel32.GetProcessTimes(
        handle,
        ctypes.byref(creation),
        ctypes.byref(exit_t),
        ctypes.byref(kernel),
        ctypes.byref(user),
    )
    if not ok:
        return 0.0
    k = (kernel.dwHighDateTime << 32) | kernel.dwLowDateTime
    u = (user.dwHighDateTime << 32) | user.dwLowDateTime
    return (k + u) / 10_000_000.0


def analyze_media_file(path: Path, expected_fps: float) -> dict:
    # 1. Streams & format metadata
    probe = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            str(path),
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    info = json.loads(probe.stdout) if probe.returncode == 0 and probe.stdout.strip() else {}
    streams = info.get("streams", [])
    v_stream = next((s for s in streams if s.get("codec_type") == "video"), {})
    a_stream = next((s for s in streams if s.get("codec_type") == "audio"), {})

    # 2. Exact video packet timestamps
    vp = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time,dts_time",
            "-of",
            "csv=p=0",
            str(path),
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    v_pts = []
    for line in vp.stdout.splitlines():
        parts = line.strip().split(",")
        if parts and parts[0] not in ("", "N/A"):
            try:
                v_pts.append(float(parts[0]))
            except ValueError:
                pass

    # 3. Exact audio packet timestamps
    ap = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
            str(path),
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    a_pts = []
    for line in ap.stdout.splitlines():
        s = line.strip().split(",")[0]
        if s not in ("", "N/A"):
            try:
                a_pts.append(float(s))
            except ValueError:
                pass

    deltas_ms = []
    non_monotonic = 0
    for i in range(1, len(v_pts)):
        d = (v_pts[i] - v_pts[i - 1]) * 1000.0
        if d <= 0:
            non_monotonic += 1
        else:
            deltas_ms.append(d)

    v_dur = (v_pts[-1] - v_pts[0]) if len(v_pts) >= 2 else 0.0
    a_dur = (a_pts[-1] - a_pts[0]) if len(a_pts) >= 2 else 0.0
    real_fps = ((len(v_pts) - 1) / v_dur) if v_dur > 0.05 else 0.0
    fps_pct = (real_fps / expected_fps * 100.0) if expected_fps > 0 else 0.0
    av_sync_diff_ms = abs(v_dur - a_dur) * 1000.0 if (v_dur > 0 and a_dur > 0) else -1.0

    deltas_sorted = sorted(deltas_ms)
    p50 = statistics.median(deltas_sorted) if deltas_sorted else 0.0
    p95 = deltas_sorted[int(len(deltas_sorted) * 0.95)] if deltas_sorted else 0.0
    p99 = deltas_sorted[int(len(deltas_sorted) * 0.99)] if deltas_sorted else 0.0
    max_gap = max(deltas_sorted) if deltas_sorted else 0.0

    # 4. Full decode verification (zero errors)
    dec = subprocess.run(
        ["ffmpeg", "-v", "error", "-i", str(path), "-map", "0:v:0", "-map", "0:a?", "-f", "null", "-"],
        capture_output=True,
        text=True,
        check=False,
    )
    decode_warnings = len([ln for ln in dec.stderr.splitlines() if ln.strip()])

    return {
        "width": v_stream.get("width", 0),
        "height": v_stream.get("height", 0),
        "video_codec": v_stream.get("codec_name", ""),
        "audio_codec": a_stream.get("codec_name", ""),
        "audio_rate": int(a_stream.get("sample_rate", 0) or 0),
        "video_frames": len(v_pts),
        "audio_packets_probed": len(a_pts),
        "video_dur_s": round(v_dur, 3),
        "audio_dur_s": round(a_dur, 3),
        "av_sync_diff_ms": round(av_sync_diff_ms, 1),
        "real_fps": round(real_fps, 2),
        "target_fps": expected_fps,
        "fps_delivery_pct": round(fps_pct, 1),
        "p50_ms": round(p50, 2),
        "p95_ms": round(p95, 2),
        "p99_ms": round(p99, 2),
        "max_gap_ms": round(max_gap, 2),
        "non_monotonic_pts": non_monotonic,
        "decode_exit": dec.returncode,
        "decode_stderr_lines": decode_warnings,
    }


def run_workload(name: str, args: list[str], expected_fps: float, animate: bool) -> dict:
    tmp_dir = Path(tempfile.gettempdir()) / "jettsr_bench_py"
    tmp_dir.mkdir(parents=True, exist_ok=True)
    ext = "mp4" if ("mp4" in args or "fmp4" in args) else "mkv"
    out_file = tmp_dir / f"{name}.{ext}"
    if out_file.exists():
        out_file.unlink()

    driver = DwmFrameDriver() if animate else None
    if driver:
        driver.start()

    cmd = [str(EXE), "--bench"] + args + ["--out", str(out_file)]
    t0 = time.perf_counter()
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    stdout, _ = proc.communicate()
    wall_s = time.perf_counter() - t0
    cpu_s = get_process_cpu_seconds(proc._handle)

    if driver:
        driver.stop()

    cores = os.cpu_count() or 1
    cpu_pct_total = (cpu_s / max(wall_s, 0.001)) * 100.0 / cores
    cpu_pct_one_core = (cpu_s / max(wall_s, 0.001)) * 100.0

    def parse_float(pattern: str) -> float:
        m = re.search(pattern, stdout)
        return float(m.group(1)) if m else -1.0

    def parse_int(pattern: str) -> int:
        m = re.search(pattern, stdout)
        return int(m.group(1)) if m else -1

    def parse_str(pattern: str) -> str:
        m = re.search(pattern, stdout)
        return m.group(1).strip() if m else ""

    media = analyze_media_file(out_file, expected_fps) if out_file.exists() else {}
    file_mb = out_file.stat().st_size / (1024 * 1024) if out_file.exists() else 0.0
    if out_file.exists():
        try:
            out_file.unlink()
        except OSError:
            pass

    return {
        "name": name,
        "exit_code": proc.returncode,
        "wall_s": round(wall_s, 2),
        "cpu_total_pct": round(cpu_pct_total, 2),
        "cpu_one_core_pct": round(cpu_pct_one_core, 2),
        "backend": parse_str(r"Backend:\s+(.+)"),
        "avg_encode_ms": parse_float(r"Avg Encode Time:\s+([\d.]+)\s+ms"),
        "dropped_frames": parse_int(r"Dropped Frames:\s+(\d+)"),
        "idle_ram_mib": parse_float(r"idle RAM before start:\s+([\d.]+)\s+MiB"),
        "peak_ram_mib": parse_float(r"Peak Working Set:\s+([\d.]+)\s+MiB"),
        "file_mb": round(file_mb, 2),
        "media": media,
    }


def run_unit_tests() -> bool:
    res = subprocess.run(
        ["cargo", "test", "--workspace"],
        cwd=str(ROOT),
        capture_output=True,
        text=True,
        check=False,
    )
    ok = res.returncode == 0
    print(f"[cargo test --workspace] {'PASS' if ok else 'FAIL'}")
    if not ok:
        print(res.stdout)
        print(res.stderr)
    return ok


def run_all_benchmarks() -> dict:
    workloads = [
        ("W1_100hz_hevc_mkv_flac", ["4", "--fps", "100", "--codec", "hevc", "--container", "mkv"], 100.0, True),
        ("W2_60fps_on_100hz_pacing", ["4", "--fps", "60", "--codec", "hevc", "--container", "mkv"], 60.0, True),
        ("W3_100hz_qp0_lossless_mkv", ["3", "--fps", "100", "--tier", "qp0", "--codec", "hevc", "--container", "mkv", "--audio-codec", "pcm"], 100.0, True),
        ("W4_100hz_h264_fmp4_aac", ["4", "--fps", "100", "--codec", "h264", "--container", "mp4"], 100.0, True),
        ("W5_raw_bgr24_60fps_mkv", ["2", "--fps", "60", "--tier", "raw", "--container", "mkv", "--audio-codec", "pcm"], 60.0, True),
        ("W6_static_screen_60fps_cfr", ["3", "--fps", "60", "--codec", "hevc", "--container", "mkv"], 60.0, False),
    ]

    results = {
        "binary_size_mib": round(EXE.stat().st_size / (1024 * 1024), 2),
        "workloads": [],
    }
    for name, args, target_fps, animate in workloads:
        print(f"Running {name} (target={target_fps} FPS, animate={animate})...", flush=True)
        r = run_workload(name, args, target_fps, animate)
        m = r["media"]
        print(
            f"  -> {m.get('width',0)}x{m.get('height',0)} | real={m.get('real_fps',0):.1f}/{target_fps:.0f} FPS ({m.get('fps_delivery_pct',0):.1f}%) "
            f"| P50={m.get('p50_ms',0):.1f}ms P99={m.get('p99_ms',0):.1f}ms maxGap={m.get('max_gap_ms',0):.1f}ms "
            f"| enc={r['avg_encode_ms']:.2f}ms | CPU={r['cpu_total_pct']:.2f}% | RAM={r['peak_ram_mib']:.1f} MiB "
            f"| drop={r['dropped_frames']} | AVsync={m.get('av_sync_diff_ms',-1):.0f}ms | decErr={m.get('decode_stderr_lines',-1)}",
            flush=True,
        )
        results["workloads"].append(r)

    # Optional silicon-floor benchmark if supported by binary
    probe_help = subprocess.run([str(EXE), "--help"], capture_output=True, text=True, check=False).stdout
    if "--bench-floor" in probe_help:
        print("Running Silicon Hardware Floor micro-benchmark (--bench-floor)...", flush=True)
        fl = subprocess.run([str(EXE), "--bench-floor"], capture_output=True, text=True, check=False)
        print(fl.stdout)
        results["silicon_floor_raw"] = fl.stdout

    return results


def compare_reports(before_path: Path, after_path: Path):
    before = json.loads(before_path.read_text())
    after = json.loads(after_path.read_text())
    print("\n================ BEFORE vs AFTER ================")
    print(f"Binary size: {before['binary_size_mib']:.2f} MiB -> {after['binary_size_mib']:.2f} MiB")
    b_map = {w["name"]: w for w in before["workloads"]}
    for aw in after["workloads"]:
        bw = b_map.get(aw["name"])
        if not bw:
            continue
        bm, am = bw["media"], aw["media"]
        enc_x = (bw["avg_encode_ms"] / aw["avg_encode_ms"]) if aw["avg_encode_ms"] > 0 else 0.0
        cpu_x = (bw["cpu_total_pct"] / aw["cpu_total_pct"]) if aw["cpu_total_pct"] > 0 else 0.0
        ram_diff = aw["peak_ram_mib"] - bw["peak_ram_mib"]
        print(f"\n[{aw['name']}]")
        print(f"  FPS Delivery:  {bm.get('real_fps',0):5.1f} ({bm.get('fps_delivery_pct',0):5.1f}%) -> {am.get('real_fps',0):5.1f} ({am.get('fps_delivery_pct',0):5.1f}%)")
        print(f"  Frame P99/Max: {bm.get('p99_ms',0):5.1f}/{bm.get('max_gap_ms',0):5.1f}ms -> {am.get('p99_ms',0):5.1f}/{am.get('max_gap_ms',0):5.1f}ms")
        print(f"  Encode Time:   {bw['avg_encode_ms']:5.2f}ms -> {aw['avg_encode_ms']:5.2f}ms  ({enc_x:.2f}x faster)")
        print(f"  CPU Usage:     {bw['cpu_total_pct']:5.2f}% -> {aw['cpu_total_pct']:5.2f}%  ({cpu_x:.2f}x lower)")
        print(f"  Peak RAM:      {bw['peak_ram_mib']:5.1f} MiB -> {aw['peak_ram_mib']:5.1f} MiB ({ram_diff:+.1f} MiB)")
        print(f"  A/V Sync Diff: {bm.get('av_sync_diff_ms',-1):5.1f}ms -> {am.get('av_sync_diff_ms',-1):5.1f}ms")
        print(f"  Decode Warn:   {bm.get('decode_stderr_lines',-1)} -> {am.get('decode_stderr_lines',-1)}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--save", choices=["before", "after"], help="Save JSON snapshot")
    parser.add_argument("--compare", action="store_true", help="Compare bench_before.json vs bench_after.json")
    parser.add_argument("--skip-tests", action="store_true")
    args = parser.parse_args()

    if not args.skip_tests:
        if not run_unit_tests():
            sys.exit(1)

    res = run_all_benchmarks()
    if args.save:
        out = ROOT / f"bench_{args.save}.json"
        out.write_text(json.dumps(res, indent=2))
        print(f"\nSaved {out}")

    if args.compare:
        b = ROOT / "bench_before.json"
        a = ROOT / "bench_after.json"
        if b.exists() and a.exists():
            compare_reports(b, a)


if __name__ == "__main__":
    main()
