// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/NativeFocusMetric.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/FocusContracts.cs

//! How sharp a frame is.

use crate::frame::{Packet, PixelFormat};
use crate::source::Region;
use serde::{Deserialize, Serialize};

/// What is in the picture; it decides which pixels count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Target {
    /// The Moon.
    #[default]
    Moon,
    /// A planet that is wholly in the picture.
    Planet,
    /// Saturn with its rings.
    Saturn,
    /// The Sun in white light.
    SolarWhite,
    /// The Sun in the light of hydrogen.
    SolarHa,
}

impl Target {
    /// Whether the telescope points at the Sun.
    pub fn is_sun(self) -> bool {
        matches!(self, Self::SolarWhite | Self::SolarHa)
    }

    fn is_planet(self) -> bool {
        matches!(self, Self::Planet | Self::Saturn)
    }
}

/// How sharpness is measured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Method {
    /// The one that fits the target.
    #[default]
    Auto,
    /// Strength of the edges.
    Tenengrad,
    /// Contrast between neighbours, for the granulation of the Sun.
    Hsm,
}

/// Sharpness of a frame.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Metric {
    /// Number of the frame.
    pub sequence: u64,
    /// Start of the exposure, nanoseconds since 1970.
    #[serde(skip)]
    pub time_ns: u64,
    /// Position of the focuser.
    pub position: i64,
    /// Larger is sharper. Comparable only for the same target and region.
    pub score: f64,
    /// Whether the score can be trusted.
    pub valid: bool,
    /// Why not: `target-lost`, `saturated`, `underexposed` and others.
    pub flags: Vec<&'static str>,
    /// Mean brightness of the target, from 0 to 1.
    pub mean: f64,
    /// Contrast of the target.
    pub contrast: f64,
    /// Share of the pixels at the upper limit.
    pub saturated: f64,
    /// Share of the picture that the target covers.
    pub coverage: f64,
}

/// What to measure.
#[derive(Clone, Copy, Debug)]
pub struct Request {
    /// What is in the picture.
    pub target: Target,
    /// How to measure.
    pub method: Method,
    /// Part of the sensor in binned pixels.
    pub region: Option<Region>,
    /// Larger frames are made smaller first.
    pub max_pixels: u32,
}

/// Measure a frame that was taken with the focuser at `position`.
pub fn measure(frame: &Packet, request: &Request, position: i64) -> Metric {
    let mut metric = Metric {
        sequence: frame.sequence,
        time_ns: frame.time_ns,
        position,
        score: 0.0,
        valid: false,
        flags: Vec::new(),
        mean: 0.0,
        contrast: 0.0,
        saturated: 0.0,
        coverage: 0.0,
    };
    match reduce(frame, request) {
        Ok(small) => rate(&small, request, &mut metric),
        Err(flag) => metric.flags.push(flag),
    }
    metric.valid = metric.flags.is_empty();
    metric
}

/// Brightness from 0 to 1 of a frame that was made smaller.
struct Small {
    values: Vec<f64>,
    width: usize,
    height: usize,
    saturated: f64,
}

