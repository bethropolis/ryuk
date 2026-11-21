//! A bounded, lossy shape of a run, with a stable hash.
//!
//! A fingerprint answers "does this run look like that one?" without
//! keeping the observations. It is deliberately coarse: a handful of
//! time buckets of CPU and RSS, each optional so a metric one side never
//! collected stays absent rather than becoming a zero that would look
//! like a measurement (AGENTS.md §3.5).
//!
//! The hash is computed from the quantized values only, never from
//! pointers, map iteration order, or the store's bytes, so the same run
//! fingerprints the same way on every machine and every read. It is a
//! lookup key, not a proof of equivalence.

use ryuk_core::sample::RawSample;

/// How many time buckets a fingerprint keeps.
pub const FINGERPRINT_BUCKETS: usize = 8;

/// Points sampled per side before bucketing. Bounded so a long run costs
/// a transient read, never a resident copy (AGENTS.md §12).
pub const FINGERPRINT_POINTS: usize = 256;

/// One coarse bucket of a run's shape.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FingerprintBucket {
    /// Mean CPU percent in this slice, when collected.
    pub cpu_mean_percent: Option<f64>,
    /// Mean RSS in bytes in this slice, when collected.
    pub rss_mean_bytes: Option<f64>,
}

/// A bounded shape of a run and its stable digest.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Fingerprint {
    pub buckets: Vec<FingerprintBucket>,
    /// FNV-1a over the quantized bucket values. Stable across runs,
    /// boots, and machines; not a cryptographic identity.
    pub hash: u64,
}

impl Fingerprint {
    /// Build a fingerprint from a run's samples.
    ///
    /// `clock_ticks_per_second` is the producer's `CLK_TCK`, needed to
    /// turn cumulative CPU ticks into a percent.
    pub fn from_samples(samples: &[RawSample], clock_ticks_per_second: u64) -> Option<Self> {
        let first = samples.first()?.timestamp;
        let last = samples.last()?.timestamp;
        let span = last.as_nanos().saturating_sub(first.as_nanos());
        if samples.is_empty() || clock_ticks_per_second == 0 || span == 0 {
            return None;
        }

        // Even stride over the whole run, so tail behavior is not lost.
        let step = samples.len().div_ceil(FINGERPRINT_POINTS).max(1);
        let points: Vec<RawSample> = samples.iter().step_by(step).copied().collect();

        let mut sums_cpu = [0.0_f64; FINGERPRINT_BUCKETS];
        let mut counts_cpu = [0_usize; FINGERPRINT_BUCKETS];
        let mut sums_rss = [0.0_f64; FINGERPRINT_BUCKETS];
        let mut counts_rss = [0_usize; FINGERPRINT_BUCKETS];
        let mut previous_ticks: Option<u64> = None;

        for (index, sample) in points.iter().enumerate() {
            // Bucket by elapsed time, not index: runs sampled at
            // different cadences must land in comparable slices.
            let offset = sample.timestamp.as_nanos().saturating_sub(first.as_nanos());
            let bucket = ((offset as u128 * FINGERPRINT_BUCKETS as u128) / span as u128) as usize;
            let bucket = bucket.min(FINGERPRINT_BUCKETS - 1);

            if let Some(rss) = sample.rss_bytes {
                sums_rss[bucket] += rss as f64;
                counts_rss[bucket] += 1;
            }
            if let (Some(now), Some(before)) = (sample.cpu_ticks, previous_ticks) {
                let ticks = now.saturating_sub(before) as f64;
                let secs = (sample
                    .timestamp
                    .as_nanos()
                    .saturating_sub(points[index.saturating_sub(1)].timestamp.as_nanos()))
                    as f64
                    / 1_000_000_000.0;
                if secs > 0.0 {
                    let percent = ticks / clock_ticks_per_second as f64 / secs * 100.0;
                    if percent.is_finite() && percent >= 0.0 {
                        sums_cpu[bucket] += percent;
                        counts_cpu[bucket] += 1;
                    }
                }
            }
            previous_ticks = sample.cpu_ticks;
        }

        let buckets: Vec<FingerprintBucket> = (0..FINGERPRINT_BUCKETS)
            .map(|index| FingerprintBucket {
                cpu_mean_percent: (counts_cpu[index] > 0)
                    .then(|| sums_cpu[index] / counts_cpu[index] as f64),
                rss_mean_bytes: (counts_rss[index] > 0)
                    .then(|| sums_rss[index] / counts_rss[index] as f64),
            })
            .collect();
        let hash = hash_buckets(&buckets);
        Some(Self { buckets, hash })
    }

    /// Whether both fingerprints have a value in every shared dimension.
    /// A run with no RSS cannot be compared on RSS.
    pub fn dimensions(&self) -> usize {
        self.buckets
            .iter()
            .filter(|bucket| bucket.cpu_mean_percent.is_some() || bucket.rss_mean_bytes.is_some())
            .count()
    }
}

