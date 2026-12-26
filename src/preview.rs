// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/PngPreviewEncoder.cs

//! The preview picture: smaller, stretched, with simple colours.

use crate::error::{CaptureError, Result};
use crate::frame::{Packet, PixelFormat};
use crate::histogram::Histogram;

/// Widest preview.
pub const PREVIEW_WIDTH: u32 = 640;
/// A route of a plugin answers with at most 720 KiB.
const MAX_BYTES: usize = 700 * 1024;

/// The preview of a frame as PNG, small enough for a route.
///
/// # Errors
/// The encoder failed.
pub fn preview(frame: &Packet, histogram: &Histogram) -> Result<Vec<u8>> {
    let mut width = PREVIEW_WIDTH.min(frame.layout.width);
    loop {
        let png = encode(frame, (histogram.min, histogram.max), width)?;
        if png.len() <= MAX_BYTES || width < 64 {
            return Ok(png);
        }
        // Noise hardly compresses: try a smaller picture.
        width = width * 3 / 4;
    }
}

/// A picture of this width. The values from `low` to `high` become 0 to 255.
fn encode(frame: &Packet, (low, high): (u16, u16), width: u32) -> Result<Vec<u8>> {
    let source = frame.layout;
    let height = (u64::from(source.height) * u64::from(width) + u64::from(source.width) / 2)
        / u64::from(source.width);
    let height = u32::try_from(height).unwrap_or(u32::MAX).max(1);
    let high = if high > low { high } else { source.maximum() };
    let (low, range) = (f64::from(low), f64::from(high.saturating_sub(low).max(1)));
    let show = |value: f64| ((value - low) * 255.0 / range).clamp(0.0, 255.0) as u8;
    let (columns, rows) = (source.width as usize, source.height as usize);
    let mosaic = source.format.mosaic();
    let color = mosaic.is_some() || source.format.channels() == 3;
    let mut pixels =
        Vec::with_capacity(width as usize * height as usize * if color { 3 } else { 1 });
    for y in 0..height as usize {
        let sy = (y * rows / height as usize).min(rows - 1);
        for x in 0..width as usize {
            let sx = (x * columns / width as usize).min(columns - 1);
            let index = sy * columns + sx;
            if let Some(mosaic) = mosaic {
                // The mean of every colour in the 3 x 3 pixels around this one.
                let mut sums = [(0.0, 0.0); 3];
                for dy in sy.saturating_sub(1)..=(sy + 1).min(rows - 1) {
                    for dx in sx.saturating_sub(1)..=(sx + 1).min(columns - 1) {
                        let (sum, count) = &mut sums[mosaic[(dy & 1) * 2 + (dx & 1)]];
                        *sum += f64::from(frame.sample(dy * columns + dx));
                        *count += 1.0;
                    }
                }
                let own = f64::from(frame.sample(index));
                pixels.extend(sums.map(|(sum, n)| show(if n > 0.0 { sum / n } else { own })));
            } else if color {
                let mut rgb = [0, 1, 2].map(|c| show(f64::from(frame.sample(index * 3 + c))));
                if source.format == PixelFormat::Bgr {
                    rgb.reverse();
                }
                pixels.extend(rgb);
            } else {
                pixels.push(show(f64::from(frame.sample(index))));
            }
        }
    }
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width, height);
    encoder.set_color(if color {
        png::ColorType::Rgb
    } else {
        png::ColorType::Grayscale
    });
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let failed = |error: png::EncodingError| CaptureError::new("preview-failed", error.to_string());
    let mut writer = encoder.write_header().map_err(failed)?;
    writer.write_image_data(&pixels).map_err(failed)?;
    writer.finish().map_err(failed)?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::tests::from_values;

    fn decode(png: &[u8]) -> (u32, u32, Vec<u8>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        (info.width, info.height, pixels)
    }

    #[test]
    fn the_preview_keeps_aspect_and_colours() {
        let values: Vec<u16> = (0..16)
            .map(|i| match "GRBG".as_bytes()[((i / 4) & 1) * 2 + (i & 1)] {
                b'R' => 100,
                b'G' => 150,
                _ => 200,
            })
            .collect();
        let frame = from_values((4, 4, 8), PixelFormat::Grbg, &values).unwrap();
        let png = encode(&frame, (0, 255), 2).unwrap();
        assert_eq!(decode(&png), (2, 2, [100, 150, 200].repeat(4)));
    }

    #[test]
    fn a_noisy_picture_still_fits_an_answer() {
        let mut seed = 1_u32;
        let values: Vec<u16> = (0..1024 * 1024)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 16) as u16
            })
            .collect();
        let frame = from_values((1024, 1024, 16), PixelFormat::Rggb, &values).unwrap();
        let png = preview(&frame, &Histogram::of(&frame)).unwrap();
        let (width, height, _) = decode(&png);
        assert!(
            png.len() <= MAX_BYTES && width == height && width > 300,
            "{width}"
        );
    }
}