/// Cut out the region and take the mean of blocks. For a mosaic the blocks have an even size, so the
/// pattern of the colours cannot look like detail.
fn reduce(frame: &Packet, request: &Request) -> Result<Small, &'static str> {
    let layout = frame.layout;
    let whole = (frame.origin.0, frame.origin.1, layout.width, layout.height);
    let region = request.region.unwrap_or(whole);
    let (Some(left), Some(top)) = (region.0.checked_sub(whole.0), region.1.checked_sub(whole.1))
    else {
        return Err("region-outside");
    };
    let inside = |start: u32, size: u32, limit: u32| {
        size >= 16 && u64::from(start) + u64::from(size) <= u64::from(limit)
    };
    if !inside(left, region.2, whole.2) || !inside(top, region.3, whole.3) {
        return Err("region-outside");
    }
    if layout.format == PixelFormat::Unknown {
        return Err("unknown-colours");
    }
    let bayer = layout.format.mosaic().is_some();
    let pixels = f64::from(region.2) * f64::from(region.3);
    let mut step = (pixels / f64::from(request.max_pixels.max(1)))
        .sqrt()
        .ceil()
        .max(1.0) as usize;
    if bayer {
        step = step.next_multiple_of(2);
    }
    let (left, top) = (left as usize, top as usize);
    let (width, height) = (region.2 as usize / step, region.3 as usize / step);
    if width < 8 || height < 8 {
        return Err("region-too-small");
    }
    let row = layout.width as usize;
    let maximum = f64::from(layout.maximum());
    let value = |index: usize| match layout.format {
        PixelFormat::Rgb | PixelFormat::Bgr => {
            let [first, green, last] = [0, 1, 2].map(|c| f64::from(frame.sample(index * 3 + c)));
            let (red, blue) = if layout.format == PixelFormat::Rgb {
                (first, last)
            } else {
                (last, first)
            };
            (0.2126 * red + 0.7152 * green + 0.0722 * blue) / maximum
        }
        _ => f64::from(frame.sample(index)) / maximum,
    };
    let mut saturated = 0_u32;
    let mut values = Vec::with_capacity(width * height);
    for y in 0..height {
        for x in 0..width {
            let mut sum = 0.0;
            for dy in 0..step {
                let start = (top + y * step + dy) * row + left + x * step;
                for index in start..start + step {
                    let value = value(index);
                    saturated += u32::from(value >= 0.995);
                    sum += value;
                }
            }
            values.push(sum / (step * step) as f64);
        }
    }
    let saturated = f64::from(saturated) / (width * height * step * step) as f64;
    Ok(Small {
        values,
        width,
        height,
        saturated,
    })
}

/// The median of 3 x 3 pixels hides single hot pixels.
fn smooth(small: &Small) -> Vec<f64> {
    let w = small.width;
    let mut smooth = vec![0.0; small.values.len()];
    for y in 1..small.height - 1 {
        for x in 1..w - 1 {
            let mut kernel = [0.0; 9];
            for (row, part) in kernel.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let start = (y + row - 1) * w + x - 1;
                part.copy_from_slice(&small.values[start..start + 3]);
            }
            smooth[y * w + x] = *kernel.select_nth_unstable_by(4, f64::total_cmp).1;
        }
    }
    smooth
}

