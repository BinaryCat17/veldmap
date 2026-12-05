//! Bounded-memory zonal statistics accumulator supporting exact streaming
//! weighted moments (`Unweighted` and `cos(lat)` geographic weighting) and
//! OOM-safe quantile estimation (`min`, `p10`, `p25`, `median`, `p75`, `p90`,
//! `max`).
//!
//! Collects exact `(value, weight)` samples up to [`EXACT_SAMPLE_CAP`], then
//! seamlessly transitions to a deterministic weighted reservoir of size
//! [`RESERVOIR_CAP`] (`~1 MiB` per polygon) so full-scene AOIs cannot OOM while
//! keeping `min`, `max`, `mean`, `std_dev`, and pixel counts 100% exact.

use super::types::PolygonZonalStats;

/// Maximum exact `(value, weight)` pairs retained before switching to
/// bounded-memory deterministic weighted reservoir sampling (~2 MiB/polygon).
pub(crate) const EXACT_SAMPLE_CAP: usize = 131_072;

/// Fixed reservoir capacity once [`EXACT_SAMPLE_CAP`] is exceeded (~1 MiB/polygon).
pub(crate) const RESERVOIR_CAP: usize = 65_536;

/// Deterministic xorshift64* PRNG (zero external RNG dependencies) so
/// approximate quantiles on very large AOIs are reproducible across runs.
#[derive(Clone, Debug)]
struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    fn seeded(seed: u64) -> Self {
        Self {
            state: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
        }
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform open-interval float in `(0, 1)`.
    #[inline]
    fn next_open01(&mut self) -> f64 {
        let bits = self.next_u64() >> 11;
        ((bits as f64) + 0.5) / ((1u64 << 53) as f64)
    }
}

/// Bounded-memory weighted zonal accumulator for one polygon in one epoch.
pub(crate) struct ZonalAccumulator {
    area_m2: f64,
    valid_px: u64,
    qa_masked_px: u64,
    nodata_px: u64,
    sum_w: f64,
    mean: f64,
    m2: f64,
    min_val: f64,
    max_val: f64,
    /// Exact `(value, weight)` samples while `approximate == false`;
    /// binary min-heap parallel to `reservoir_keys` while `approximate == true`.
    samples: Vec<(f64, f64)>,
    /// Binary min-heap of A-Res log-space keys (`ln(u) / w`), populated only
    /// after switching to approximate mode (minimum key always at index `0`).
    reservoir_keys: Vec<f64>,
    approximate: bool,
    rng: XorShift64,
}

impl ZonalAccumulator {
    pub(crate) fn new(area_m2: f64, seed: u64) -> Self {
        Self {
            area_m2,
            valid_px: 0,
            qa_masked_px: 0,
            nodata_px: 0,
            sum_w: 0.0,
            mean: 0.0,
            m2: 0.0,
            min_val: f64::INFINITY,
            max_val: f64::NEG_INFINITY,
            samples: Vec::new(),
            reservoir_keys: Vec::new(),
            approximate: false,
            rng: XorShift64::seeded(seed),
        }
    }

    #[inline]
    pub(crate) fn push_qa_masked(&mut self) {
        self.qa_masked_px = self.qa_masked_px.saturating_add(1);
    }

    #[inline]
    pub(crate) fn push_nodata(&mut self) {
        self.nodata_px = self.nodata_px.saturating_add(1);
    }

    /// Record one valid finite physical sample `value` with positive `weight`
    /// (`1.0` for `WeightMode::Unweighted`, `cos(lat_rad)` for `WeightMode::CosLat`).
    pub(crate) fn push_valid(&mut self, value: f64, weight: f64) {
        if !value.is_finite() {
            self.push_nodata();
            return;
        }
        let w = if weight.is_finite() && weight > 0.0 {
            weight
        } else {
            return self.push_nodata();
        };
        self.valid_px = self.valid_px.saturating_add(1);
        if value < self.min_val {
            self.min_val = value;
        }
        if value > self.max_val {
            self.max_val = value;
        }
        // West's numerically stable online weighted Welford update.
        let next_sum_w = self.sum_w + w;
        let delta = value - self.mean;
        self.mean += (w / next_sum_w) * delta;
        let delta2 = value - self.mean;
        self.m2 += w * delta * delta2;
        self.sum_w = next_sum_w;

        if !self.approximate {
            if self.samples.len() < EXACT_SAMPLE_CAP {
                self.samples.push((value, w));
                return;
            }
            self.transition_to_reservoir();
        }
        self.insert_reservoir(value, w);
    }

