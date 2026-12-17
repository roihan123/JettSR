//! Deep Windows WASAPI audio capture module supporting:
//! - Full System Audio Loopback (`AUDCLNT_STREAMFLAGS_LOOPBACK`)
//! - Per-Application Process Tree Loopback (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`)
//! - Default Microphone Capture (`eCapture`)
//!
//! Uses a continuous sample-clock anchored to the shared QPC `MasterClock`, reusing a single
//! scratch buffer (zero per-10ms heap allocations) and seamlessly filling silence gaps so
//! A/V sync stays tightly locked even when desktop audio pauses completely.

use std::mem::{ManuallyDrop, size_of};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::Sender;
use jettsr_core::clock::MasterClock;
use jettsr_core::packet::{AudioCodec, AudioTrackConfig, EncodedPacket, TrackId};
use jettsr_core::stats::AtomicStats;
use tracing::warn;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVE_FORMAT_PCM, WAVEFORMATEX, eCapture, eConsole,
    eRender,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{BLOB, CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HRESULT, Interface, implement};

use crate::audio::create_audio_encoder;
use crate::runtime::{ComGuard, MfGuard, MmcssGuard, qpc_now_100ns};

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;

#[derive(Debug, Clone, Copy)]
pub enum WasapiSourceKind {
    SystemLoopback,
    ProcessLoopback(u32),
    Microphone,
}

