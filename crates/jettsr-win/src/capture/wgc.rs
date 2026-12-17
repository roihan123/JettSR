//! Deep Windows.Graphics.Capture (WGC) module supporting both monitors (`HMONITOR`)
//! and individual application windows (`HWND`) with zero-copy `ID3D11Texture2D` delivery.
//!
//! Delivery modes:
//! - `LatestMailbox` (used when `fps_cap > 0` CFR): zero-latency 1-slot atomic mailbox so WGC
//!   never stalls and the CFR scheduler always grabs the freshest rendered frame.
//! - `FifoStream` (used when `fps_cap == 0` uncapped): bounded 3-slot channel delivering 100% of
//!   presented game/DWM frames with exact QPC timestamps.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender, TrySendError};
use jettsr_core::stats::AtomicStats;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface};

use crate::runtime::MmcssGuard;

const WGC_POOL_BUFFERS: i32 = 3;

#[derive(Debug, Clone, Copy)]
pub enum WgcTarget {
    Monitor(isize),
    Window(isize),
}

/// A captured GPU surface still residing inside WGC's D3D11 VRAM frame pool.
/// Dropping `CapturedFrame` returns the slot to WGC's frame pool immediately.
pub struct CapturedFrame {
    pub _pool_frame: Direct3D11CaptureFrame,
    pub texture: ID3D11Texture2D,
    /// Hardware monotonic timestamp in 100-ns QPC ticks (`SystemRelativeTime`).
    pub qpc_100ns: i64,
    pub width: u32,
    pub height: u32,
    pub seq: u64,
}

unsafe impl Send for CapturedFrame {}

struct SendDirect3DDevice(IDirect3DDevice);
unsafe impl Send for SendDirect3DDevice {}
impl SendDirect3DDevice {
    fn get(&self) -> &IDirect3DDevice {
        &self.0
    }
}

/// 1-slot lock-free-friendly mailbox holding the freshest WGC frame for exact CFR pacing.
pub struct LatestFrameMailbox {
    slot: Mutex<Option<CapturedFrame>>,
    ready_cv: Condvar,
    seq: AtomicU64,
}

impl LatestFrameMailbox {
    fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            ready_cv: Condvar::new(),
            seq: AtomicU64::new(0),
        }
    }

    fn store(&self, mut frame: CapturedFrame) {
        let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        frame.seq = seq;
        if let Ok(mut guard) = self.slot.lock() {
            // Drop any unconsumed older frame immediately to return its WGC pool slot.
            *guard = Some(frame);
            if seq == 1 {
                self.ready_cv.notify_all();
            }
        }
    }

    /// Take the latest frame if a new one arrived since the last take; otherwise returns `None`.
    pub fn take_latest(&self) -> Option<CapturedFrame> {
        self.slot.lock().ok().and_then(|mut g| g.take())
    }

    /// Wait up to `timeout` for the very first captured frame at recording startup.
    pub fn wait_first(&self, timeout: Duration) -> Option<CapturedFrame> {
        let Ok(mut guard) = self.slot.lock() else {
            return None;
        };
        if guard.is_none() {
            let Ok((g, _)) = self.ready_cv.wait_timeout(guard, timeout) else {
                return None;
            };
            guard = g;
        }
        guard.take()
    }
}

pub enum WgcFrameDelivery {
    LatestMailbox(Arc<LatestFrameMailbox>),
    FifoStream(Receiver<CapturedFrame>),
}

pub struct WgcCaptureConfig {
    pub target: WgcTarget,
    pub use_mailbox: bool,
    pub capture_cursor: bool,
    pub capture_border: bool,
}

pub struct WgcCaptureSession {
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    _item: GraphicsCaptureItem,
    frame_arrived_token: i64,
    closed_token: i64,
    pub initial_size: (u32, u32),
    pub closed: Arc<AtomicBool>,
    pub delivery: WgcFrameDelivery,
}

