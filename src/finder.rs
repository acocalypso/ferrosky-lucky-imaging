// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors

//! Finds the planet, the Moon or the Sun in a picture of the whole sensor.

use crate::error::{CaptureError, Result};
use crate::frame::{Packet, PixelFormat};

/// Larger pictures are made smaller first. A planet of 10 pixels still covers several cells.
const MAX_CELLS: usize = 2_000_000;
/// An object must stand out from the noise by this factor, and reach this share of the range.
const CLEAR: f64 = 8.0;
const FAINTEST: f64 = 0.01;
/// The edge of the object, between the sky and its brightest part.
const EDGE: f64 = 0.2;
/// A brighter sky is no sky; the offset of cameras stays below.
const BRIGHT_SKY: f64 = 0.05;
/// What covers more of the picture is no object in it.
const LARGEST: f64 = 0.6;

/// A bright object, in binned pixels of the sensor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Object {
    /// Middle of the object.
    pub middle: (u32, u32),
    /// Its width and height.
    pub size: (u32, u32),
}

/// The object with the most light. Stars, moons and hot pixels beside it do not count.
///
/// # Errors
/// There is no clear object, or it fills the picture.
pub fn find(frame: &Packet) -> Result<Object> {
    let none = || {
        CaptureError::new(
            "object-not-found",
            "No bright object is in the picture. Point the telescope at it, focus roughly, or use a \
             longer exposure or more gain.",
        )
    };
    let (cells, width, step) = cells(frame).ok_or_else(none)?;
    let height = cells.len() / width;
    let mut sorted = cells.clone();
    sorted.sort_unstable_by(f64::total_cmp);
    let sky = sorted[sorted.len() / 2];
    for value in &mut sorted {
        *value = (*value - sky).abs();
    }
    sorted.sort_unstable_by(f64::total_cmp);
    // The usual spread of a normal distribution from the median of the distances.
    let noise = sorted[sorted.len() / 2] * 1.4826;
    let peak = cells.iter().copied().fold(0.0, f64::max);
    let mean = cells.iter().sum::<f64>() / cells.len() as f64;
    // A Moon over more than half of the picture makes itself the sky.
    if sky > peak * 0.5 && mean > BRIGHT_SKY {
        return Err(too_large());
    }
    let height_over_sky = peak - sky;
    if height_over_sky < (CLEAR * noise).max(FAINTEST) {
        return Err(none());
    }
    let limit = sky + (height_over_sky * EDGE).max(noise * 4.0);
    let mut open: Vec<bool> = cells.iter().map(|value| *value > limit).collect();
    let (mut best, mut most, mut stack) = (None, 0.0, Vec::new());
    for start in 0..open.len() {
        if !std::mem::take(&mut open[start]) {
            continue;
        }
        stack.push(start);
        let (mut light, mut count) = (0.0, 0_usize);
        let (mut left, mut right, mut top, mut bottom) = (width, 0, height, 0);
        while let Some(cell) = stack.pop() {
            let (x, y) = (cell % width, cell / width);
            light += cells[cell] - sky;
            count += 1;
            (left, right) = (left.min(x), right.max(x));
            (top, bottom) = (top.min(y), bottom.max(y));
            for y in y.saturating_sub(1)..=(y + 1).min(height - 1) {
                for x in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                    if std::mem::take(&mut open[y * width + x]) {
                        stack.push(y * width + x);
                    }
                }
            }
        }
        if light > most {
            most = light;
            best = Some((left, right, top, bottom, count));
        }
    }
    let (left, right, top, bottom, count) = best.ok_or_else(none)?;
    if count as f64 > cells.len() as f64 * LARGEST {
        return Err(too_large());
    }
    // The middle of the outline: a crescent must be wholly in the region too.
    let pixels = |cells: usize| (cells * step) as u32;
    Ok(Object {
        middle: (
            frame.origin.0 + pixels(left + right + 1) / 2,
            frame.origin.1 + pixels(top + bottom + 1) / 2,
        ),
        size: (pixels(right + 1 - left), pixels(bottom + 1 - top)),
    })
}

