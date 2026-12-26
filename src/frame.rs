// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/FramePacket.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/FrameMemory.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/CaptureEngine.cs

//! Frames as they are written: packed little-endian pixels in buffers that are used again.

use crate::error::{CaptureError, Result};
use std::collections::VecDeque;
use std::sync::Arc;

const MIB: u64 = 1024 * 1024;

/// Order of the colours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// One brightness per pixel.
    Mono,
    /// Bayer mosaic, named after its first two rows.
    Rggb,
    /// Bayer mosaic.
    Grbg,
    /// Bayer mosaic.
    Gbrg,
    /// Bayer mosaic.
    Bggr,
    /// Three values per pixel.
    Rgb,
    /// Three values per pixel.
    Bgr,
    /// A mosaic that SER and AVI cannot describe.
    Unknown,
}

impl PixelFormat {
    /// The layout of a sensor of the frame stream. `offset` moves the pattern; Ferrosky has already
    /// counted the position of the region in.
    pub fn from_sensor(sensor: u8, (x, y): (u8, u8)) -> Self {
        let pattern = match sensor {
            0 => return Self::Mono,
            2 => Self::Rggb,
            6 => Self::Bggr,
            7 => Self::Gbrg,
            8 => Self::Grbg,
            _ => return Self::Unknown,
        };
        let pattern = if x & 1 == 1 {
            pattern.next_column()
        } else {
            pattern
        };
        if y & 1 == 1 {
            pattern.next_row()
        } else {
            pattern
        }
    }

    fn next_column(self) -> Self {
        match self {
            Self::Rggb => Self::Grbg,
            Self::Grbg => Self::Rggb,
            Self::Gbrg => Self::Bggr,
            Self::Bggr => Self::Gbrg,
            other => other,
        }
    }

    fn next_row(self) -> Self {
        match self {
            Self::Rggb => Self::Gbrg,
            Self::Gbrg => Self::Rggb,
            Self::Grbg => Self::Bggr,
            Self::Bggr => Self::Grbg,
            other => other,
        }
    }

    /// Name in sidecars.
    pub fn name(self) -> &'static str {
        match self {
            Self::Mono => "Mono",
            Self::Rggb => "RGGB",
            Self::Grbg => "GRBG",
            Self::Gbrg => "GBRG",
            Self::Bggr => "BGGR",
            Self::Rgb => "RGB",
            Self::Bgr => "BGR",
            Self::Unknown => "Unknown",
        }
    }

    /// Values per pixel.
    pub fn channels(self) -> usize {
        if matches!(self, Self::Rgb | Self::Bgr) {
            3
        } else {
            1
        }
    }

    /// The colours of the first two rows of a mosaic: 0 red, 1 green, 2 blue.
    pub fn mosaic(self) -> Option<[usize; 4]> {
        match self {
            Self::Rggb => Some([0, 1, 1, 2]),
            Self::Grbg => Some([1, 0, 2, 1]),
            Self::Gbrg => Some([1, 2, 0, 1]),
            Self::Bggr => Some([2, 1, 1, 0]),
            _ => None,
        }
    }
}

/// Shape of a frame. It must not change during a recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Pixels per row.
    pub width: u32,
    /// Rows.
    pub height: u32,
    /// Significant bits, 8 to 16.
    pub depth: u8,
    /// Colours.
    pub format: PixelFormat,
}

impl Layout {
    /// Whether a value takes two bytes.
    pub fn wide(self) -> bool {
        self.depth > 8
    }

    /// Values of a frame.
    pub fn samples(self) -> usize {
        self.width as usize * self.height as usize * self.format.channels()
    }

    /// Bytes of a frame.
    pub fn bytes(self) -> usize {
        self.samples() * if self.wide() { 2 } else { 1 }
    }

    /// The largest value.
    pub fn maximum(self) -> u16 {
        u16::MAX >> (16 - u32::from(self.depth.clamp(8, 16)))
    }
}

/// A frame that several threads can hold. Cloning shares the pixels.
#[derive(Clone, Debug)]
pub struct Packet {
    /// Its shape.
    pub layout: Layout,
    /// Number in the stream, from 1.
    pub sequence: u64,
    /// Start of the exposure, nanoseconds since 1970.
    pub time_ns: u64,
    /// Left and top edge on the sensor in binned pixels.
    pub origin: (u32, u32),
    data: Arc<Vec<u8>>,
}

impl Packet {
    /// The pixels row by row, little-endian.
    pub fn data(&self) -> &[u8] {
        &self.data[..self.layout.bytes()]
    }

