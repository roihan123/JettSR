use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

/// Lock-free hot-path telemetry updated by capture, encode, and disk threads.
pub struct AtomicStats {
    started_at: RwLock<Option<Instant>>,
    active_backend: RwLock<String>,
    warning_msg: RwLock<Option<String>>,
    pub recording: AtomicBool,
    pub gpu_starved: AtomicBool,
    pub frames_captured: AtomicU64,
    pub frames_encoded: AtomicU64,
    pub frames_dropped: AtomicU64,
    pub audio_packets: AtomicU64,
    pub bytes_written: AtomicU64,
    pub last_encode_us: AtomicU64,
    pub ema_encode_us: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct StatsSnapshot {
    pub recording: bool,
    pub elapsed_secs: f64,
    pub active_backend: String,
    pub warning_msg: Option<String>,
    pub gpu_starved: bool,
    pub frames_captured: u64,
    pub frames_encoded: u64,
    pub frames_dropped: u64,
    pub audio_packets: u64,
    pub bytes_written: u64,
    pub avg_fps: f64,
    pub last_encode_ms: f64,
    pub avg_encode_ms: f64,
    pub avg_mb_s: f64,
}

impl AtomicStats {
    pub fn new() -> Self {
        Self {
            started_at: RwLock::new(None),
            active_backend: RwLock::new("Idle".to_string()),
            warning_msg: RwLock::new(None),
            recording: AtomicBool::new(false),
            gpu_starved: AtomicBool::new(false),
            frames_captured: AtomicU64::new(0),
            frames_encoded: AtomicU64::new(0),
            frames_dropped: AtomicU64::new(0),
            audio_packets: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            last_encode_us: AtomicU64::new(0),
            ema_encode_us: AtomicU64::new(0),
        }
    }

    pub fn reset_for_session(&self, backend_name: impl Into<String>) {
        if let Ok(mut g) = self.started_at.write() {
            *g = Some(Instant::now());
        }
        if let Ok(mut g) = self.active_backend.write() {
            *g = backend_name.into();
        }
        if let Ok(mut g) = self.warning_msg.write() {
            *g = None;
        }
        self.recording.store(true, Ordering::Release);
        self.gpu_starved.store(false, Ordering::Release);
        self.frames_captured.store(0, Ordering::Relaxed);
        self.frames_encoded.store(0, Ordering::Relaxed);
        self.frames_dropped.store(0, Ordering::Relaxed);
        self.audio_packets.store(0, Ordering::Relaxed);
        self.bytes_written.store(0, Ordering::Relaxed);
        self.last_encode_us.store(0, Ordering::Relaxed);
        self.ema_encode_us.store(0, Ordering::Relaxed);
    }

    pub fn mark_stopped(&self) {
        self.recording.store(false, Ordering::Release);
    }

    pub fn set_warning(&self, msg: impl Into<String>) {
        if let Ok(mut g) = self.warning_msg.write() {
            *g = Some(msg.into());
        }
    }

    #[inline]
    pub fn record_encode_time_us(&self, us: u64, target_frame_budget_us: u64) {
        self.last_encode_us.store(us, Ordering::Relaxed);
        let prev = self.ema_encode_us.load(Ordering::Relaxed);
        let next = if prev == 0 {
            us
        } else {
            (prev * 7 + us) / 8
        };
        self.ema_encode_us.store(next, Ordering::Relaxed);
        if target_frame_budget_us > 0 && next > target_frame_budget_us.saturating_mul(2) {
            self.gpu_starved.store(true, Ordering::Relaxed);
        } else if target_frame_budget_us > 0 && next < target_frame_budget_us {
            self.gpu_starved.store(false, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        let elapsed_secs = self
            .started_at
            .read()
            .ok()
            .and_then(|g| *g)
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let active_backend = self
            .active_backend
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let warning_msg = self.warning_msg.read().ok().and_then(|g| g.clone());
        let frames_captured = self.frames_captured.load(Ordering::Relaxed);
        let frames_encoded = self.frames_encoded.load(Ordering::Relaxed);
        let frames_dropped = self.frames_dropped.load(Ordering::Relaxed);
        let audio_packets = self.audio_packets.load(Ordering::Relaxed);
        let bytes_written = self.bytes_written.load(Ordering::Relaxed);
        let last_encode_us = self.last_encode_us.load(Ordering::Relaxed);
        let ema_encode_us = self.ema_encode_us.load(Ordering::Relaxed);

        let avg_fps = if elapsed_secs > 0.05 {
            frames_encoded as f64 / elapsed_secs
        } else {
            0.0
        };
        let avg_mb_s = if elapsed_secs > 0.05 {
            (bytes_written as f64 / (1024.0 * 1024.0)) / elapsed_secs
        } else {
            0.0
        };

        StatsSnapshot {
            recording: self.recording.load(Ordering::Acquire),
            elapsed_secs,
            active_backend,
            warning_msg,
            gpu_starved: self.gpu_starved.load(Ordering::Relaxed),
            frames_captured,
            frames_encoded,
            frames_dropped,
            audio_packets,
            bytes_written,
            avg_fps,
            last_encode_ms: last_encode_us as f64 / 1000.0,
            avg_encode_ms: ema_encode_us as f64 / 1000.0,
            avg_mb_s,
        }
    }
}

impl Default for AtomicStats {
    fn default() -> Self {
        Self::new()
    }
}
