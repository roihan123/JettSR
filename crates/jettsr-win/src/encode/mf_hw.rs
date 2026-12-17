//! Async Windows Media Foundation Hardware Encoder MFT (`IMFTransform`) universal adapter.
//!
//! Works zero-copy across Intel Quick Sync / Arc, NVIDIA, and AMD hardware MFTs via
//! `MF_TRANSFORM_ASYNC_UNLOCK`, `MFT_MESSAGE_SET_D3D_MANAGER`, `MFCreateDXGISurfaceBuffer`,
//! and `ICodecAPI` (`CODECAPI_AVEncVideoEncodeQP` packed `VT_UI8`).

use std::ffi::c_void;

use anyhow::{Context, Result, anyhow, bail};
use jettsr_core::nal;
use jettsr_core::packet::{EncodedPacket, TrackId, VideoCodec, VideoTrackConfig};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonLowLatency, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoEncodeQP,
    CODECAPI_AVEncVideoForceKeyFrame, ICodecAPI, IMFActivate, IMFDXGIDeviceManager,
    IMFMediaBuffer, IMFMediaEventGenerator, IMFTransform, METransformDrainComplete,
    METransformHaveOutput, METransformNeedInput, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFVideoFormat_AV1,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    eAVEncCommonRateControlMode_Quality,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use super::{EncoderInputFormat, VideoEncoder};

pub struct MfHwEncoder {
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    provides_samples: bool,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    qp: u8,
    frame_duration_100ns: i64,
    need_input_budget: u32,
}

unsafe impl Send for MfHwEncoder {}

impl MfHwEncoder {
    pub fn new(
        dxgi_manager: &IMFDXGIDeviceManager,
        width: u32,
        height: u32,
        fps: u32,
        codec: VideoCodec,
        qp: u8,
    ) -> Result<Self> {
        let out_subtype = match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
            VideoCodec::Av1 => MFVideoFormat_AV1,
            _ => bail!("MF HW MFT does not support codec {codec:?}"),
        };

        let transform = activate_first_hw_mft(out_subtype)?;

        // Check & unlock async MFT mode (required by all Windows GPU hardware encoders).
        let is_async = unsafe {
            transform
                .GetAttributes()
                .ok()
                .and_then(|attrs| {
                    let async_flag = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0);
                    if async_flag != 0 {
                        let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                        Some(true)
                    } else {
                        Some(false)
                    }
                })
                .unwrap_or(false)
        };

        // Bind shared D3D11 DXGI Device Manager for zero-copy VRAM input.
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dxgi_manager.as_raw() as usize)
                .context("MFT_MESSAGE_SET_D3D_MANAGER failed")?;
        }

        let codec_api = transform.cast::<ICodecAPI>().ok();
        let fps = fps.max(30);
        if let Some(ref api) = codec_api {
            unsafe {
                let rc = VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32);
                let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &rc);

                // Verified Microsoft Learn spec: CODECAPI_AVEncVideoEncodeQP is VT_UI8 packing
                // Default (bits 0..15), I (16..31), P (32..47), B (48..63).
                let q = (qp as u64).min(51);
                let packed_qp: u64 = (q << 48) | (q << 32) | (q << 16) | q;
                let qp_var = VARIANT::from(packed_qp);
                let _ = api.SetValue(&CODECAPI_AVEncVideoEncodeQP, &qp_var);

                let ll = VARIANT::from(true);
                let _ = api.SetValue(&CODECAPI_AVEncCommonLowLatency, &ll);

                let b_frames = VARIANT::from(0u32);
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &b_frames);

                let gop = VARIANT::from((fps * 2).max(60));
                let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop);
            }
        }

        let packed_size = ((width as u64) << 32) | (height as u64);
        let packed_rate = ((fps as u64) << 32) | 1u64;

        let out_type = unsafe { MFCreateMediaType() }.context("MFCreateMediaType(out) failed")?;
        unsafe {
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &out_subtype)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, 40_000_000)?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, packed_size)?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, packed_rate)?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform
                .SetOutputType(0, &out_type, 0)
                .context("IMFTransform::SetOutputType failed")?;
        }

        let in_type = unsafe { MFCreateMediaType() }.context("MFCreateMediaType(in) failed")?;
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, packed_size)?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, packed_rate)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform
                .SetInputType(0, &in_type, 0)
                .context("IMFTransform::SetInputType(NV12) failed")?;
        }

        let out_info = unsafe { transform.GetOutputStreamInfo(0) }
            .context("GetOutputStreamInfo failed")?;
        let provides_samples = (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;

        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        let event_gen = if is_async {
            Some(
                transform
                    .cast::<IMFMediaEventGenerator>()
                    .context("Async MFT missing IMFMediaEventGenerator")?,
            )
        } else {
            None
        };

        Ok(Self {
            transform,
            event_gen,
            codec_api,
            provides_samples,
            codec,
            width,
            height,
            fps,
            qp,
            frame_duration_100ns: 10_000_000 / (fps as i64),
            need_input_budget: 0,
        })
    }

    fn pull_one_output(&self, out: &mut Vec<EncodedPacket>) -> Result<()> {
        let sample = if self.provides_samples {
            None
        } else {
            let s = unsafe { MFCreateSample() }?;
            let buf = unsafe { MFCreateMemoryBuffer(4 * 1024 * 1024) }?;
            unsafe { s.AddBuffer(&buf)? };
            Some(s)
        };

        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let res = unsafe { self.transform.ProcessOutput(0, &mut out_buf, &mut status) };

        let got_sample = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pSample) };
        let _events = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents) };

        if res.is_err() {
            return Ok(());
        }

        if let Some(sample) = got_sample {
            let pts_100ns = unsafe { sample.GetSampleTime() }.unwrap_or(0);
            let contiguous: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer() }?;
            let mut ptr = std::ptr::null_mut();
            let mut cur_len = 0u32;
            unsafe { contiguous.Lock(&mut ptr, None, Some(&mut cur_len)) }?;
            let bytes = if !ptr.is_null() && cur_len > 0 {
                unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) }.to_vec()
            } else {
                Vec::new()
            };
            unsafe {
                let _ = contiguous.Unlock();
            }

            if !bytes.is_empty() {
                let is_keyframe = match self.codec {
                    VideoCodec::Hevc => nal::is_hevc_irap(&bytes),
                    VideoCodec::H264 => nal::is_h264_idr(&bytes),
                    _ => true,
                };
                let pts_ns = pts_100ns.saturating_mul(100);
                out.push(EncodedPacket {
                    track_id: TrackId::VIDEO,
                    pts_ns,
                    dts_ns: pts_ns,
                    duration_ns: 0,
                    is_keyframe,
                    data: bytes,
                });
            }
        }
        Ok(())
    }

    fn pump_async_events_until_input_ready(&mut self, out: &mut Vec<EncodedPacket>) -> Result<()> {
        let Some(ref ev_gen) = self.event_gen else {
            return Ok(());
        };
        while self.need_input_budget == 0 {
            let ev = unsafe { ev_gen.GetEvent(Default::default()) }
                .context("IMFMediaEventGenerator::GetEvent failed")?;
            let ty = unsafe { ev.GetType() }?;
            if ty == METransformNeedInput.0 as u32 {
                self.need_input_budget += 1;
            } else if ty == METransformHaveOutput.0 as u32 {
                self.pull_one_output(out)?;
            } else if ty == METransformDrainComplete.0 as u32 {
                break;
            }
        }
        Ok(())
    }
}

