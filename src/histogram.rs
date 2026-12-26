// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/HistogramSampler.cs

//! Histogram of a sampled frame.

use crate::frame::{Packet, PixelFormat};
use serde::Serialize;

/// Values that are looked at in a large frame.
const SAMPLES: usize = 262_144;

/// Brightness of a frame.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Histogram {
    /// Number of the frame.
    pub sequence: u64,
    /// Values that were looked at.
    pub sample_count: u32,
    /// Smallest value.
    pub min: u16,
    /// Largest value.
    pub max: u16,
    /// Mean value.
    pub mean: f64,
    /// Median value.
    pub median: f64,
    /// 95 % of the values are not above this one.
    pub p95: u16,
    /// Share of the values at the upper limit.
    pub saturation_percent: f64,
    /// The brightest 5 % as a share of the range: what an observer sets the exposure by.
    pub level_percent: f64,
    /// Values in 256 equal steps of brightness.
    pub bins: Vec<u32>,
    /// `mono`, `raw-bayer` or `rgb`.
    pub kind: &'static str,
}

impl Histogram {
    /// Measure a frame.
    pub fn of(frame: &Packet) -> Self {
        let limit = frame.layout.maximum();
        let levels = usize::from(limit) + 1;
        let mut counts = vec![0_u32; levels];
        let mut bins = vec![0_u32; 256];
        let samples = frame.layout.samples();
        let step = samples.div_ceil(SAMPLES).max(1);
        let (mut n, mut min, mut max, mut total) = (0_u32, limit, 0_u16, 0_u64);
        for index in (0..samples).step_by(step) {
            // The bits of sensors that report too few are already refused, but never trust an index.
            let value = frame.sample(index).min(limit);
            counts[usize::from(value)] += 1;
            bins[usize::from(value) * 256 / levels] += 1;
            min = min.min(value);
            max = max.max(value);
            total += u64::from(value);
            n += 1;
        }
        // The first value at which so many values are reached.
        let rank = |wanted: u32| {
            let mut sum = 0;
            (min..=max)
                .find(|value| {
                    sum += counts[usize::from(*value)];
                    sum >= wanted
                })
                .unwrap_or(max)
        };
        let (lower, upper) = (rank(n.div_ceil(2)), rank(n / 2 + 1));
        let p95 = rank(n - n / 20);
        Self {
            sequence: frame.sequence,
            sample_count: n,
            min,
            max,
            mean: total as f64 / f64::from(n.max(1)),
            median: f64::midpoint(f64::from(lower), f64::from(upper)),
            p95,
            saturation_percent: f64::from(counts[usize::from(limit)]) * 100.0 / f64::from(n.max(1)),
            level_percent: f64::from(p95) * 100.0 / f64::from(limit),
            bins,
            kind: match frame.layout.format {
                PixelFormat::Mono => "mono",
                PixelFormat::Rgb | PixelFormat::Bgr => "rgb",
                _ => "raw-bayer",
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::tests::from_values;

    #[test]
    fn statistics_are_exact_and_the_source_is_not_truncated() {
        let frame = from_values((2, 2, 8), PixelFormat::Mono, &[0, 64, 128, 255]).unwrap();
        let histogram = Histogram::of(&frame);
        assert_eq!(histogram.sample_count, 4);
        assert!((histogram.mean - 111.75).abs() < 1e-9);
        assert!((histogram.median - 96.0).abs() < 1e-9);
        assert_eq!(histogram.p95, 255);
        assert!((histogram.saturation_percent - 25.0).abs() < 1e-9);
        assert_eq!(histogram.bins.iter().sum::<u32>(), 4);
        let high = from_values((2, 2, 12), PixelFormat::Mono, &[0, 1024, 2048, 4095]).unwrap();
        assert_eq!(Histogram::of(&high).bins[255], 1);
        assert_eq!(high.sample(3), 4095);
    }
}