    /// Value number `index`.
    pub fn sample(&self, index: usize) -> u16 {
        if self.layout.wide() {
            u16::from_le_bytes([self.data[index * 2], self.data[index * 2 + 1]])
        } else {
            u16::from(self.data[index])
        }
    }
}

/// Buffers that are used again, so that a recording allocates nothing once it runs. It belongs to
/// the thread that receives the frames.
#[derive(Debug)]
pub struct Pool {
    buffers: VecDeque<Arc<Vec<u8>>>,
    limit: usize,
}

impl Pool {
    /// At most `limit` buffers.
    pub fn new(limit: usize) -> Self {
        Self {
            buffers: VecDeque::with_capacity(limit),
            limit,
        }
    }

    /// Pack a frame. `None` when all buffers are in use.
    ///
    /// # Errors
    /// The pixels do not fit the layout.
    pub fn pack(
        &mut self,
        layout: Layout,
        (sequence, time_ns): (u64, u64),
        origin: (u32, u32),
        pixels: &[u16],
    ) -> Result<Option<Packet>> {
        if !(8..=16).contains(&layout.depth)
            || pixels.is_empty()
            || pixels.len() != layout.samples()
        {
            return Err(CaptureError::new(
                "unsupported-pixel-format",
                "The camera delivered a frame whose size or bit depth is impossible.",
            ));
        }
        let Some(mut data) = self.free() else {
            return Ok(None);
        };
        if let Some(bytes) = Arc::get_mut(&mut data) {
            pack(pixels, layout, bytes)?;
        }
        self.buffers.push_back(data.clone());
        Ok(Some(Packet {
            layout,
            sequence,
            time_ns,
            origin,
            data,
        }))
    }

    /// A buffer nobody holds. Buffers come back in the order they were given out, apart from the few
    /// that the preview and the focus analysis keep longer.
    fn free(&mut self) -> Option<Arc<Vec<u8>>> {
        for _ in 0..self.buffers.len().min(4) {
            let mut buffer = self.buffers.pop_front()?;
            if Arc::get_mut(&mut buffer).is_some() {
                return Some(buffer);
            }
            self.buffers.push_back(buffer);
        }
        (self.buffers.len() < self.limit).then(Arc::default)
    }
}

/// Check the range of the values and pack them; this runs for every frame.
fn pack(pixels: &[u16], layout: Layout, bytes: &mut Vec<u8>) -> Result<()> {
    if layout.depth < 16 && pixels.iter().fold(0, |all, value| all | value) > layout.maximum() {
        return Err(CaptureError::new(
            "unsupported-pixel-format",
            format!(
                "The camera reports {} bits per pixel but delivers larger values.",
                layout.depth
            ),
        ));
    }
    bytes.resize(layout.bytes(), 0);
    if layout.wide() {
        for (to, value) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(pixels) {
            *to = value.to_le_bytes();
        }
    } else {
        for (to, value) in bytes.iter_mut().zip(pixels) {
            *to = value.to_le_bytes()[0];
        }
    }
    Ok(())
}

/// Largest working frame (two bytes per pixel) for a computer with this much memory. It leaves room
/// for the buffers of the driver, the recording and the preview.
pub fn frame_limit(memory: Option<u64>) -> u64 {
    memory.map_or(32 * MIB, |bytes| (bytes / 16).min(128 * MIB))
}

/// Refuse frames that this computer has no memory for.
///
/// # Errors
/// The frame is larger than [`frame_limit`].
pub fn ensure_fits(pixels: u64, memory: Option<u64>) -> Result<()> {
    let (needed, limit) = (pixels * 2, frame_limit(memory));
    if needed == 0 || needed > limit {
        return Err(CaptureError::new(
            "frame-too-large",
            format!(
                "A frame needs {:.1} MiB; this computer allows {:.1} MiB. Choose a smaller region \
                 or a higher binning.",
                needed as f64 / MIB as f64,
                limit as f64 / MIB as f64
            ),
        ));
    }
    Ok(())
}

