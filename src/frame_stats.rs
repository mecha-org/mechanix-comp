//! Opt-in per-output frame statistics (`MECHANIX_FRAME_STATS=1`).

use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(5);
/// No present for this long: the window restarts at the next present.
const IDLE_GAP: Duration = Duration::from_secs(1);

/// Whether `MECHANIX_FRAME_STATS=1` is set; read once by the caller at startup.
pub fn enabled_from_env() -> bool {
    std::env::var("MECHANIX_FRAME_STATS").is_ok_and(|v| v == "1")
}

pub struct FrameStats {
    output: String,
    kind: &'static str,
    window_start: Instant,
    last_present: Option<Instant>,
    presented: u32,
    render_ms: Vec<f64>,
}

impl FrameStats {
    pub fn new(output: String, kind: &'static str, start: Instant) -> Self {
        Self {
            output,
            kind,
            window_start: start,
            last_present: None,
            presented: 0,
            render_ms: Vec::new(),
        }
    }

    /// Relabel the reports with the renderer now in use.
    pub fn set_kind(&mut self, kind: &'static str) {
        self.kind = kind;
    }

    /// Wall time of `render_frame` + `queue_frame`; only frames with damage count.
    pub fn record_render(&mut self, cpu: Duration, damaged: bool) {
        if damaged {
            self.render_ms.push(cpu.as_secs_f64() * 1000.0);
        }
    }

    pub fn record_present(&mut self, at: Instant) {
        // After an idle gap, drop the partial window and start fresh at this present.
        let since = self.last_present.unwrap_or(self.window_start);
        if at.saturating_duration_since(since) > IDLE_GAP {
            self.window_start = at;
            self.presented = 0;
            self.render_ms.clear();
        }
        self.last_present = Some(at);
        self.presented += 1;
    }

    /// A report line once the 5 s window has elapsed; resets the window.
    pub fn take_report(&mut self, now: Instant) -> Option<String> {
        let elapsed = now.saturating_duration_since(self.window_start);
        if elapsed < WINDOW {
            return None;
        }
        self.render_ms.sort_by(|a, b| a.total_cmp(b));
        let pct = |p: f64| -> f64 {
            let n = self.render_ms.len();
            if n == 0 {
                return 0.0;
            }
            let idx = ((p * n as f64).ceil() as usize).clamp(1, n) - 1;
            self.render_ms[idx]
        };
        let line = format!(
            "frame-stats: output={} renderer={} presented={} fps={:.1} render_ms_p50={:.2} render_ms_p95={:.2}",
            self.output,
            self.kind,
            self.presented,
            self.presented as f64 / elapsed.as_secs_f64(),
            pct(0.50),
            pct(0.95),
        );
        self.window_start = now;
        self.presented = 0;
        self.render_ms.clear();
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(t0: Instant) -> FrameStats {
        FrameStats::new("DSI-1".into(), "gles", t0)
    }

    #[test]
    fn report_every_five_seconds() {
        let t0 = Instant::now();
        let mut s = stats(t0);
        s.record_present(t0);
        assert!(s.take_report(t0 + Duration::from_millis(4900)).is_none());
        assert!(s.take_report(t0 + Duration::from_secs(5)).is_some());
        // Window reset: nothing until another 5 s.
        assert!(s.take_report(t0 + Duration::from_millis(9900)).is_none());
        let line = s.take_report(t0 + Duration::from_secs(10)).unwrap();
        assert!(line.contains("presented=0"), "{line}");
    }

    #[test]
    fn idle_gap_restarts_window() {
        let t0 = Instant::now();
        let mut s = stats(t0);
        s.record_present(t0);
        let t1 = t0 + Duration::from_secs(30);
        // The first present after the gap must not report the idle time.
        s.record_present(t1);
        assert!(s.take_report(t1).is_none());
        for i in 1..250u64 {
            s.record_present(t1 + Duration::from_millis(i * 20));
        }
        let line = s.take_report(t1 + Duration::from_secs(5)).unwrap();
        assert!(line.contains("fps=50.0"), "{line}");
        assert!(line.contains("presented=250"), "{line}");
    }

    #[test]
    fn fps_counts_presents_only() {
        let t0 = Instant::now();
        let mut s = stats(t0);
        for _ in 0..250 {
            s.record_present(t0);
        }
        for _ in 0..40 {
            s.record_render(Duration::from_millis(3), true);
        }
        let line = s.take_report(t0 + Duration::from_secs(5)).unwrap();
        assert!(line.contains("fps=50.0"), "{line}");
        assert!(line.contains("presented=250"), "{line}");
    }

    #[test]
    fn percentiles() {
        let t0 = Instant::now();
        let mut s = stats(t0);
        for ms in 1..=100u64 {
            s.record_render(Duration::from_millis(ms), true);
        }
        s.record_render(Duration::from_millis(900), false);
        let line = s.take_report(t0 + Duration::from_secs(5)).unwrap();
        let get = |key: &str| -> f64 {
            line.split(key)
                .nth(1)
                .unwrap()
                .split(' ')
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };
        let p50 = get("render_ms_p50=");
        let p95 = get("render_ms_p95=");
        assert!((50.0..=51.0).contains(&p50), "{line}");
        assert!((95.0..=96.0).contains(&p95), "{line}");
    }

    #[test]
    fn set_kind_relabels_next_report() {
        let t0 = Instant::now();
        let mut s = stats(t0);
        s.set_kind("etna");
        let line = s.take_report(t0 + Duration::from_secs(5)).unwrap();
        assert!(line.contains(" renderer=etna "), "{line}");
    }

    #[test]
    fn line_format_exact() {
        let t0 = Instant::now();
        let mut s = FrameStats::new("DSI-1".into(), "etna", t0);
        for _ in 0..10 {
            s.record_present(t0);
        }
        s.record_render(Duration::from_millis(4), true);
        let line = s.take_report(t0 + Duration::from_secs(5)).unwrap();
        assert_eq!(
            line,
            "frame-stats: output=DSI-1 renderer=etna presented=10 fps=2.0 render_ms_p50=4.00 render_ms_p95=4.00"
        );
    }
}
