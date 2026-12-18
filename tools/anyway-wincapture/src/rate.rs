// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The stream's rate against QPC, per window: a least-squares line through
//! (QPC time, device position) of every packet in the window.

/// One window's fit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    /// QPC time of the window's first packet, in 100 ns units.
    pub start_100ns: u64,
    pub packets: usize,
    /// Frames per second.
    pub rate: f64,
}

impl Window {
    pub fn ppm(&self, nominal: f64) -> f64 {
        (self.rate / nominal - 1.0) * 1e6
    }
}

pub struct Rate {
    window_100ns: u64,
    points: Vec<(u64, u64)>,
    pub windows: Vec<Window>,
}

impl Rate {
    /// Sized up front for a packet a millisecond and 4,096 windows, so
    /// that `packet`, called on the capture thread, does not allocate in
    /// a normal run.
    pub fn new(window_seconds: f64) -> Rate {
        let per_window = (window_seconds * 1000.0).clamp(16.0, 1_048_576.0) as usize;
        Rate {
            window_100ns: (window_seconds * 1e7).max(1.0) as u64,
            points: Vec::with_capacity(per_window),
            windows: Vec::with_capacity(4096),
        }
    }

    /// A packet whose first frame is at `position`, captured at `qpc_100ns`.
    pub fn packet(&mut self, qpc_100ns: u64, position: u64) {
        if let Some(&(t0, _)) = self.points.first() {
            if qpc_100ns.saturating_sub(t0) >= self.window_100ns {
                self.close();
            }
        }
        self.points.push((qpc_100ns, position));
    }

    pub fn finish(&mut self) {
        // A partial last window is dropped: it would be noisier.
        self.points.clear();
    }

    fn close(&mut self) {
        if let Some(w) = fit(&self.points) {
            self.windows.push(w);
        }
        self.points.clear();
    }
}

/// Least-squares frames per second through the points.
pub fn fit(points: &[(u64, u64)]) -> Option<Window> {
    if points.len() < 3 {
        return None;
    }
    let (t0, p0) = points[0];
    let n = points.len() as f64;
    let xs = points.iter().map(|&(t, _)| (t - t0) as f64 * 1e-7);
    let ys = points.iter().map(|&(_, p)| p as f64 - p0 as f64);
    let mx = xs.clone().sum::<f64>() / n;
    let my = ys.clone().sum::<f64>() / n;
    let (mut sxy, mut sxx) = (0.0, 0.0);
    for (x, y) in xs.zip(ys) {
        sxy += (x - mx) * (y - my);
        sxx += (x - mx) * (x - mx);
    }
    (sxx > 0.0).then(|| Window {
        start_100ns: t0,
        packets: points.len(),
        rate: sxy / sxx,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_steady_rate_is_found_through_jitter() {
        let mut r = Rate::new(10.0);
        let rate = 48_000.0 * (1.0 + 100e-6);
        // 10 ms packets for 35 s, timestamps jittered by up to ±20 us.
        for i in 0..3500u64 {
            let t = i as f64 * 0.01;
            let jitter = ((i * 7919) % 41) as f64 - 20.0; // us
            r.packet(((t + jitter * 1e-6) * 1e7) as u64, (t * rate) as u64);
        }
        r.finish();
        assert_eq!(r.windows.len(), 3);
        for w in &r.windows {
            assert!((w.ppm(48_000.0) - 100.0).abs() < 0.5, "{}", w.ppm(48_000.0));
        }
    }
}
