//! Windows process & thread runtime guards: COM, Media Foundation, QPC clock,
//! anti-EcoQoS power throttling opt-out, MMCSS Capture/Audio priority, and memory queries.

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::OnceLock;

use anyhow::Result;
use jettsr_core::clock::MasterClock;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::Media::MediaFoundation::{MFSTARTUP_NOSOCKET, MFStartup, MF_VERSION};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, GetCurrentProcess,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    SetWaitableTimer, TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::core::{HSTRING, Interface, PCWSTR};

static QPC_FREQ: OnceLock<i64> = OnceLock::new();

pub fn qpc_frequency() -> i64 {
    *QPC_FREQ.get_or_init(|| {
        let mut freq = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
        }
        freq.max(1)
    })
}

/// Current hardware monotonic QPC timestamp converted to 100-nanosecond ticks.
pub fn qpc_now_100ns() -> i64 {
    let mut ticks = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut ticks);
    }
    MasterClock::qpc_ticks_to_100ns(ticks, qpc_frequency())
}

/// Opt out of Windows 11 Efficiency Mode / EcoQoS background power throttling.
///
/// Works WITHOUT Administrator privileges and prevents Windows 11 from crushing
/// recording threads down to 1 FPS when the recorder loses window focus to a game.
pub fn disable_power_throttling() -> bool {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0, // 0 = explicitly disable execution speed throttling
    };
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const _ as *const c_void,
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
        .is_ok()
    }
}

/// Attempt to raise the D3D11 GPU scheduling priority to maximum (+7).
/// Succeeds when running elevated; returns `false` gracefully when unprivileged.
pub fn try_boost_gpu_priority(device: &ID3D11Device) -> bool {
    let Ok(dxgi) = device.cast::<IDXGIDevice>() else {
        return false;
    };
    unsafe { dxgi.SetGPUThreadPriority(7).is_ok() }
}

/// Current process working-set RAM usage in MiB.
pub fn query_working_set_mb() -> f64 {
    let mut pmc = PROCESS_MEMORY_COUNTERS::default();
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc,
            size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
        .as_bool()
    };
    if ok {
        pmc.WorkingSetSize as f64 / (1024.0 * 1024.0)
    } else {
        0.0
    }
}

/// RAII guard registering the current thread with Windows MMCSS (e.g., `"Capture"` or `"Pro Audio"`).
/// Works WITHOUT Administrator privileges.
pub struct MmcssGuard {
    handle: Option<HANDLE>,
}

impl MmcssGuard {
    pub fn enter(task_name: &str) -> Self {
        let mut task_index = 0u32;
        let name = HSTRING::from(task_name);
        let handle = unsafe { AvSetMmThreadCharacteristicsW(&name, &mut task_index).ok() };
        Self { handle }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
        }
    }
}

/// RAII COM multi-threaded apartment guard for worker threads.
pub struct ComGuard {
    initialized: bool,
}

impl ComGuard {
    pub fn init_mta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            initialized: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe { CoUninitialize() };
        }
    }
}

static MF_INIT: OnceLock<Result<(), String>> = OnceLock::new();

/// Process-lifetime Media Foundation startup guard.
///
/// Repeatedly cycling `MFStartup`/`MFShutdown` in the same process can race with
/// asynchronous Media Foundation work-queue teardown on subsequent recordings, so
/// MF is initialized once per process and kept active until process exit.
pub struct MfGuard;

impl MfGuard {
    pub fn startup() -> Result<Self> {
        let res = MF_INIT.get_or_init(|| {
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(|e| format!("{e}"))
        });
        match res {
            Ok(()) => Ok(Self),
            Err(e) => Err(anyhow::anyhow!("MFStartup failed: {e}")),
        }
    }
}

/// RAII 1ms Windows multimedia timer resolution guard.
pub struct HighResTimerGuard;

impl HighResTimerGuard {
    pub fn enter() -> Self {
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}

/// High-resolution waitable timer (~0.5ms wake precision, ~0% CPU sleep) for exact CFR pacing.
pub struct HighResWaitTimer {
    handle: Option<HANDLE>,
}

impl HighResWaitTimer {
    pub fn new() -> Self {
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .ok()
        };
        Self { handle }
    }

    /// Sleep cleanly until `target_qpc_100ns` using high-res OS timer + brief final QPC settle.
    pub fn wait_until_100ns(&self, target_qpc_100ns: i64) {
        let now = qpc_now_100ns();
        let remaining = target_qpc_100ns - now;
        if remaining <= 0 {
            return;
        }
        // Leave ~0.4ms for wake jitter, then briefly yield to hit sub-0.2ms frame timing accuracy.
        let sleep_100ns = remaining - 4_000;
        if sleep_100ns > 2_000 {
            if let Some(h) = self.handle {
                let due = -sleep_100ns; // negative = relative 100ns ticks
                unsafe {
                    if SetWaitableTimer(h, &due, 0, None, None, false).is_ok() {
                        let _ = WaitForSingleObject(h, 500);
                    }
                }
            } else {
                std::thread::sleep(std::time::Duration::from_nanos(
                    (sleep_100ns as u64) * 100,
                ));
            }
        }
        while qpc_now_100ns() < target_qpc_100ns {
            std::hint::spin_loop();
        }
    }
}

impl Drop for HighResWaitTimer {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}