    /// Transition from exact buffer (`EXACT_SAMPLE_CAP`) to fixed-size A-Res
    /// weighted reservoir (`RESERVOIR_CAP`).
    fn transition_to_reservoir(&mut self) {
        let existing = std::mem::take(&mut self.samples);
        self.approximate = true;
        let mut keyed: Vec<(f64, f64, f64)> = existing
            .into_iter()
            .map(|(v, w)| {
                let u = self.rng.next_open01();
                // log-space A-Res key: ln(u) / w (monotone in u^(1/w), avoids underflow).
                let key = u.ln() / w;
                (key, v, w)
            })
            .collect();
        // Keep the top `RESERVOIR_CAP` largest keys.
        let keep = RESERVOIR_CAP.min(keyed.len());
        if keep < keyed.len() {
            let split = keyed.len() - keep;
            keyed.select_nth_unstable_by(split, |a, b| a.0.total_cmp(&b.0));
            keyed.drain(..split);
        }
        self.samples = Vec::with_capacity(keep);
        self.reservoir_keys = Vec::with_capacity(keep);
        for (k, v, w) in keyed {
            self.reservoir_keys.push(k);
            self.samples.push((v, w));
        }
        // Build binary min-heap in O(K) so index 0 always holds the smallest key.
        for i in (0..self.reservoir_keys.len() / 2).rev() {
            self.sift_down(i);
        }
    }

    #[inline]
    fn sift_down(&mut self, mut idx: usize) {
        let len = self.reservoir_keys.len();
        loop {
            let left = idx * 2 + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let smallest = if right < len && self.reservoir_keys[right] < self.reservoir_keys[left]
            {
                right
            } else {
                left
            };
            if self.reservoir_keys[smallest] < self.reservoir_keys[idx] {
                self.reservoir_keys.swap(idx, smallest);
                self.samples.swap(idx, smallest);
                idx = smallest;
            } else {
                break;
            }
        }
    }

    fn insert_reservoir(&mut self, value: f64, weight: f64) {
        if self.reservoir_keys.is_empty() {
            return;
        }
        let u = self.rng.next_open01();
        let key = u.ln() / weight;
        if key > self.reservoir_keys[0] {
            self.reservoir_keys[0] = key;
            self.samples[0] = (value, weight);
            self.sift_down(0);
        }
    }

    /// Finalize accumulated counts, moments, and quantiles into
    /// [`PolygonZonalStats`].
    pub(crate) fn finish(mut self) -> PolygonZonalStats {
        if self.valid_px == 0 || self.sum_w <= 0.0 || !self.mean.is_finite() {
            return PolygonZonalStats {
                valid_px: 0,
                qa_masked_px: self.qa_masked_px,
                nodata_px: self.nodata_px,
                area_m2: self.area_m2,
                quantiles_approx: self.approximate,
                ..PolygonZonalStats::default()
            };
        }

        // Population weighted standard deviation (`sqrt(m2 / sum_w)`),
        // matching GDAL/QGIS zonal conventions.
        let std_dev = if self.valid_px <= 1 {
            0.0
        } else {
            (self.m2 / self.sum_w).max(0.0).sqrt()
        };

        // In approximate mode, A-Res already sampled each item proportional to
        // its weight `w`, so reservoir samples have uniform unit weight `1.0`
        // for empirical quantile estimation. In exact mode, use exact weights.
        self.samples.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let use_weights = !self.approximate;
        let q = |p: f64| weighted_quantile(&self.samples, p, use_weights);

        PolygonZonalStats {
            valid_px: self.valid_px,
            qa_masked_px: self.qa_masked_px,
            nodata_px: self.nodata_px,
            sum_w: self.sum_w,
            area_m2: self.area_m2,
            quantiles_approx: self.approximate,
            mean: Some(self.mean),
            median: q(0.50),
            std_dev: Some(std_dev),
            min: Some(self.min_val),
            max: Some(self.max_val),
            p10: q(0.10),
            p25: q(0.25),
            p75: q(0.75),
            p90: q(0.90),
        }
    }
}

