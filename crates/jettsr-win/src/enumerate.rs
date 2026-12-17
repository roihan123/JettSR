//! Monitor, visible app window, and hardware encoder enumeration on Windows.

use std::ffi::c_void;
use std::mem::size_of;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::core::{BOOL, GUID, PCWSTR, PWSTR};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW,
    HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFMediaType_Video, MFVideoFormat_AV1, MFVideoFormat_H264,
    MFVideoFormat_HEVC,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetForegroundWindow, GetWindowLongW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    WS_EX_TOOLWINDOW,
};

use crate::runtime::{ComGuard, MfGuard};

#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub index: usize,
    pub device_name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub is_primary: bool,
    pub hmonitor: isize,
}

#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub title: String,
    pub process_name: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub struct HardwareProbeReport {
    pub gpus: Vec<String>,
    pub amf_available: bool,
    pub amf_version: Option<String>,
    pub nvenc_dll_present: bool,
    pub mf_hw_h264: bool,
    pub mf_hw_hevc: bool,
    pub mf_hw_av1: bool,
    pub monitors: Vec<MonitorInfo>,
}

pub fn enumerate_monitors() -> Result<Vec<MonitorInfo>> {
    let mut monitors: Vec<MonitorInfo> = Vec::new();
    unsafe extern "system" fn callback(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<MonitorInfo>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _ as *mut _).as_bool() } {
            let name_len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let device_name = String::from_utf16_lossy(&info.szDevice[..name_len]);

            let mut dm = DEVMODEW::default();
            dm.dmSize = size_of::<DEVMODEW>() as u16;
            let (width, height, refresh_hz) = if unsafe {
                EnumDisplaySettingsW(
                    PCWSTR(info.szDevice.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut dm,
                )
                .as_bool()
            } {
                (dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency)
            } else {
                let r = info.monitorInfo.rcMonitor;
                (
                    (r.right - r.left).unsigned_abs(),
                    (r.bottom - r.top).unsigned_abs(),
                    60,
                )
            };

            let is_primary = (info.monitorInfo.dwFlags & 1) != 0;
            list.push(MonitorInfo {
                index: list.len(),
                device_name,
                width,
                height,
                refresh_hz,
                is_primary,
                hmonitor: hmon.0 as isize,
            });
        }
        BOOL(1)
    }

    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(callback),
            LPARAM(&mut monitors as *mut _ as isize),
        );
    }

    // Put primary monitor first for consistent Monitor 0 UX, then re-index.
    monitors.sort_by_key(|m| !m.is_primary);
    for (idx, m) in monitors.iter_mut().enumerate() {
        m.index = idx;
    }
    Ok(monitors)
}

pub fn enumerate_windows() -> Vec<WindowInfo> {
    let mut windows_list: Vec<WindowInfo> = Vec::new();
    let my_pid = std::process::id();

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<WindowInfo>) };
        if !unsafe { IsWindowVisible(hwnd).as_bool() } {
            return BOOL(1);
        }
        if unsafe { IsIconic(hwnd).as_bool() } {
            return BOOL(1);
        }
        let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return BOOL(1);
        }

        // Skip cloaked UWP / background virtual-desktop windows.
        let mut cloaked: u32 = 0;
        let _ = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut c_void,
                size_of::<u32>() as u32,
            )
        };
        if cloaked != 0 {
            return BOOL(1);
        }

        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if copied <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..copied as usize]);
        if title.trim().is_empty() || title == "Program Manager" {
            return BOOL(1);
        }

        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return BOOL(1);
        }
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width < 64 || height < 64 {
            return BOOL(1);
        }

        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        let process_name = query_process_exe_name(pid).unwrap_or_else(|| format!("pid:{pid}"));

        list.push(WindowInfo {
            hwnd: hwnd.0 as isize,
            pid,
            title,
            process_name,
            width,
            height,
        });
        BOOL(1)
    }

    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut windows_list as *mut _ as isize));
    }
    windows_list.retain(|w| w.pid != my_pid);
    windows_list
}

/// Return the currently focused foreground window (for "Record Active Window" hotkey).
pub fn active_foreground_window() -> Option<WindowInfo> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == std::process::id() {
        return None;
    }
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    let title = if len > 0 {
        let mut buf = vec![0u16; (len + 1) as usize];
        let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
        String::from_utf16_lossy(&buf[..copied.max(0) as usize])
    } else {
        "Active Window".to_string()
    };
    let mut rect = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
    Some(WindowInfo {
        hwnd: hwnd.0 as isize,
        pid,
        title,
        process_name: query_process_exe_name(pid).unwrap_or_else(|| format!("pid:{pid}")),
        width: (rect.right - rect.left).max(64) as u32,
        height: (rect.bottom - rect.top).max(64) as u32,
    })
}

fn query_process_exe_name(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let mut buf = vec![0u16; 512];
    let mut size = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size)
            .is_ok()
    };
    let _ = unsafe { windows::Win32::Foundation::CloseHandle(handle) };
    if !ok {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..size as usize]);
    full.rsplit(['\\', '/']).next().map(|s| s.to_string())
}

pub fn probe_hardware() -> Result<HardwareProbeReport> {
    let _com = ComGuard::init_mta();
    let _mf = MfGuard::startup()?;

    let mut gpus = Vec::new();
    if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
        let mut idx = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                let len = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                let name = String::from_utf16_lossy(&desc.Description[..len]);
                let vram_mb = desc.DedicatedVideoMemory / (1024 * 1024);
                gpus.push(format!("{name} ({vram_mb} MiB VRAM)"));
            }
            idx += 1;
        }
    }

    let (amf_available, amf_version) = match amffi::amf_init() {
        Ok(lib) => match lib.query_version() {
            Ok(v) => {
                let major = (v >> 48) & 0xFFFF;
                let minor = (v >> 32) & 0xFFFF;
                let rel = (v >> 16) & 0xFFFF;
                let build = v & 0xFFFF;
                (true, Some(format!("{major}.{minor}.{rel}.{build}")))
            }
            Err(_) => (true, None),
        },
        Err(_) => (false, None),
    };

    let nvenc_dll_present = unsafe { libloading::Library::new("nvEncodeAPI64.dll") }.is_ok();

    let mf_hw_h264 = has_mf_hw_encoder(MFVideoFormat_H264);
    let mf_hw_hevc = has_mf_hw_encoder(MFVideoFormat_HEVC);
    let mf_hw_av1 = has_mf_hw_encoder(MFVideoFormat_AV1);

    let monitors = enumerate_monitors().context("failed to enumerate monitors")?;

    Ok(HardwareProbeReport {
        gpus,
        amf_available,
        amf_version,
        nvenc_dll_present,
        mf_hw_h264,
        mf_hw_hevc,
        mf_hw_av1,
        monitors,
    })
}

fn has_mf_hw_encoder(subtype: GUID) -> bool {
    let out_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;
    let res = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out_type),
            &mut activates,
            &mut count,
        )
    };
    if res.is_err() || activates.is_null() {
        return false;
    }
    let slice = unsafe { std::slice::from_raw_parts_mut(activates, count as usize) };
    for slot in slice.iter_mut() {
        drop(slot.take());
    }
    unsafe { CoTaskMemFree(Some(activates as *const c_void)) };
    count > 0
}
