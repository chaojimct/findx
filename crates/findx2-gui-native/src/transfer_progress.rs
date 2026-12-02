//! Batch transfer speed / ETA: a 4-second sliding window, a 1.5-second stall
//! signal and a 100-hour ETA cap. Pure millisecond-based math so it is fully
//! unit tested; the UI feeds it monotonic `elapsed().as_millis()`.
use std::collections::VecDeque;

pub const WINDOW_MS: u64 = 4_000;
pub const STALL_MS: u64 = 1_500;
pub const MAX_ETA_SECS: f64 = 100.0 * 3600.0;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TransferReport {
    pub speed_bps: f64,
    /// 剩余秒数；None = 未知（无速度或没有总量）。
    pub eta_secs: Option<f64>,
    /// 进度超过 STALL_MS 没有变化。
    pub stalled: bool,
}

#[derive(Debug, Default)]
pub struct SpeedMeter {
    samples: VecDeque<(u64, u64)>,
    last_bytes: u64,
    last_change_ms: u64,
    started: bool,
}

impl SpeedMeter {
    pub fn reset(&mut self, now_ms: u64) {
        self.samples.clear();
        self.samples.push_back((now_ms, 0));
        self.last_bytes = 0;
        self.last_change_ms = now_ms;
        self.started = true;
    }

    /// 记录一次进度（字节）。只在总量增加时更新「最后变化时间」。
    pub fn observe(&mut self, now_ms: u64, done_bytes: u64) {
        if !self.started {
            self.reset(now_ms);
        }
        if done_bytes != self.last_bytes {
            self.last_bytes = done_bytes;
            self.last_change_ms = now_ms;
        }
        self.samples.push_back((now_ms, done_bytes));
        // 只保留 4s 窗口 + 一个稍早的样本（用于跨窗口差分）。
        let cutoff = now_ms.saturating_sub(WINDOW_MS);
        while self.samples.len() > 2 && self.samples[1].0 < cutoff {
            self.samples.pop_front();
        }
    }

    /// 窗口内平均速度（bytes/sec）。样本不足/时间差为 0 时为 0。
    pub fn speed_bps(&self) -> f64 {
        let Some(&(first_t, first_b)) = self.samples.front() else {
            return 0.0;
        };
        let Some(&(last_t, last_b)) = self.samples.back() else {
            return 0.0;
        };
        let dt = last_t.saturating_sub(first_t) as f64 / 1000.0;
        if dt <= 0.0 || last_b <= first_b {
            return 0.0;
        }
        (last_b - first_b) as f64 / dt
    }

    pub fn stalled(&self, now_ms: u64) -> bool {
        self.started && now_ms.saturating_sub(self.last_change_ms) >= STALL_MS
    }

    pub fn report(&self, now_ms: u64, total_bytes: u64) -> TransferReport {
        let speed = self.speed_bps();
        let remaining = total_bytes.saturating_sub(self.last_bytes);
        let eta = if speed > 0.0 && remaining > 0 {
            Some((remaining as f64 / speed).min(MAX_ETA_SECS))
        } else if remaining == 0 && total_bytes > 0 {
            Some(0.0)
        } else {
            None
        };
        TransferReport {
            speed_bps: speed,
            eta_secs: eta,
            stalled: self.stalled(now_ms),
        }
    }
}

pub fn format_speed(bps: f64) -> String {
    if bps <= 0.0 {
        return String::new();
    }
    let (value, unit) = if bps >= 1024.0 * 1024.0 * 1024.0 {
        (bps / (1024.0 * 1024.0 * 1024.0), "GB/s")
    } else if bps >= 1024.0 * 1024.0 {
        (bps / (1024.0 * 1024.0), "MB/s")
    } else if bps >= 1024.0 {
        (bps / 1024.0, "KB/s")
    } else {
        (bps, "B/s")
    };
    format!("{value:.1} {unit}")
}

pub fn format_eta(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return String::new();
    }
    let secs = secs.min(MAX_ETA_SECS).round() as u64;
    if secs >= 3600 {
        format!("{}小时{:02}分", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}分{:02}秒", secs / 60, secs % 60)
    } else {
        format!("{secs}秒")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_uses_the_four_second_window() {
        let mut m = SpeedMeter::default();
        m.reset(0);
        m.observe(1_000, 1_000);
        m.observe(2_000, 3_000);
        m.observe(3_000, 5_000);
        // (5000-0)/3s ≈ 1666 B/s
        assert!((m.speed_bps() - 5_000.0 / 3.0).abs() < 1.0);
        // 老样本被移出 4s 窗口。
        m.observe(9_000, 10_000);
        assert!(m.speed_bps() > 0.0);
        // 窗口外只保留一个「稍早」样本用于差分，其余已淘汰。
        assert!(m.samples.len() <= 3);
    }

    #[test]
    fn stall_is_1_5_seconds_without_progress() {
        let mut m = SpeedMeter::default();
        m.reset(0);
        m.observe(1_000, 100);
        assert!(!m.stalled(2_400));
        assert!(m.stalled(2_500));
        // 相同字节数不算变化。
        m.observe(2_600, 100);
        assert!(m.stalled(2_700));
        m.observe(2_800, 200);
        assert!(!m.stalled(2_800));
    }

    #[test]
    fn eta_is_capped_at_100_hours() {
        let mut m = SpeedMeter::default();
        m.reset(0);
        m.observe(1_000, 1);
        let report = m.report(1_000, u64::MAX);
        assert_eq!(report.eta_secs, Some(MAX_ETA_SECS));
    }

    #[test]
    fn completed_total_reports_zero_eta_and_unknown_without_speed() {
        let mut m = SpeedMeter::default();
        m.reset(0);
        m.observe(1_000, 100);
        assert_eq!(m.report(1_000, 100).eta_secs, Some(0.0));
        let empty = SpeedMeter::default();
        assert_eq!(empty.report(0, 100).eta_secs, None);
    }

    #[test]
    fn formatters() {
        assert_eq!(format_speed(1536.0), "1.5 KB/s");
        assert_eq!(format_eta(65.0), "1分05秒");
        assert_eq!(format_eta(3600.0), "1小时00分");
    }
}