/// The object leaves no room for a smaller region.
pub fn too_large() -> CaptureError {
    CaptureError::new(
        "object-too-large",
        "The object nearly fills the sensor. Record the whole sensor, or choose a region by hand.",
    )
}

/// The brightness of blocks of pixels from 0 to 1, their number per row and their size. The
/// brightest pixel of each block is left out, so that hot pixels vanish.
fn cells(frame: &Packet) -> Option<(Vec<f64>, usize, usize)> {
    let layout = frame.layout;
    let (columns, rows) = (layout.width as usize, layout.height as usize);
    // Even, so that the colours of a mosaic do not look like detail.
    let step = ((columns * rows / MAX_CELLS) as f64).sqrt().ceil().max(2.0) as usize;
    let step = step.next_multiple_of(2);
    let (width, height) = (columns / step, rows / step);
    if width < 4 || height < 4 {
        return None;
    }
    let channels = if matches!(layout.format, PixelFormat::Rgb | PixelFormat::Bgr) {
        3
    } else {
        1
    };
    let scale = ((step * step - 1) * channels) as f64 * f64::from(layout.maximum());
    let mut cells = Vec::with_capacity(width * height);
    for y in 0..height {
        for x in 0..width {
            let (mut sum, mut brightest) = (0_u32, 0_u32);
            for row in y * step..(y + 1) * step {
                for column in x * step..(x + 1) * step {
                    let index = (row * columns + column) * channels;
                    let value = (index..index + channels)
                        .map(|index| u32::from(frame.sample(index)))
                        .sum::<u32>();
                    sum += value;
                    brightest = brightest.max(value);
                }
            }
            cells.push(f64::from(sum - brightest) / scale);
        }
    }
    Some((cells, width, step))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::tests::from_values;

    const SIZE: (u32, u32) = (640, 480);

    /// A sky with noise and round objects: middle, radius, brightness.
    fn picture(format: PixelFormat, objects: &[(f64, f64, f64, f64)]) -> Packet {
        let mut seed = 7_u32;
        let mut values = Vec::new();
        for y in 0..SIZE.1 {
            for x in 0..SIZE.0 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let mut value = 600.0 + f64::from(seed >> 24);
                for (mx, my, radius, light) in objects {
                    if (f64::from(x) - mx).hypot(f64::from(y) - my) <= *radius {
                        value += light;
                    }
                }
                values.push(value.min(65_535.0) as u16);
            }
        }
        // Hot pixels, alone and brighter than everything else.
        for index in [5_000, 77_777, 200_001] {
            values[index] = 65_535;
        }
        from_values((SIZE.0, SIZE.1, 16), format, &values).unwrap()
    }

    fn near(found: Object, middle: (u32, u32), size: u32) {
        let close = |a: u32, b: u32| a.abs_diff(b) <= 4;
        assert!(
            close(found.middle.0, middle.0)
                && close(found.middle.1, middle.1)
                && close(found.size.0, size)
                && close(found.size.1, size),
            "{found:?}"
        );
    }

    #[test]
    fn the_planet_is_found_beside_its_moons_and_hot_pixels() {
        let objects = [
            (450.0, 120.0, 25.0, 20_000.0),
            // Moons are small, a star can be brighter than the planet.
            (520.0, 118.0, 2.0, 15_000.0),
            (100.0, 400.0, 2.5, 50_000.0),
        ];
        for format in [PixelFormat::Mono, PixelFormat::Rggb] {
            near(find(&picture(format, &objects)).unwrap(), (450, 120), 50);
        }
    }

    #[test]
    fn a_small_faint_planet_is_found_and_its_place_counts_from_the_sensor() {
        let mut frame = picture(PixelFormat::Mono, &[(60.0, 300.0, 5.0, 3_000.0)]);
        frame.origin = (1000, 200);
        near(find(&frame).unwrap(), (1060, 500), 10);
    }

    #[test]
    fn an_empty_sky_and_a_full_picture_are_no_object() {
        let reason = |objects: &[_]| {
            find(&picture(PixelFormat::Mono, objects))
                .unwrap_err()
                .reason
        };
        assert_eq!(reason(&[]), "object-not-found");
        assert_eq!(
            reason(&[(320.0, 240.0, 330.0, 30_000.0)]),
            "object-too-large"
        );
    }
}
