//! Time estimates: per format group, encode time is modeled as `a + b * bytes` (per worker),
//! fitted with exponentially weighted least squares from measured encodes.

use serde::{Deserialize, Serialize};

use crate::formats::Group;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GroupModel {
    sw: f64,
    sx: f64,
    sy: f64,
    sxx: f64,
    sxy: f64,
    pub samples: u64,
    default_a: f64,
    default_b: f64,
}

const DECAY: f64 = 0.995;

impl GroupModel {
    fn new(a: f64, mb_per_s: f64) -> Self {
        GroupModel { sw: 0.0, sx: 0.0, sy: 0.0, sxx: 0.0, sxy: 0.0, samples: 0, default_a: a, default_b: 1.0 / (mb_per_s * 1_048_576.0) }
    }

    pub fn add(&mut self, bytes: u64, secs: f64) {
        let x = bytes as f64;
        self.sw = self.sw * DECAY + 1.0;
        self.sx = self.sx * DECAY + x;
        self.sy = self.sy * DECAY + secs;
        self.sxx = self.sxx * DECAY + x * x;
        self.sxy = self.sxy * DECAY + x * secs;
        self.samples += 1;
    }

    /// (a, b) coefficients.
    pub fn coef(&self) -> (f64, f64) {
        if self.samples == 0 {
            return (self.default_a, self.default_b);
        }
        let denom = self.sw * self.sxx - self.sx * self.sx;
        if self.samples >= 3 && denom > 1e-9 * self.sxx.max(1.0) * self.sw {
            let b = (self.sw * self.sxy - self.sx * self.sy) / denom;
            let a = (self.sy - b * self.sx) / self.sw;
            if b > 0.0 && a >= 0.0 {
                return (a, b);
            }
        }
        // Proportional fallback.
        if self.sx > 0.0 { (0.0, self.sy / self.sx) } else { (self.sy / self.sw, self.default_b) }
    }

    pub fn predict(&self, files: u64, bytes: u64) -> f64 {
        let (a, b) = self.coef();
        a * files as f64 + b * bytes as f64
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RateModel {
    pub groups: [GroupModel; 3],
}

impl Default for RateModel {
    fn default() -> Self {
        RateModel {
            groups: [
                GroupModel::new(0.03, 12.0), // JPEG transcode
                GroupModel::new(0.05, 1.0),  // lossless still at e7
                GroupModel::new(0.05, 0.6),  // animated
            ],
        }
    }
}

impl RateModel {
    pub fn add(&mut self, g: Group, bytes: u64, secs: f64) {
        if secs.is_finite() && secs > 0.0 {
            self.groups[g.index()].add(bytes, secs);
        }
    }

    pub fn predict(&self, g: Group, files: u64, bytes: u64) -> f64 {
        self.groups[g.index()].predict(files, bytes)
    }

    /// Seconds of single-worker time for remaining work; unknown archive bytes use a JPEG/lossless mix.
    pub fn predict_work(&self, w: &Work) -> f64 {
        let mut t = 0.0;
        for g in Group::ALL {
            let (n, b) = w.groups[g.index()];
            t += self.predict(g, n, b);
        }
        if w.unlisted_bytes > 0 {
            let mix = 0.5 * self.predict(Group::Jpeg, 0, w.unlisted_bytes) + 0.5 * self.predict(Group::Lossless, 0, w.unlisted_bytes);
            t += mix;
        }
        t
    }
}

/// Remaining work: (files, bytes) per group plus bytes of archives not listed yet.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Work {
    pub groups: [(u64, u64); 3],
    pub unlisted_bytes: u64,
}

impl Work {
    pub fn files(&self) -> u64 {
        self.groups.iter().map(|g| g.0).sum()
    }
    pub fn bytes(&self) -> u64 {
        self.groups.iter().map(|g| g.1).sum::<u64>() + self.unlisted_bytes
    }
    pub fn add(&mut self, g: Group, bytes: u64) {
        let e = &mut self.groups[g.index()];
        e.0 += 1;
        e.1 += bytes;
    }
    pub fn sub(&mut self, g: Group, bytes: u64) {
        let e = &mut self.groups[g.index()];
        e.0 = e.0.saturating_sub(1);
        e.1 = e.1.saturating_sub(bytes);
    }
    pub fn is_empty(&self) -> bool {
        self.files() == 0 && self.unlisted_bytes == 0
    }
}

/// Wall-clock estimate for `secs` of work spread over `workers` (bounded by the number of files).
pub fn wall_time(secs: f64, workers: usize, files: u64) -> f64 {
    let par = (workers as u64).min(files.max(1)).max(1) as f64;
    secs / par
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_linear() {
        let mut m = GroupModel::new(0.1, 1.0);
        for i in 1..50u64 {
            let bytes = i * 100_000;
            m.add(bytes, 0.02 + bytes as f64 * 1e-7);
        }
        let (a, b) = m.coef();
        assert!((a - 0.02).abs() < 1e-3, "a={a}");
        assert!((b - 1e-7).abs() < 1e-9, "b={b}");
    }

    #[test]
    fn wall() {
        assert_eq!(wall_time(10.0, 4, 100), 2.5);
        assert_eq!(wall_time(10.0, 4, 1), 10.0);
    }
}