/// Frames that wait between camera and disk. The size follows the memory and not a number of frames,
/// so that small regions at high rates survive slow disks for seconds.
pub fn queue_capacity(frame_bytes: u64, memory: Option<u64>) -> usize {
    let budget = (memory.unwrap_or(0) / 16).clamp(32 * MIB, 256 * MIB);
    // Large blocks of memory are rounded up by the system.
    let block = frame_bytes.max(1).next_power_of_two();
    (budget / block).clamp(2, 4096) as usize
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A frame of its own from packed bytes.
    pub fn from_raw(
        width: u32,
        height: u32,
        depth: u8,
        format: PixelFormat,
        data: &[u8],
    ) -> Packet {
        let layout = Layout {
            width,
            height,
            depth,
            format,
        };
        assert_eq!(layout.bytes(), data.len());
        Packet {
            layout,
            sequence: 1,
            time_ns: 1_760_000_000_000_000_000,
            origin: (0, 0),
            data: Arc::new(data.to_vec()),
        }
    }

    /// A frame of its own from values.
    pub fn from_values(
        (width, height, depth): (u32, u32, u8),
        format: PixelFormat,
        values: &[u16],
    ) -> Result<Packet> {
        let layout = Layout {
            width,
            height,
            depth,
            format,
        };
        let packet = Pool::new(1).pack(layout, (1, 1_760_000_000_000_000_000), (0, 0), values)?;
        Ok(packet.unwrap())
    }

    #[test]
    fn pooled_frames_keep_their_pixels_and_the_bayer_phase() {
        let format = PixelFormat::from_sensor(2, (1, 0));
        assert_eq!(format, PixelFormat::Grbg);
        let layout = Layout {
            width: 2,
            height: 2,
            depth: 12,
            format,
        };
        let mut pool = Pool::new(2);
        let first = pool
            .pack(layout, (1, 1), (0, 0), &[0, 0xabc, 4095, 1])
            .unwrap()
            .unwrap();
        let second = first.clone();
        drop(first);
        // The buffer is still in use, so the next frame gets another one, and then there is none.
        let other = pool.pack(layout, (2, 2), (0, 0), &[7; 4]).unwrap().unwrap();
        assert!(
            pool.pack(layout, (3, 3), (0, 0), &[8; 4])
                .unwrap()
                .is_none()
        );
        assert_eq!(second.data(), [0, 0, 0xbc, 0x0a, 0xff, 0x0f, 1, 0]);
        let place = second.data().as_ptr();
        drop(second);
        let third = pool.pack(layout, (4, 4), (0, 0), &[9; 4]).unwrap().unwrap();
        assert_eq!(third.data().as_ptr(), place);
        assert_eq!(other.sample(0), 7);
    }

    #[test]
    fn the_offset_moves_every_pattern() {
        let names = |sensor| {
            [(0, 0), (1, 0), (0, 1), (1, 1)]
                .map(|offset| PixelFormat::from_sensor(sensor, offset).name())
        };
        assert_eq!(names(2), ["RGGB", "GRBG", "GBRG", "BGGR"]);
        assert_eq!(names(8), ["GRBG", "RGGB", "BGGR", "GBRG"]);
        assert_eq!(names(0), ["Mono"; 4]);
        assert_eq!(names(3), ["Unknown"; 4]);
    }

    #[test]
    fn packing_matches_the_scalar_definition() {
        for depth in [8_u8, 12, 16] {
            let maximum = (1_u32 << depth) - 1;
            let values: Vec<u16> = (0..1031_u32)
                .map(|i| (i * 7919 % (maximum + 1)) as u16)
                .collect();
            let packet = from_values((1031, 1, depth), PixelFormat::Mono, &values).unwrap();
            let expected: Vec<u8> = if depth == 8 {
                values.iter().map(|value| *value as u8).collect()
            } else {
                values
                    .iter()
                    .flat_map(|value| value.to_le_bytes())
                    .collect()
            };
            assert_eq!(packet.data(), expected);
            for i in (0..values.len()).step_by(97) {
                assert_eq!(packet.sample(i), values[i]);
            }
        }
    }

    #[test]
    fn packing_refuses_values_above_the_reported_depth() {
        for (depth, value) in [(8, 256), (12, 4096)] {
            let mut values = vec![0; 300];
            values[257] = value;
            let error = from_values((300, 1, depth), PixelFormat::Mono, &values).unwrap_err();
            assert_eq!(error.reason, "unsupported-pixel-format");
        }
    }

    #[test]
    fn the_memory_guard_leaves_working_room() {
        assert_eq!(frame_limit(Some(4096 * MIB)), 128 * MIB);
        assert_eq!(frame_limit(Some(512 * MIB)), 32 * MIB);
        assert_eq!(frame_limit(None), 32 * MIB);
        let error = ensure_fits(65 * MIB, Some(4096 * MIB)).unwrap_err();
        assert_eq!(error.reason, "frame-too-large");
        ensure_fits(6224 * 4168, Some(4096 * MIB)).unwrap();
    }

    #[test]
    fn the_queue_is_sized_by_memory() {
        let memory = Some(4096 * MIB);
        assert_eq!(queue_capacity(1280 * 960, memory), 128);
        assert_eq!(queue_capacity(1280 * 960 * 2, memory), 64);
        assert_eq!(queue_capacity(320 * 240, memory), 2048);
        assert_eq!(queue_capacity(1280 * 960 * 2, None), 8);
    }
}
