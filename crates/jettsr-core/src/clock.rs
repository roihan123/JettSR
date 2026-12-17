use std::sync::atomic::{AtomicI64, Ordering};

/// Monotonic master clock shared across WGC video frames and WASAPI audio packets.
///
/// Both Windows.Graphics.Capture (`Direct3D11CaptureFrame::SystemRelativeTime`) and
/// WASAPI (`IAudioCaptureClient::GetBuffer` QPC position) report timestamps in
/// 100-nanosecond ticks derived from the same hardware `QueryPerformanceCounter` clock.
#[derive(Debug)]
pub struct MasterClock {
    origin_100ns: AtomicI64,
}

impl MasterClock {
    const UNSET: i64 = i64::MIN;

    pub fn new() -> Self {
        Self {
            origin_100ns: AtomicI64::new(Self::UNSET),
        }
    }

    pub fn with_origin_100ns(origin_100ns: i64) -> Self {
        Self {
            origin_100ns: AtomicI64::new(origin_100ns),
        }
    }

    /// Anchor the clock origin if not already set, returning the active origin in 100ns ticks.
    pub fn ensure_origin_100ns(&self, sample_100ns: i64) -> i64 {
        match self.origin_100ns.compare_exchange(
            Self::UNSET,
            sample_100ns,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => sample_100ns,
            Err(existing) => existing,
        }
    }

    /// Convert a QPC 100ns timestamp into non-negative nanoseconds since recording start.
    pub fn to_pts_ns(&self, qpc_100ns: i64) -> i64 {
        let origin = self.ensure_origin_100ns(qpc_100ns);
        qpc_100ns.saturating_sub(origin).max(0).saturating_mul(100)
    }

    /// Convert raw QPC ticks + QPC frequency (Hz) to 100-nanosecond ticks.
    #[inline]
    pub fn qpc_ticks_to_100ns(ticks: i64, freq_hz: i64) -> i64 {
        if freq_hz <= 0 {
            return 0;
        }
        // Use i128 to avoid overflow on long-uptime systems.
        ((ticks as i128) * 10_000_000i128 / (freq_hz as i128)) as i64
    }
}

impl Default for MasterClock {
    fn default() -> Self {
        Self::new()
    }
}

/// Optional frame-rate limiter / timestamp normalizer ensuring strictly monotonic PTS
/// and enforcing `fps_cap` even when WGC emits bursts faster than requested.
#[derive(Debug)]
pub struct FramePacer {
    min_interval_ns: i64,
    last_accepted_pts_ns: Option<i64>,
}

impl FramePacer {
    pub fn new(fps_cap: u32) -> Self {
        let min_interval_ns = if fps_cap == 0 {
            0
        } else {
            // Allow 12% jitter headroom so 120Hz VSync frames (~8.33ms) aren't accidentally dropped.
            let exact = 1_000_000_000i64 / (fps_cap as i64);
            (exact * 88) / 100
        };
        Self {
            min_interval_ns,
            last_accepted_pts_ns: None,
        }
    }

    /// Returns `Some(monotonic_pts_ns)` if this frame should be encoded, or `None` if it
    /// arrived too soon after the previous frame under `fps_cap`.
    pub fn accept(&mut self, pts_ns: i64) -> Option<i64> {
        let pts_ns = pts_ns.max(0);
        match self.last_accepted_pts_ns {
            None => {
                self.last_accepted_pts_ns = Some(pts_ns);
                Some(pts_ns)
            }
            Some(prev) => {
                if self.min_interval_ns > 0 && pts_ns.saturating_sub(prev) < self.min_interval_ns {
                    return None;
                }
                let monotonic = if pts_ns <= prev { prev + 1_000_000 } else { pts_ns };
                self.last_accepted_pts_ns = Some(monotonic);
                Some(monotonic)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_clock_anchors_and_clamps() {
        let clock = MasterClock::new();
        assert_eq!(clock.to_pts_ns(50_000), 0);
        assert_eq!(clock.to_pts_ns(60_000), 1_000_000); // 1 ms
        // Slightly earlier audio packet before origin clamps cleanly to 0
        assert_eq!(clock.to_pts_ns(49_500), 0);
    }

    #[test]
    fn qpc_conversion_does_not_overflow() {
        // 10 MHz QPC frequency, 100 days of uptime
        let freq = 10_000_000i64;
        let ticks = freq * 86_400 * 100;
        assert_eq!(MasterClock::qpc_ticks_to_100ns(ticks, freq), ticks);
    }

    #[test]
    fn frame_pacer_enforces_cap_with_jitter_headroom() {
        let mut pacer = FramePacer::new(60); // exact 16.66ms, headroom ~14.66ms
        assert_eq!(pacer.accept(0), Some(0));
        assert_eq!(pacer.accept(5_000_000), None); // 5ms too soon
        assert_eq!(pacer.accept(16_000_000), Some(16_000_000)); // 16ms accepted
    }
}
