//! Mergeable log-linear latency histogram with microsecond resolution.

/// Exact 1-us bucket count covering `[0, 1024)` us.
const DIRECT_BUCKETS: usize = 1024;
/// Sub-buckets per power-of-two decade starting at `2^10 = 1024`.
const SUB_BUCKETS: usize = 64;
/// Number of power-of-two decades (`2^10 .. 2^24`, i.e. 1 ms .. ~16.77 s).
const DECADE_COUNT: usize = 14;
const MIN_DECADE_BIT: u32 = 10;
const MAX_DECADE_BIT: u32 = MIN_DECADE_BIT + (DECADE_COUNT as u32);
const NUM_BUCKETS: usize = DIRECT_BUCKETS + DECADE_COUNT * SUB_BUCKETS + 1;

/// Percentile summary extracted from a [`LatencyHistogram`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HistogramSummary {
    pub count: u64,
    pub min_us: u64,
    pub mean_us: f64,
    pub p50_us: u64,
    pub p90_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub p999_us: u64,
    pub max_us: u64,
}

/// Fixed-memory mergeable log-linear histogram over microsecond latencies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatencyHistogram {
    buckets: Vec<u64>,
    count: u64,
    sum_us: u128,
    min_us: u64,
    max_us: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyHistogram {
    /// Allocate an empty histogram.
    pub fn new() -> Self {
        Self {
            buckets: vec![0u64; NUM_BUCKETS],
            count: 0,
            sum_us: 0,
            min_us: u64::MAX,
            max_us: 0,
        }
    }

    /// Map a microsecond latency sample to its bucket index.
    #[inline]
    pub fn bucket_index(value_us: u64) -> usize {
        if value_us < DIRECT_BUCKETS as u64 {
            return value_us as usize;
        }
        let bit = 63 - value_us.leading_zeros();
        if bit >= MAX_DECADE_BIT {
            return NUM_BUCKETS - 1;
        }
        let decade = (bit - MIN_DECADE_BIT) as usize;
        let base = 1u64 << bit;
        let sub = (((value_us - base) * (SUB_BUCKETS as u64)) >> bit) as usize;
        DIRECT_BUCKETS + decade * SUB_BUCKETS + sub.min(SUB_BUCKETS - 1)
    }

    #[inline]
    fn bucket_midpoint(idx: usize, min_us: u64, max_us: u64) -> u64 {
        if idx < DIRECT_BUCKETS {
            return (idx as u64).clamp(min_us, max_us);
        }
        if idx >= NUM_BUCKETS - 1 {
            return max_us;
        }
        let offset = idx - DIRECT_BUCKETS;
        let decade = offset / SUB_BUCKETS;
        let sub = offset % SUB_BUCKETS;
        let bit = MIN_DECADE_BIT + (decade as u32);
        let base = 1u64 << bit;
        let step = base / (SUB_BUCKETS as u64);
        let mid = base + (sub as u64) * step + (step / 2);
        mid.clamp(min_us, max_us)
    }

    /// Record a single sample in microseconds.
    #[inline]
    pub fn record(&mut self, value_us: u64) {
        let idx = Self::bucket_index(value_us);
        self.buckets[idx] += 1;
        self.count += 1;
        self.sum_us += u128::from(value_us);
        if value_us < self.min_us {
            self.min_us = value_us;
        }
        if value_us > self.max_us {
            self.max_us = value_us;
        }
    }

    /// Merge another histogram's samples into `self`.
    pub fn merge(&mut self, other: &Self) {
        if other.count == 0 {
            return;
        }
        for (dst, src) in self.buckets.iter_mut().zip(other.buckets.iter()) {
            *dst += *src;
        }
        self.count += other.count;
        self.sum_us += other.sum_us;
        if other.min_us < self.min_us {
            self.min_us = other.min_us;
        }
        if other.max_us > self.max_us {
            self.max_us = other.max_us;
        }
    }

    /// Number of recorded samples.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Minimum observed value (`0` when empty).
    pub fn min(&self) -> u64 {
        if self.count == 0 {
            0
        } else {
            self.min_us
        }
    }

    /// Maximum observed value (`0` when empty).
    pub fn max(&self) -> u64 {
        if self.count == 0 {
            0
        } else {
            self.max_us
        }
    }

    /// Arithmetic mean across all recorded samples (`0.0` when empty).
    pub fn mean(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            (self.sum_us as f64) / (self.count as f64)
        }
    }

    /// Approximate percentile in `[0.0, 100.0]`.
    pub fn percentile(&self, p: f64) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let clamped = p.clamp(0.0, 100.0);
        if clamped <= 0.0 {
            return self.min_us;
        }
        if clamped >= 100.0 {
            return self.max_us;
        }
        let target = ((clamped / 100.0) * (self.count as f64))
            .ceil()
            .clamp(1.0, self.count as f64) as u64;
        let mut cumulative = 0u64;
        for (idx, &hits) in self.buckets.iter().enumerate() {
            if hits == 0 {
                continue;
            }
            cumulative += hits;
            if cumulative >= target {
                return Self::bucket_midpoint(idx, self.min_us, self.max_us);
            }
        }
        self.max_us
    }

    pub fn p50(&self) -> u64 {
        self.percentile(50.0)
    }

    pub fn p90(&self) -> u64 {
        self.percentile(90.0)
    }

    pub fn p95(&self) -> u64 {
        self.percentile(95.0)
    }

    pub fn p99(&self) -> u64 {
        self.percentile(99.0)
    }

    pub fn p999(&self) -> u64 {
        self.percentile(99.9)
    }

    /// Compute the complete percentile summary snapshot.
    pub fn summary(&self) -> HistogramSummary {
        HistogramSummary {
            count: self.count(),
            min_us: self.min(),
            mean_us: self.mean(),
            p50_us: self.p50(),
            p90_us: self.p90(),
            p95_us: self.p95(),
            p99_us: self.p99(),
            p999_us: self.p999(),
            max_us: self.max(),
        }
    }

    /// Build a histogram directly from an iterator of microsecond values.
    pub fn from_iter_us(values: impl IntoIterator<Item = u64>) -> Self {
        let mut h = Self::new();
        for v in values {
            h.record(v);
        }
        h
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_boundaries_map_monotonically_without_gaps() {
        let edges = [
            0u64,
            1,
            511,
            1023,
            1024,
            1025,
            1039,
            1040,
            2047,
            2048,
            4095,
            4096,
            100_000,
            1_000_000,
            16_777_215,
            16_777_216,
            u64::MAX,
        ];
        assert_eq!(LatencyHistogram::bucket_index(1023), 1023);
        assert_eq!(LatencyHistogram::bucket_index(1024), 1024);
        assert_eq!(LatencyHistogram::bucket_index(1039), 1024);
        assert_eq!(LatencyHistogram::bucket_index(1040), 1025);
        assert_eq!(LatencyHistogram::bucket_index(2047), 1087);
        assert_eq!(LatencyHistogram::bucket_index(2048), 1088);
        assert_eq!(LatencyHistogram::bucket_index(16_777_216), NUM_BUCKETS - 1);
        for w in edges.windows(2) {
            assert!(
                LatencyHistogram::bucket_index(w[0]) <= LatencyHistogram::bucket_index(w[1]),
                "non-monotonic boundary {} -> {}",
                w[0],
                w[1]
            );
        }
    }

    #[test]
    fn percentiles_match_sorted_vec_reference_across_100k_samples() {
        let mut h = LatencyHistogram::new();
        let mut exact = Vec::with_capacity(100_000);
        let mut rng = 0x1234_5678_9abc_def0u64;
        for i in 0..100_000u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            // Mix low-latency (~300 us), mid-latency (~5 ms), and occasional tail spikes (~180 ms).
            let sample = match i % 100 {
                99 => 80_000 + (rng % 120_000),
                90..=98 => 4_000 + (rng % 12_000),
                _ => 200 + (rng % 3_500),
            };
            h.record(sample);
            exact.push(sample);
        }
        exact.sort_unstable();

        let ref_pct = |p: f64| -> u64 {
            let idx = (((p / 100.0) * exact.len() as f64).ceil() as usize)
                .saturating_sub(1)
                .min(exact.len() - 1);
            exact[idx]
        };

        for (name, got, expected) in [
            ("p50", h.p50(), ref_pct(50.0)),
            ("p90", h.p90(), ref_pct(90.0)),
            ("p95", h.p95(), ref_pct(95.0)),
            ("p99", h.p99(), ref_pct(99.0)),
            ("p999", h.p999(), ref_pct(99.9)),
        ] {
            let diff = got.abs_diff(expected) as f64;
            let tol = (expected as f64 * 0.02).max(2.0);
            assert!(
                diff <= tol,
                "{name}: got={got} expected={expected} diff={diff} tol={tol}"
            );
        }
        assert_eq!(h.min(), exact[0]);
        assert_eq!(h.max(), *exact.last().unwrap());
    }

    #[test]
    fn merge_produces_identical_histogram_to_combined_recording() {
        let mut a = LatencyHistogram::new();
        let mut b = LatencyHistogram::new();
        let mut combined = LatencyHistogram::new();

        for i in 0..10_000u64 {
            let v = (i * 37) % 50_000;
            if i % 3 == 0 {
                a.record(v);
            } else {
                b.record(v);
            }
            combined.record(v);
        }

        a.merge(&b);
        assert_eq!(a, combined);
        assert_eq!(a.summary(), combined.summary());
    }
}