pub struct WasapiCaptureHandle {
    pub track_config: AudioTrackConfig,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl WasapiCaptureHandle {
    pub fn start(
        kind: WasapiSourceKind,
        track_id: TrackId,
        track_name: String,
        codec: AudioCodec,
        clock: Arc<MasterClock>,
        pkt_tx: Sender<EncodedPacket>,
        stats: Arc<AtomicStats>,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        // Return the initialized AudioTrackConfig straight from the real encoder (no throwaway duplicate!).
        let (init_tx, init_rx) = crossbeam_channel::bounded::<Result<AudioTrackConfig>>(1);

        let join = thread::Builder::new()
            .name(format!("jettsr-audio-{}", track_id.0))
            .spawn(move || {
                let _com = ComGuard::init_mta();
                let _mf = MfGuard::startup();
                let _mmcss = MmcssGuard::enter("Pro Audio");

                let setup = (|| -> Result<(
                    IAudioClient,
                    IAudioCaptureClient,
                    Box<dyn jettsr_core::seams::AudioEncoder>,
                    windows::Win32::Foundation::HANDLE,
                )> {
                    let encoder = create_audio_encoder(
                        track_id,
                        track_name,
                        codec,
                        AUDIO_SAMPLE_RATE,
                        AUDIO_CHANNELS,
                    )?;
                    let client = activate_audio_client(kind)?;
                    let fmt = pcm_48k_stereo_format();
                    let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                    if matches!(
                        kind,
                        WasapiSourceKind::SystemLoopback | WasapiSourceKind::ProcessLoopback(_)
                    ) {
                        flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
                    }

                    // 40ms buffer duration
                    unsafe {
                        client
                            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 400_000, 0, &fmt, None)
                            .context("IAudioClient::Initialize failed")?;
                    }
                    let event = unsafe { CreateEventW(None, false, false, None) }
                        .context("CreateEventW failed")?;
                    unsafe {
                        client
                            .SetEventHandle(event)
                            .context("IAudioClient::SetEventHandle failed")?;
                    }
                    let capture: IAudioCaptureClient = unsafe { client.GetService() }
                        .context("IAudioClient::GetService(IAudioCaptureClient) failed")?;
                    unsafe {
                        client.Start().context("IAudioClient::Start failed")?;
                    }
                    Ok((client, capture, encoder, event))
                })();

                let (client, capture, mut encoder, event) = match setup {
                    Ok(ok) => {
                        let cfg = ok.2.track_config();
                        let _ = init_tx.send(Ok(cfg));
                        ok
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                let ch = AUDIO_CHANNELS as usize;
                let mut pcm_scratch: Vec<i16> = Vec::with_capacity(4800 * ch);
                let mut emitted_frames: u64 = 0;

                let emit_samples = |samples: &[i16],
                                    emitted_frames: &mut u64,
                                    encoder: &mut Box<dyn jettsr_core::seams::AudioEncoder>,
                                    pkt_tx: &Sender<EncodedPacket>,
                                    stats: &AtomicStats| {
                    if samples.is_empty() {
                        return;
                    }
                    let frames = (samples.len() / ch) as u64;
                    let pts_ns = ((*emitted_frames as u128) * 1_000_000_000u128
                        / AUDIO_SAMPLE_RATE as u128) as i64;
                    *emitted_frames += frames;
                    match encoder.encode_pcm_i16(samples, pts_ns) {
                        Ok(pkts) => {
                            for p in pkts {
                                stats.audio_packets.fetch_add(1, Ordering::Relaxed);
                                let _ = pkt_tx.send(p);
                            }
                        }
                        Err(e) => warn!("Audio encode error: {e:#}"),
                    }
                };

                while !stop_bg.load(Ordering::Acquire) {
                    let wait = unsafe { WaitForSingleObject(event, 15) };
                    if wait == WAIT_OBJECT_0 {
                        loop {
                            let next_len = match unsafe { capture.GetNextPacketSize() } {
                                Ok(n) if n > 0 => n,
                                _ => break,
                            };
                            let mut data_ptr = std::ptr::null_mut();
                            let mut num_frames = 0u32;
                            let mut flags = 0u32;
                            let mut qpc_pos = 0u64;
                            if unsafe {
                                capture.GetBuffer(
                                    &mut data_ptr,
                                    &mut num_frames,
                                    &mut flags,
                                    None,
                                    Some(&mut qpc_pos),
                                )
                            }
                            .is_err()
                            {
                                break;
                            }

                            let sample_count = (num_frames as usize) * ch;
                            pcm_scratch.clear();
                            if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0
                                || data_ptr.is_null()
                            {
                                pcm_scratch.resize(sample_count, 0);
                            } else {
                                let slice = unsafe {
                                    std::slice::from_raw_parts(data_ptr as *const i16, sample_count)
                                };
                                pcm_scratch.extend_from_slice(slice);
                            }

                            unsafe {
                                let _ = capture.ReleaseBuffer(num_frames);
                            }

                            // Catch up silence if WASAPI loopback had paused before this packet arrived.
                            let pkt_qpc = if qpc_pos > 0 {
                                qpc_pos as i64
                            } else {
                                qpc_now_100ns()
                            };
                            let target_frames = ((clock.to_pts_ns(pkt_qpc).max(0) as u128)
                                * AUDIO_SAMPLE_RATE as u128
                                / 1_000_000_000u128)
                                as u64;
                            if target_frames > emitted_frames + 960 {
                                let gap_frames = (target_frames - emitted_frames).min(48_000) as usize;
                                let gap_buf = vec![0i16; gap_frames * ch];
                                emit_samples(
                                    &gap_buf,
                                    &mut emitted_frames,
                                    &mut encoder,
                                    &pkt_tx,
                                    &stats,
                                );
                            }

                            emit_samples(
                                &pcm_scratch,
                                &mut emitted_frames,
                                &mut encoder,
                                &pkt_tx,
                                &stats,
                            );

                            if next_len == 0 {
                                break;
                            }
                        }
                    } else {
                        // WASAPI loopback stops signaling during silence: pad exact elapsed sample count
                        // so audio timeline matches video timeline within ~10ms even on silent desktops.
                        let now_ns = clock.to_pts_ns(qpc_now_100ns()).max(0) as u128;
                        let expected_frames =
                            (now_ns * AUDIO_SAMPLE_RATE as u128 / 1_000_000_000u128) as u64;
                        if expected_frames > emitted_frames + 480 {
                            let pad_frames = (expected_frames - emitted_frames).min(4800) as usize;
                            pcm_scratch.clear();
                            pcm_scratch.resize(pad_frames * ch, 0);
                            emit_samples(
                                &pcm_scratch,
                                &mut emitted_frames,
                                &mut encoder,
                                &pkt_tx,
                                &stats,
                            );
                        }
                    }
                }

                // Pad final few milliseconds to match exact recording stop QPC cleanly.
                let end_ns = clock.to_pts_ns(qpc_now_100ns()).max(0) as u128;
                let end_frames = (end_ns * AUDIO_SAMPLE_RATE as u128 / 1_000_000_000u128) as u64;
                if end_frames > emitted_frames {
                    let pad = (end_frames - emitted_frames).min(4800) as usize;
                    pcm_scratch.clear();
                    pcm_scratch.resize(pad * ch, 0);
                    emit_samples(
                        &pcm_scratch,
                        &mut emitted_frames,
                        &mut encoder,
                        &pkt_tx,
                        &stats,
                    );
                }

                if let Ok(pkts) = encoder.flush() {
                    for p in pkts {
                        stats.audio_packets.fetch_add(1, Ordering::Relaxed);
                        let _ = pkt_tx.send(p);
                    }
                }
                unsafe {
                    let _ = client.Stop();
                    let _ = CloseHandle(event);
                }
            })
            .context("failed to spawn WASAPI audio thread")?;

        let track_config = init_rx
            .recv()
            .map_err(|_| anyhow!("WASAPI audio thread exited during init"))??;

        Ok(Self {
            track_config,
            stop,
            join: Some(join),
        })
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn pcm_48k_stereo_format() -> WAVEFORMATEX {
    let block_align = AUDIO_CHANNELS * 2;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: AUDIO_CHANNELS,
        nSamplesPerSec: AUDIO_SAMPLE_RATE,
        nAvgBytesPerSec: AUDIO_SAMPLE_RATE * (block_align as u32),
        nBlockAlign: block_align,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

fn activate_audio_client(kind: WasapiSourceKind) -> Result<IAudioClient> {
    match kind {
        WasapiSourceKind::SystemLoopback => {
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                    .context("CoCreateInstance(MMDeviceEnumerator) failed")?;
            let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
                .context("GetDefaultAudioEndpoint(eRender) failed")?;
            unsafe { device.Activate(CLSCTX_ALL, None) }
                .context("IMMDevice::Activate(IAudioClient) failed")
        }
        WasapiSourceKind::Microphone => {
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                    .context("CoCreateInstance(MMDeviceEnumerator) failed")?;
            let device = unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) }
                .context("GetDefaultAudioEndpoint(eCapture) failed")?;
            unsafe { device.Activate(CLSCTX_ALL, None) }
                .context("IMMDevice::Activate(Mic IAudioClient) failed")
        }
        WasapiSourceKind::ProcessLoopback(pid) => activate_process_loopback_client(pid),
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ProcessLoopbackHandler {
    done_event: windows::Win32::Foundation::HANDLE,
    result: Arc<Mutex<Option<Result<IAudioClient>>>>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessLoopbackHandler_Impl {
    fn ActivateCompleted(
        &self,
        activateoperation: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let outcome = (|| -> Result<IAudioClient> {
            let op = activateoperation
                .as_ref()
                .ok_or_else(|| anyhow!("null IActivateAudioInterfaceAsyncOperation"))?;
            let mut activate_hr = HRESULT(0);
            let mut activated = None;
            unsafe { op.GetActivateResult(&mut activate_hr, &mut activated) }
                .context("GetActivateResult failed")?;
            activate_hr
                .ok()
                .context("Process loopback activation HR failed")?;
            let unk =
                activated.ok_or_else(|| anyhow!("Process loopback returned null interface"))?;
            unk.cast::<IAudioClient>()
                .context("failed to cast process loopback to IAudioClient")
        })();

        if let Ok(mut slot) = self.result.lock() {
            *slot = Some(outcome);
        }
        unsafe {
            let _ = SetEvent(self.done_event);
        }
        Ok(())
    }
}

fn activate_process_loopback_client(pid: u32) -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };

    let prop = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: &mut params as *mut _ as *mut u8,
                    },
                },
            }),
        },
    };

    let done_event = unsafe { CreateEventW(None, true, false, None) }?;
    let result_slot = Arc::new(Mutex::new(None));
    let handler: IActivateAudioInterfaceCompletionHandler = ProcessLoopbackHandler {
        done_event,
        result: Arc::clone(&result_slot),
    }
    .into();

    let _op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&prop),
            &handler,
        )
    }
    .context("ActivateAudioInterfaceAsync(PROCESS_LOOPBACK) failed")?;

    let wait = unsafe { WaitForSingleObject(done_event, 3000) };
    unsafe {
        let _ = CloseHandle(done_event);
    }
    std::mem::forget(prop);

    if wait != WAIT_OBJECT_0 {
        anyhow::bail!("Timed out waiting for process loopback activation (PID {pid})");
    }

    result_slot
        .lock()
        .ok()
        .and_then(|mut g| g.take())
        .ok_or_else(|| anyhow!("Process loopback handler did not store result"))?
}
