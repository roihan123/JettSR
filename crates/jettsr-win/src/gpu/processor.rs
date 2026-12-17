//! Hardware-accelerated zero-copy `BGRA -> NV12` color conversion and aspect-preserving scaling
//! using Direct3D 11's fixed-function `ID3D11VideoProcessor`.
//!
//! Optimizations:
//! - Caches `ID3D11VideoProcessorInputView` per raw `ID3D11Texture2D` pointer (99.99% hit rate on
//!   WGC's reused frame pool -> zero per-frame COM create/destroy overhead).
//! - Only updates source/dest rects when source dimensions change.
//! - Uses 1:1 crop for 1px odd-dimension rounding (razor-sharp text) and aspect-preserving
//!   letterbox/pillarbox on live window resize so footage is never stretched.

use anyhow::{Context, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0,
    D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::core::Interface;

const NV12_POOL_SIZE: usize = 3;
const INPUT_VIEW_CACHE_CAP: usize = 8;

pub struct Nv12VideoProcessor {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    out_width: u32,
    out_height: u32,
    nv12_ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    ring_idx: usize,
    input_view_cache: Vec<(usize, ID3D11VideoProcessorInputView)>,
    last_src_size: (u32, u32),
}

impl Nv12VideoProcessor {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        let out_width = (width & !1).max(2);
        let out_height = (height & !1).max(2);
        let fps = fps.max(30);

        let video_device: ID3D11VideoDevice = device
            .cast()
            .context("ID3D11Device does not expose ID3D11VideoDevice")?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .context("ID3D11DeviceContext does not expose ID3D11VideoContext")?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            },
            InputWidth: out_width,
            InputHeight: out_height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            },
            OutputWidth: out_width,
            OutputHeight: out_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) }
            .context("CreateVideoProcessorEnumerator failed")?;
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .context("CreateVideoProcessor failed")?;

        // Full-range RGB input -> Studio-range BT.709 YCbCr output.
        let mut in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
        in_cs._bitfield = 1 << 2;
        let mut out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
        out_cs._bitfield = (1 << 2) | (1 << 4);

        let black_bg = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    R: 0.0,
                    G: 0.0,
                    B: 0.0,
                    A: 1.0,
                },
            },
        };

        unsafe {
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            video_context.VideoProcessorSetOutputBackgroundColor(&processor, false, &black_bg);
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
        }

        let mut nv12_ring = Vec::with_capacity(NV12_POOL_SIZE);
        for _ in 0..NV12_POOL_SIZE {
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: out_width,
                Height: out_height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe {
                device
                    .CreateTexture2D(&tex_desc, None, Some(&mut tex))
                    .context("CreateTexture2D(NV12) failed")?;
            }
            let tex = tex.context("CreateTexture2D(NV12) returned null")?;

            let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut out_view = None;
            unsafe {
                video_device
                    .CreateVideoProcessorOutputView(
                        &tex,
                        &enumerator,
                        &out_view_desc,
                        Some(&mut out_view),
                    )
                    .context("CreateVideoProcessorOutputView(NV12) failed")?;
            }
            let out_view = out_view.context("CreateVideoProcessorOutputView returned null")?;
            nv12_ring.push((tex, out_view));
        }

        Ok(Self {
            video_device,
            video_context,
            enumerator,
            processor,
            out_width,
            out_height,
            nv12_ring,
            ring_idx: 0,
            input_view_cache: Vec::with_capacity(INPUT_VIEW_CACHE_CAP),
            last_src_size: (0, 0),
        })
    }

    pub fn output_dimensions(&self) -> (u32, u32) {
        (self.out_width, self.out_height)
    }

    fn get_or_create_input_view(
        &mut self,
        src_bgra: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView> {
        let key = src_bgra.as_raw() as usize;
        if let Some((_, cached)) = self.input_view_cache.iter().find(|(k, _)| *k == key) {
            return Ok(cached.clone());
        }

        let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut in_view = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(
                    src_bgra,
                    &self.enumerator,
                    &in_view_desc,
                    Some(&mut in_view),
                )
                .context("CreateVideoProcessorInputView(BGRA) failed")?;
        }
        let in_view = in_view.context("CreateVideoProcessorInputView returned null")?;
        if self.input_view_cache.len() >= INPUT_VIEW_CACHE_CAP {
            self.input_view_cache.remove(0);
        }
        self.input_view_cache.push((key, in_view.clone()));
        Ok(in_view)
    }

    /// Zero-copy hardware blit: converts a BGRA `ID3D11Texture2D` directly into an NV12
    /// GPU texture in our ring, preserving exact 1:1 pixel sharpness or aspect ratio on resize.
    pub fn convert_bgra_to_nv12(
        &mut self,
        src_bgra: &ID3D11Texture2D,
        src_width: u32,
        src_height: u32,
    ) -> Result<ID3D11Texture2D> {
        let src_w = src_width.max(2);
        let src_h = src_height.max(2);

        if self.last_src_size != (src_w, src_h) {
            // Clear stale cached views when WGC recreates its frame pool on window resize.
            self.input_view_cache.clear();
            self.last_src_size = (src_w, src_h);

            let (src_rect, dst_rect) =
                compute_aspect_rects(src_w, src_h, self.out_width, self.out_height);
            unsafe {
                self.video_context.VideoProcessorSetStreamSourceRect(
                    &self.processor,
                    0,
                    true,
                    Some(&src_rect),
                );
                self.video_context.VideoProcessorSetStreamDestRect(
                    &self.processor,
                    0,
                    true,
                    Some(&dst_rect),
                );
            }
        }

        let in_view = self.get_or_create_input_view(src_bgra)?;
        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        }];

        let (dst_tex, dst_view) = &self.nv12_ring[self.ring_idx];
        self.ring_idx = (self.ring_idx + 1) % self.nv12_ring.len();

        let blt_res = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, dst_view, 0, &streams)
        };
        unsafe {
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
        }
        blt_res.context("VideoProcessorBlt failed")?;
        Ok(dst_tex.clone())
    }
}

/// Compute 1:1 crop (when within 1px odd-dimension rounding) or centered aspect-preserving fit.
fn compute_aspect_rects(src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> (RECT, RECT) {
    // 1px odd-size window rounding: crop 1px instead of blurry scaling.
    if src_w >= out_w && src_w <= out_w + 1 && src_h >= out_h && src_h <= out_h + 1 {
        return (
            RECT {
                left: 0,
                top: 0,
                right: out_w as i32,
                bottom: out_h as i32,
            },
            RECT {
                left: 0,
                top: 0,
                right: out_w as i32,
                bottom: out_h as i32,
            },
        );
    }

    let src_rect = RECT {
        left: 0,
        top: 0,
        right: src_w as i32,
        bottom: src_h as i32,
    };

    let scale_x = out_w as f64 / src_w as f64;
    let scale_y = out_h as f64 / src_h as f64;
    let scale = scale_x.min(scale_y);
    let fit_w = ((src_w as f64 * scale).round() as u32).clamp(2, out_w) & !1;
    let fit_h = ((src_h as f64 * scale).round() as u32).clamp(2, out_h) & !1;
    let off_x = ((out_w - fit_w) / 2) as i32;
    let off_y = ((out_h - fit_h) / 2) as i32;

    let dst_rect = RECT {
        left: off_x,
        top: off_y,
        right: off_x + fit_w as i32,
        bottom: off_y + fit_h as i32,
    };
    (src_rect, dst_rect)
}
