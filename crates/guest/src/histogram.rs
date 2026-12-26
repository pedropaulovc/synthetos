//! Log-linear latency histogram: 32 sub-buckets per power of two, so under 3.2% relative error.
const SUB: u64 = 32;
const BUCKETS: usize = 64 * SUB as usize;

pub struct Histogram {
    counts: [u32; BUCKETS],
    total: u64,
    min: u64,
    max: u64,
}

impl Histogram {
    pub const fn new() -> Self {
        Self { counts: [0; BUCKETS], total: 0, min: u64::MAX, max: 0 }
    }

    pub fn record(&mut self, value: u64) {
        self.counts[bucket(value)] += 1;
        self.total += 1;
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }

    pub fn min(&self) -> u64 {
        self.min
    }

    pub fn max(&self) -> u64 {
        self.max
    }

    /// The given quantile in parts per 10,000, rounded down to its bucket but never below the minimum.
    pub fn quantile(&self, parts: u64) -> u64 {
        let rank = (self.total * parts).div_ceil(10_000);
        let mut seen = 0;
        for (i, count) in self.counts.iter().enumerate() {
            seen += u64::from(*count);
            if seen >= rank {
                return floor(i as u64).max(self.min);
            }
        }
        self.max
    }
}

fn bucket(value: u64) -> usize {
    if value < SUB {
        return value as usize;
    }
    let shift = 63 - value.leading_zeros() as u64 - 5;
    ((shift + 1) * SUB + ((value >> shift) - SUB)) as usize
}

fn floor(bucket: u64) -> u64 {
    if bucket < SUB {
        return bucket;
    }
    let shift = bucket / SUB - 1;
    (SUB + bucket % SUB) << shift
}