/// Compute quantile `p in [0, 1]` over sorted `(value, weight)` samples.
///
/// When `use_weights == false` (approximate A-Res reservoir mode), uses R
/// type-7 linear interpolation between order statistics (`i = p * (n - 1)`).
/// When `use_weights == true` (exact mode), interpolates linearly over
/// cumulative midpoint weights (Hazen midpoints when weights are equal) so
/// `p = 0.5` returns the exact weighted median.
fn weighted_quantile(sorted: &[(f64, f64)], p: f64, use_weights: bool) -> Option<f64> {
    let n = sorted.len();
    if n == 0 {
        return None;
    }
    if n == 1 {
        return Some(sorted[0].0);
    }
    let p = p.clamp(0.0, 1.0);
    if !use_weights {
        let pos = p * ((n - 1) as f64);
        let lo = (pos.floor() as usize).min(n - 1);
        let hi = (lo + 1).min(n - 1);
        let frac = pos - (lo as f64);
        return Some(sorted[lo].0 + frac * (sorted[hi].0 - sorted[lo].0));
    }

    let total_w: f64 = sorted.iter().map(|&(_, w)| w).sum();
    if !(total_w.is_finite() && total_w > 0.0) {
        return None;
    }
    let target = p * total_w;
    let mut cum = 0.0_f64;
    let mut prev_mid = 0.0_f64;
    let mut prev_val = sorted[0].0;
    for (idx, &(val, w)) in sorted.iter().enumerate() {
        let mid = cum + 0.5 * w;
        if idx == 0 {
            if target <= mid {
                return Some(val);
            }
        } else if target <= mid {
            let span = mid - prev_mid;
            let frac = if span > 0.0 {
                ((target - prev_mid) / span).clamp(0.0, 1.0)
            } else {
                0.0
            };
            return Some(prev_val + frac * (val - prev_val));
        }
        cum += w;
        prev_mid = mid;
        prev_val = val;
    }
    Some(sorted[n - 1].0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_unweighted_moments_and_quantiles() {
        let mut acc = ZonalAccumulator::new(100.0, 1);
        for v in [10.0, 20.0, 30.0, 40.0, 50.0] {
            acc.push_valid(v, 1.0);
        }
        acc.push_qa_masked();
        acc.push_nodata();
        let st = acc.finish();
        assert_eq!(st.valid_px, 5);
        assert_eq!(st.qa_masked_px, 1);
        assert_eq!(st.nodata_px, 1);
        assert!(!st.quantiles_approx);
        assert!((st.mean.unwrap() - 30.0).abs() < 1e-12);
        assert!((st.median.unwrap() - 30.0).abs() < 1e-12);
        assert!((st.min.unwrap() - 10.0).abs() < 1e-12);
        assert!((st.max.unwrap() - 50.0).abs() < 1e-12);
        assert!((st.std_dev.unwrap() - 200.0_f64.sqrt()).abs() < 1e-12);
    }

    #[test]
    fn weighted_cos_lat_moments_differ_from_unweighted() {
        let mut acc = ZonalAccumulator::new(100.0, 2);
        // Equator pixel (w = 1.0, val = 1.0) vs 60 deg lat pixel (w = 0.5, val = 4.0)
        // Weighted mean = (1*1 + 0.5*4) / 1.5 = 2.0 (unweighted would be 2.5).
        acc.push_valid(1.0, 1.0);
        acc.push_valid(4.0, 0.5);
        let st = acc.finish();
        assert!((st.mean.unwrap() - 2.0).abs() < 1e-12);
    }

    #[test]
    fn large_stream_switches_to_bounded_reservoir_without_oom() {
        let mut acc = ZonalAccumulator::new(1_000_000.0, 42);
        let n = EXACT_SAMPLE_CAP + 5_000;
        for i in 0..n {
            acc.push_valid(i as f64, 1.0);
        }
        let st = acc.finish();
        assert_eq!(st.valid_px, n as u64);
        assert!(st.quantiles_approx);
        let expected_mean = ((n - 1) as f64) * 0.5;
        assert!((st.mean.unwrap() - expected_mean).abs() < 1e-6);
        assert!((st.min.unwrap() - 0.0).abs() < 1e-12);
        assert!((st.max.unwrap() - ((n - 1) as f64)).abs() < 1e-12);
        // Approximate median should be within 2% of exact midpoint.
        assert!((st.median.unwrap() - expected_mean).abs() < expected_mean * 0.02);
    }
}
