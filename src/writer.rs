// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/RecordingWriters.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/CaptureEngine.cs

//! What a recording is written with.

use crate::avi::{self, AviWriter};
use crate::error::{CaptureError, Result};
use crate::frame::Packet;
use crate::ser::SerWriter;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Format of a recording.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Format {
    /// Raw frames with their times; what stacking programs read best.
    #[default]
    #[serde(alias = "ser")]
    Ser,
    /// Lossless FFV1 through ffmpeg.
    #[serde(alias = "avi")]
    Avi,
}

impl Format {
    /// File name extension.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Ser => "ser",
            Self::Avi => "avi",
        }
    }
}

/// Writes the frames of one recording. It lives on the writer thread and may wait for the disk.
pub trait FrameWriter: Send {
    /// Add a frame.
    ///
    /// # Errors
    /// The disk failed or the frame has another layout.
    fn write(&mut self, frame: &Packet) -> Result<()>;
    /// Complete the file. A second call does nothing after success.
    ///
    /// # Errors
    /// The file cannot be completed; what is written stays.
    fn finish(&mut self) -> Result<()>;
    /// Frames in the file.
    fn frames(&self) -> u64;
    /// Size of the file.
    fn bytes(&self) -> u64;
    /// Whether the file has the time of every frame.
    fn has_times(&self) -> bool {
        false
    }
}

/// What a new writer needs to know.
#[derive(Clone, Debug)]
pub struct WriterOptions {
    /// Format of the file.
    pub format: Format,
    /// Name of the camera.
    pub camera: String,
    /// Bytes of the disk that stay free.
    pub reserve: u64,
    /// Speed at which players show an AVI.
    pub playback_fps: f64,
}

/// Create the file.
///
/// # Errors
/// It exists, cannot be created, or ffmpeg is missing for AVI.
pub fn create(
    path: &Path,
    first: &Packet,
    options: &WriterOptions,
) -> Result<Box<dyn FrameWriter>> {
    Ok(match options.format {
        Format::Ser => Box::new(SerWriter::new(
            path,
            first,
            &options.camera,
            options.reserve,
        )?),
        Format::Avi => Box::new(AviWriter::new(path, first, options.playback_fps)?),
    })
}

/// Refuse AVI on a computer without ffmpeg.
///
/// # Errors
/// ffmpeg or ffprobe is missing.
pub fn check(format: Format) -> Result<()> {
    if format == Format::Avi && !avi::available() {
        return Err(CaptureError::new(
            "ffmpeg-missing",
            "AVI needs the free programs ffmpeg and ffprobe, and Ferrosky does not find them. \
             Install ffmpeg and restart Ferrosky, or record as SER.",
        ));
    }
    Ok(())
}
