//! Bit-exact mathematically lossless BGR24 encoder (`BI_RGB` in MKV) using a 3-slot
//! D3D11 staging ring buffer, resize-safe `CopySubresourceRegion`, and 4-pixel unrolled
//! BGRA -> BGR24 repacking (LLVM AVX2 auto-vectorized on Ryzen).

use anyhow::{Context, Result};
use jettsr_core::packet::{EncodedPacket, TrackId, VideoCodec, VideoTrackConfig};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use super::{EncoderInputFormat, VideoEncoder};

const STAGING_RING: usize = 3;

pub struct RawRgbEncoder {
    context: ID3D11DeviceContext,
    staging: Vec<ID3D11Texture2D>,
    pending_pts: Vec<Option<i64>>,
    ring_idx: usize,
    width: u32,
    height: u32,
    fps: u32,
    row_stride_bgr24: usize,
}

unsafe impl Send for RawRgbEncoder {}

impl RawRgbEncoder {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        let mut staging = Vec::with_capacity(STAGING_RING);
        for _ in 0..STAGING_RING {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe {
                device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .context("CreateTexture2D(STAGING) failed")?;
            }
            staging.push(tex.context("CreateTexture2D(STAGING) returned null")?);
        }

        let row_stride_bgr24 = ((width as usize * 3) + 3) & !3;
        Ok(Self {
            context: context.clone(),
            staging,
            pending_pts: vec![None; STAGING_RING],
            ring_idx: 0,
            width,
            height,
            fps: fps.max(30),
            row_stride_bgr24,
        })
    }

    fn read_slot(&self, slot: usize, pts_ns: i64) -> Result<EncodedPacket> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(&self.staging[slot], 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("ID3D11DeviceContext::Map(STAGING) failed")?;
        }

        let w = self.width as usize;
        let h = self.height as usize;
        let total = self.row_stride_bgr24 * h;
        // Skip kernel zero-fill on 6.2 MiB buffer; every byte is written immediately below.
        let mut out: Vec<u8> = Vec::with_capacity(total);
        unsafe { out.set_len(total) };
        let src_pitch = mapped.RowPitch as usize;
        let src_base = mapped.pData as *const u8;
        let row_bytes = w * 3;
        let pad = self.row_stride_bgr24 - row_bytes;

        for y in 0..h {
            let src_row = unsafe { std::slice::from_raw_parts(src_base.add(y * src_pitch), w * 4) };
            let row_start = y * self.row_stride_bgr24;
            let dst_row = &mut out[row_start..row_start + row_bytes];
            pack_bgra_to_bgr24_fast(src_row, dst_row);
            if pad > 0 {
                out[row_start + row_bytes..row_start + self.row_stride_bgr24].fill(0);
            }
        }

        unsafe {
            self.context.Unmap(&self.staging[slot], 0);
        }

        Ok(EncodedPacket {
            track_id: TrackId::VIDEO,
            pts_ns,
            dts_ns: pts_ns,
            duration_ns: 0,
            is_keyframe: true,
            data: out,
        })
    }
}

/// Fast 4-pixel-at-a-time (16B BGRA -> 12B BGR24) packed via 3x u32 little-endian stores.
#[inline]
fn pack_bgra_to_bgr24_fast(src: &[u8], dst: &mut [u8]) {
    let mut s_chunks = src.chunks_exact(16);
    let mut d_chunks = dst.chunks_exact_mut(12);
    for (s, d) in s_chunks.by_ref().zip(d_chunks.by_ref()) {
        let p0 = u32::from_le_bytes([s[0], s[1], s[2], s[3]]) & 0x00FF_FFFF;
        let p1 = u32::from_le_bytes([s[4], s[5], s[6], s[7]]) & 0x00FF_FFFF;
        let p2 = u32::from_le_bytes([s[8], s[9], s[10], s[11]]) & 0x00FF_FFFF;
        let p3 = u32::from_le_bytes([s[12], s[13], s[14], s[15]]) & 0x00FF_FFFF;

        let w0 = p0 | (p1 << 24);
        let w1 = (p1 >> 8) | (p2 << 16);
        let w2 = (p2 >> 16) | (p3 << 8);

        d[0..4].copy_from_slice(&w0.to_le_bytes());
        d[4..8].copy_from_slice(&w1.to_le_bytes());
        d[8..12].copy_from_slice(&w2.to_le_bytes());
    }
    for (s, d) in s_chunks
        .remainder()
        .chunks_exact(4)
        .zip(d_chunks.into_remainder().chunks_exact_mut(3))
    {
        d[0] = s[0];
        d[1] = s[1];
        d[2] = s[2];
    }
}

impl VideoEncoder for RawRgbEncoder {
    fn backend_name(&self) -> String {
        "Bit-Exact Raw BGR24 (Staging Ring)".to_string()
    }

    fn track_config(&self) -> VideoTrackConfig {
        VideoTrackConfig {
            width: self.width,
            height: self.height,
            fps_num: self.fps,
            fps_den: 1,
            codec: VideoCodec::RawBgr24,
            codec_private: Vec::new(),
        }
    }

    fn input_format(&self) -> EncoderInputFormat {
        EncoderInputFormat::BgraTexture
    }

    fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_ns: i64,
        _force_keyframe: bool,
    ) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::with_capacity(1);
        let slot = self.ring_idx;

        if let Some(old_pts) = self.pending_pts[slot].take() {
            packets.push(self.read_slot(slot, old_pts)?);
        }

        // Clamp copy region so odd-dimension or resized windows never silently fail D3D11 CopyResource.
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut src_desc);
        }
        let copy_w = src_desc.Width.min(self.width);
        let copy_h = src_desc.Height.min(self.height);
        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: copy_w,
            bottom: copy_h,
            back: 1,
        };
        unsafe {
            self.context.CopySubresourceRegion(
                &self.staging[slot],
                0,
                0,
                0,
                0,
                texture,
                0,
                Some(&src_box),
            );
        }
        self.pending_pts[slot] = Some(pts_ns);
        self.ring_idx = (slot + 1) % STAGING_RING;

        Ok(packets)
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::new();
        for offset in 0..STAGING_RING {
            let slot = (self.ring_idx + offset) % STAGING_RING;
            if let Some(pts_ns) = self.pending_pts[slot].take() {
                packets.push(self.read_slot(slot, pts_ns)?);
            }
        }
        Ok(packets)
    }
}