fn rate(small: &Small, request: &Request, metric: &mut Metric) {
    let (w, height) = (small.width, small.height);
    let mut sorted = small.values.clone();
    sorted.sort_unstable_by(f64::total_cmp);
    let floor = sorted[sorted.len() / 20];
    let high = sorted[sorted.len() * 95 / 100];
    let planet = request.target.is_planet();
    // The sky around a planet must not count.
    let threshold = floor + (high - floor) * if planet { 0.15 } else { 0.02 };
    let hsm = match request.method {
        Method::Auto => request.target.is_sun(),
        method => method == Method::Hsm,
    };
    let smooth = smooth(small);
    let (mut signal, mut energies, mut clipped) = (Vec::new(), Vec::new(), 0);
    for y in 2..height - 2 {
        for x in 2..w - 2 {
            let i = y * w + x;
            let v = smooth[i];
            if v <= threshold || !(0.005..0.995).contains(&v) {
                continue;
            }
            if planet && (x == 2 || y == 2 || x == w - 3 || y == height - 3) {
                clipped += 1;
            }
            signal.push(v);
            energies.push(if hsm {
                let local =
                    (smooth[i - 1] + smooth[i + 1] + smooth[i - w] + smooth[i + w] + v) / 5.0;
                v.max(local) / v.min(local).max(1e-6) - 1.0
            } else {
                let gx = smooth[i - w + 1] + 2.0 * smooth[i + 1] + smooth[i + w + 1]
                    - smooth[i - w - 1]
                    - 2.0 * smooth[i - 1]
                    - smooth[i + w - 1];
                let gy = smooth[i + w - 1] + 2.0 * smooth[i + w] + smooth[i + w + 1]
                    - smooth[i - w - 1]
                    - 2.0 * smooth[i - w]
                    - smooth[i - w + 1];
                (gx * gx + gy * gy) / 64.0
            });
        }
    }
    let flags = &mut metric.flags;
    let mut flag = |wrong: bool, name| {
        if wrong && !flags.contains(&name) {
            flags.push(name);
        }
    };
    metric.saturated = small.saturated;
    metric.coverage = signal.len() as f64 / small.values.len() as f64;
    flag(small.saturated > 0.01, "saturated");
    flag(metric.coverage < 0.04 || signal.len() < 64, "target-lost");
    flag(planet && clipped > 2, "target-clipped");
    if signal.is_empty() {
        return;
    }
    let count = signal.len() as f64;
    let mean = signal.iter().sum::<f64>() / count;
    let variance = signal.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / count;
    metric.mean = mean;
    metric.contrast = variance.sqrt() / mean.max(1e-6);
    flag(mean < 0.01, "underexposed");
    flag(
        metric.contrast < 0.008 || high - floor < 0.005,
        "low-contrast",
    );
    // Leave out the strongest edges, so that the terminator or a hot pixel does not decide alone.
    energies.sort_unstable_by(f64::total_cmp);
    let kept = (energies.len() * 95 / 100).max(1);
    let energy = energies[..kept].iter().sum::<f64>() / kept as f64;
    let score = if hsm {
        energy
    } else {
        energy / (mean * mean + 1e-9)
    } * 1000.0;
    flag(!score.is_finite() || score <= 0.0, "low-contrast");
    metric.score = if score.is_finite() { score } else { 0.0 };
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::frame::tests::from_values;

    pub fn request(target: Target) -> Request {
        Request {
            target,
            method: Method::Auto,
            region: None,
            max_pixels: 65_536,
        }
    }

    #[test]
    fn empty_saturated_and_broken_pictures_have_no_sharpness() {
        let picture = |value: &dyn Fn(usize, usize) -> u16| {
            let pixels: Vec<u16> = (0..64 * 64).map(|i| value(i % 64, i / 64)).collect();
            pixels
        };
        for (name, format, pixels) in [
            ("blank", PixelFormat::Mono, picture(&|_, _| 0)),
            ("saturated", PixelFormat::Mono, picture(&|_, _| u16::MAX)),
            (
                "hot",
                PixelFormat::Mono,
                picture(&|x, y| if (x, y) == (16, 31) { u16::MAX } else { 0 }),
            ),
            (
                "mosaic",
                PixelFormat::Rggb,
                picture(&|x, y| if (x + y) % 2 == 0 { 10_000 } else { 12_000 }),
            ),
        ] {
            let frame = from_values((64, 64, 16), format, &pixels).unwrap();
            let metric = measure(&frame, &request(Target::Moon), 0);
            assert!(!metric.valid, "{name}: {metric:?}");
        }
    }

    #[test]
    fn a_region_must_be_inside_the_frame() {
        let mut frame = from_values((64, 64, 16), PixelFormat::Mono, &[1000; 64 * 64]).unwrap();
        frame.origin = (100, 200);
        let flags = |region| {
            let request = Request {
                region: Some(region),
                ..request(Target::Moon)
            };
            measure(&frame, &request, 0).flags
        };
        for outside in [
            (99, 200, 32, 32),
            (100, 199, 32, 32),
            (140, 200, 32, 32),
            (100, 200, 8, 32),
            (u32::MAX, 200, 32, 32),
        ] {
            assert_eq!(flags(outside), ["region-outside"]);
        }
        assert!(!flags((132, 232, 32, 32)).contains(&"region-outside"));
    }
}