impl WgcCaptureSession {
    pub fn start(
        d3d_device: &ID3D11Device,
        cfg: &WgcCaptureConfig,
        stats: Arc<AtomicStats>,
    ) -> Result<Self> {
        let item = create_capture_item(cfg.target)?;
        let initial_size_i32 = item.Size().context("GraphicsCaptureItem::Size failed")?;
        let initial_w = initial_size_i32.Width.max(2) as u32;
        let initial_h = initial_size_i32.Height.max(2) as u32;

        let winrt_device = create_winrt_d3d_device(d3d_device)?;
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            WGC_POOL_BUFFERS,
            SizeInt32 {
                Width: initial_w as i32,
                Height: initial_h as i32,
            },
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded failed")?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .context("CreateCaptureSession failed")?;

        // Never throttle WGC via MinUpdateInterval — let DWM deliver 100% of native frames
        // and let our precision CFR scheduler or uncapped FIFO handle exact frame cadence.
        let _ = session.SetIsCursorCaptureEnabled(cfg.capture_cursor);
        let _ = session.SetIsBorderRequired(cfg.capture_border);

        enum InternalSink {
            Mailbox(Arc<LatestFrameMailbox>),
            Fifo(Sender<CapturedFrame>),
        }

        let (internal_sink, delivery) = if cfg.use_mailbox {
            let mb = Arc::new(LatestFrameMailbox::new());
            (
                InternalSink::Mailbox(Arc::clone(&mb)),
                WgcFrameDelivery::LatestMailbox(mb),
            )
        } else {
            let (tx, rx) = crossbeam_channel::bounded(3);
            (InternalSink::Fifo(tx), WgcFrameDelivery::FifoStream(rx))
        };

        let closed = Arc::new(AtomicBool::new(false));
        let closed_for_cb = Arc::clone(&closed);
        let closed_token = item
            .Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
                move |_item, _args| {
                    closed_for_cb.store(true, Ordering::Release);
                    Ok(())
                },
            ))
            .context("item.Closed registration failed")?;

        let winrt_device_cb = SendDirect3DDevice(winrt_device.clone());
        let last_size = Mutex::new(SizeInt32 {
            Width: initial_w as i32,
            Height: initial_h as i32,
        });
        let fifo_seq = AtomicU64::new(0);

        let frame_arrived_token = frame_pool
            .FrameArrived(
                &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                    move |pool_opt, _args| {
                        // Ensure WinRT's FreeThreaded callback thread runs with MMCSS Capture priority.
                        thread_local! {
                            static CB_MMCSS: MmcssGuard = MmcssGuard::enter("Capture");
                        }
                        CB_MMCSS.with(|_| {});

                        let Some(pool) = pool_opt.as_ref() else {
                            return Ok(());
                        };
                        while let Ok(frame) = pool.TryGetNextFrame() {
                            let content_size = match frame.ContentSize() {
                                Ok(s) if s.Width > 0 && s.Height > 0 => s,
                                _ => continue,
                            };

                            if let Ok(mut prev) = last_size.lock() {
                                if prev.Width != content_size.Width
                                    || prev.Height != content_size.Height
                                {
                                    *prev = content_size;
                                    let _ = pool.Recreate(
                                        winrt_device_cb.get(),
                                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                                        WGC_POOL_BUFFERS,
                                        content_size,
                                    );
                                }
                            }

                            let qpc_100ns = frame
                                .SystemRelativeTime()
                                .map(|t| t.Duration)
                                .unwrap_or_else(|_| crate::runtime::qpc_now_100ns());

                            let Ok(surface) = frame.Surface() else {
                                continue;
                            };
                            let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() else {
                                continue;
                            };
                            let Ok(texture) = (unsafe { access.GetInterface::<ID3D11Texture2D>() })
                            else {
                                continue;
                            };

                            stats.frames_captured.fetch_add(1, Ordering::Relaxed);

                            let captured = CapturedFrame {
                                _pool_frame: frame,
                                texture,
                                qpc_100ns,
                                width: content_size.Width as u32,
                                height: content_size.Height as u32,
                                seq: 0,
                            };

                            match &internal_sink {
                                InternalSink::Mailbox(mb) => mb.store(captured),
                                InternalSink::Fifo(tx) => {
                                    let mut c = captured;
                                    c.seq = fifo_seq.fetch_add(1, Ordering::Relaxed) + 1;
                                    if let Err(TrySendError::Full(_dropped)) = tx.try_send(c) {
                                        stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        Ok(())
                    },
                ),
            )
            .context("frame_pool.FrameArrived registration failed")?;

        session
            .StartCapture()
            .context("GraphicsCaptureSession::StartCapture failed")?;

        Ok(Self {
            frame_pool,
            session,
            _item: item,
            frame_arrived_token,
            closed_token,
            initial_size: (initial_w, initial_h),
            closed,
            delivery,
        })
    }

    pub fn stop(self) {
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self._item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

fn create_capture_item(target: WgcTarget) -> Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .context("failed to get IGraphicsCaptureItemInterop activation factory")?;
    unsafe {
        match target {
            WgcTarget::Monitor(hmon) => interop
                .CreateForMonitor(HMONITOR(hmon as *mut _))
                .context("CreateForMonitor failed"),
            WgcTarget::Window(hwnd) => interop
                .CreateForWindow(HWND(hwnd as *mut _))
                .context("CreateForWindow failed"),
        }
    }
}

fn create_winrt_d3d_device(d3d_device: &ID3D11Device) -> Result<IDirect3DDevice> {
    let dxgi_device: IDXGIDevice = d3d_device
        .cast()
        .context("failed to cast ID3D11Device to IDXGIDevice")?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
        .context("CreateDirect3D11DeviceFromDXGIDevice failed")?;
    inspectable
        .cast::<IDirect3DDevice>()
        .context("failed to cast inspectable to IDirect3DDevice")
}