/// FNV-1a over fixed-point values, with explicit presence tags.
///
/// Quantizing to a millipercent and a byte keeps the digest stable across
/// floating-point summation order while preserving far more resolution
/// than a similarity score needs.
fn hash_buckets(buckets: &[FingerprintBucket]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut feed = |byte: u8| {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for bucket in buckets {
        for (present, value) in [
            (
                bucket.cpu_mean_percent.is_some(),
                bucket.cpu_mean_percent.unwrap_or(0.0) * 1_000.0,
            ),
            (
                bucket.rss_mean_bytes.is_some(),
                bucket.rss_mean_bytes.unwrap_or(0.0),
            ),
        ] {
            feed(if present { 1 } else { 0 });
            let quantized = value.round() as i64;
            let bytes = quantized.to_le_bytes();
            for byte in bytes {
                feed(byte);
            }
        }
    }
    hash
}

/// Normalized dot product over shared dimensions.
///
/// Missing dimensions on either side are skipped, never filled with a
/// zero that would read as "measured, and different". The result is a
/// comparison of shape, not an equivalence claim.
pub fn cosine(a: &Fingerprint, b: &Fingerprint) -> f64 {
    // Each metric is compared on its own normalized shape and the
    // available scores are averaged. Concatenating a 0..100 CPU vector
    // with a many-thousand-MiB RSS vector let RSS swamp the dot product
    // for any real service, turning `similar` into an RSS-only comparator
    // (REVIEW §5.4). Per-dimension cosine has no fixed scale to balance.
    let cpu = shape_cosine(a, b, |bucket| bucket.cpu_mean_percent);
    let rss = shape_cosine(a, b, |bucket| bucket.rss_mean_bytes);
    match (cpu, rss) {
        (Some(cpu), Some(rss)) => (cpu + rss) / 2.0,
        (Some(one), None) | (None, Some(one)) => one,
        (None, None) => 0.0,
    }
}

fn shape_cosine(
    a: &Fingerprint,
    b: &Fingerprint,
    pick: impl Fn(&FingerprintBucket) -> Option<f64>,
) -> Option<f64> {
    let (mut dot, mut na, mut nb) = (0.0_f64, 0.0_f64, 0.0_f64);
    for (left, right) in a.buckets.iter().zip(b.buckets.iter()) {
        if let (Some(x), Some(y)) = (pick(left), pick(right)) {
            dot += x * y;
            na += x * x;
            nb += y * y;
        }
    }
    if na == 0.0 || nb == 0.0 {
        return None;
    }
    Some((dot / (na.sqrt() * nb.sqrt())).clamp(-1.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryuk_core::sample::RawSample;
    use ryuk_core::time::MonotonicTimestamp;

    fn sample(nanos: u64, tick: u64, cpu: Option<u64>, rss: Option<u64>) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick,
            cpu_ticks: cpu,
            rss_bytes: rss,
            pss_bytes: None,
            voluntary_ctxsw: None,
            nonvoluntary_ctxsw: None,
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    fn run(cpu: Option<u64>, rss: Option<u64>) -> Vec<RawSample> {
        (0..16)
            .map(|i| sample(i * 1_000_000_000, i, cpu.map(|c| i * c), rss))
            .collect()
    }

    #[test]
    fn the_same_run_fingerprints_the_same_way() {
        let samples = run(Some(10), Some(1024));
        let a = Fingerprint::from_samples(&samples, 100).expect("fingerprint");
        let b = Fingerprint::from_samples(&samples, 100).expect("fingerprint");
        assert_eq!(a, b);
        assert_eq!(a.hash, b.hash);
        assert_eq!(a.buckets.len(), FINGERPRINT_BUCKETS);
    }

    #[test]
    fn a_different_shape_changes_the_hash() {
        let calm = Fingerprint::from_samples(&run(Some(10), Some(1024)), 100).expect("calm");
        let spiky = Fingerprint::from_samples(
            &[
                sample(0, 0, Some(0), Some(1024)),
                sample(1_000_000_000, 1, Some(100), Some(1024)),
                sample(2_000_000_000, 2, Some(110), Some(1024)),
                sample(3_000_000_000, 3, Some(210), Some(1024)),
            ],
            100,
        )
        .expect("spiky");
        assert_ne!(calm.hash, spiky.hash);
    }

    #[test]
    fn absent_metrics_stay_absent_in_every_bucket() {
        let fp = Fingerprint::from_samples(&run(None, Some(1024)), 100).expect("fingerprint");
        assert!(
            fp.buckets
                .iter()
                .all(|bucket| bucket.cpu_mean_percent.is_none())
        );
        assert!(
            fp.buckets
                .iter()
                .all(|bucket| bucket.rss_mean_bytes.is_some())
        );
    }

    /// A service with a large RSS used to be compared almost entirely on
    /// RSS: its byte vector dwarfed the 0..100 CPU vector in the shared
    /// dot product. Distinct CPU shapes must still count (REVIEW §5.4).
    #[test]
    fn large_rss_does_not_drown_out_cpu_shape() {
        let rss_shape = |i: usize| Some((i as f64 + 1.0) * 500.0 * 1024.0 * 1024.0);
        let alternating = Fingerprint {
            buckets: (0..FINGERPRINT_BUCKETS)
                .map(|i| FingerprintBucket {
                    cpu_mean_percent: Some(if i % 2 == 0 { 0.0 } else { 20.0 }),
                    rss_mean_bytes: rss_shape(i),
                })
                .collect(),
            hash: 0,
        };
        let flat = Fingerprint {
            buckets: (0..FINGERPRINT_BUCKETS)
                .map(|i| FingerprintBucket {
                    cpu_mean_percent: Some(15.0),
                    rss_mean_bytes: rss_shape(i),
                })
                .collect(),
            hash: 0,
        };
        let score = cosine(&alternating, &flat);
        assert!((0.0..0.95).contains(&score), "score was {score}");
    }

    #[test]
    fn cosine_only_uses_shared_dimensions() {
        let with_cpu = Fingerprint::from_samples(&run(Some(10), None), 100).expect("cpu only");
        let with_rss = Fingerprint::from_samples(&run(None, Some(1024)), 100).expect("rss only");
        assert_eq!(
            cosine(&with_cpu, &with_rss),
            0.0,
            "nothing shared to compare"
        );
    }
}