impl VideoEncoder for MfHwEncoder {
    fn backend_name(&self) -> String {
        format!(
            "Media Foundation HW ({}, QP {})",
            self.codec.display_name(),
            self.qp
        )
    }

    fn track_config(&self) -> VideoTrackConfig {
        VideoTrackConfig {
            width: self.width,
            height: self.height,
            fps_num: self.fps,
            fps_den: 1,
            codec: self.codec,
            codec_private: Vec::new(),
        }
    }

    fn input_format(&self) -> EncoderInputFormat {
        EncoderInputFormat::Nv12Texture
    }

    fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_ns: i64,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedPacket>> {
        let mut out = Vec::new();
        self.pump_async_events_until_input_ready(&mut out)?;

        if force_keyframe {
            if let Some(ref api) = self.codec_api {
                let v = VARIANT::from(1u32);
                unsafe {
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v);
                }
            }
        }

        let buf = unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false) }
            .context("MFCreateDXGISurfaceBuffer failed")?;
        let sample = unsafe { MFCreateSample() }?;
        unsafe {
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(pts_ns / 100)?;
            sample.SetSampleDuration(self.frame_duration_100ns)?;
            self.transform
                .ProcessInput(0, &sample, 0)
                .context("IMFTransform::ProcessInput failed")?;
        }
        if self.need_input_budget > 0 {
            self.need_input_budget -= 1;
        }

        // For synchronous MFTs, pull any immediately available output.
        if self.event_gen.is_none() {
            self.pull_one_output(&mut out)?;
        }

        Ok(out)
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        let mut out = Vec::new();
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }

        if let Some(ref ev_gen) = self.event_gen {
            for _ in 0..256 {
                let Ok(ev) = (unsafe { ev_gen.GetEvent(Default::default()) }) else {
                    break;
                };
                let ty = unsafe { ev.GetType() }.unwrap_or(0);
                if ty == METransformHaveOutput.0 as u32 {
                    self.pull_one_output(&mut out)?;
                } else if ty == METransformDrainComplete.0 as u32 {
                    break;
                }
            }
        } else {
            for _ in 0..32 {
                let before = out.len();
                self.pull_one_output(&mut out)?;
                if out.len() == before {
                    break;
                }
            }
        }
        Ok(out)
    }
}

fn activate_first_hw_mft(subtype: GUID) -> Result<IMFTransform> {
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out_info),
            &mut activates,
            &mut count,
        )
        .context("MFTEnumEx(HARDWARE) failed")?;
    }
    if count == 0 || activates.is_null() {
        if !activates.is_null() {
            unsafe { CoTaskMemFree(Some(activates as *const c_void)) };
        }
        bail!("no Media Foundation hardware encoder MFT found for subtype {subtype:?}");
    }

    let slice = unsafe { std::slice::from_raw_parts_mut(activates, count as usize) };
    let mut activated: Result<IMFTransform> = Err(anyhow!("no activatable HW MFT"));
    for slot in slice.iter_mut() {
        if let Some(act) = slot.take() {
            if activated.is_err() {
                activated = unsafe { act.ActivateObject::<IMFTransform>() }
                    .context("IMFActivate::ActivateObject failed");
            }
        }
    }
    unsafe { CoTaskMemFree(Some(activates as *const c_void)) };
    activated
}
