// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/FfmpegAviWriter.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/RecordingWriters.cs

//! Lossless FFV1 in AVI, written by an installed ffmpeg. A Bayer mosaic stays a grey picture; its
//! pattern is in the sidecar.

use crate::error::{CaptureError, Result};
use crate::frame::{Layout, Packet, PixelFormat};
use crate::writer::FrameWriter;
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Longest time ffmpeg gets to complete the file.
const FINISH: Duration = Duration::from_mins(5);

/// Whether ffmpeg and ffprobe are installed.
pub fn available() -> bool {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    ["ffmpeg", "ffprobe"].iter().all(|name| {
        let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        std::env::split_paths(&paths).any(|folder| folder.join(&file).is_file())
    })
}

fn pixel_format(layout: Layout) -> Result<&'static str> {
    match (layout.format, layout.wide()) {
        (PixelFormat::Rgb, false) => Ok("rgb24"),
        (PixelFormat::Bgr, false) => Ok("bgr24"),
        (PixelFormat::Rgb | PixelFormat::Bgr | PixelFormat::Unknown, _) => Err(CaptureError::new(
            "unsupported-pixel-format",
            "AVI cannot hold the pixels of this camera. Record as SER.",
        )),
        (_, false) => Ok("gray"),
        (_, true) => Ok("gray16le"),
    }
}

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// No console window for ffmpeg.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Threads for ffmpeg: two thirds of the processor. The rest is for the camera and for Ferrosky.
fn threads() -> String {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    (cores * 2 / 3).clamp(2, 8).to_string()
}

/// Parts of a picture that ffmpeg packs at the same time. FFV1 damages pictures of a few pixels with
/// many parts, so small ones get the four that are its default.
fn slices(layout: Layout) -> &'static str {
    if layout.width.min(layout.height) < 64 {
        "4"
    } else {
        "16"
    }
}

/// Writes one AVI file.
#[derive(Debug)]
pub struct AviWriter {
    path: PathBuf,
    layout: Layout,
    process: Child,
    input: Option<ChildStdin>,
    /// Frames ffmpeg has written, as it reports them.
    muxed: Arc<AtomicU64>,
    progress: Option<JoinHandle<()>>,
    errors: Option<JoinHandle<String>>,
    submitted: u64,
    finished: bool,
}

impl AviWriter {
    /// Create `path` for frames like `first`.
    ///
    /// # Errors
    /// The file exists, or ffmpeg does not start or cannot write these pixels.
    pub fn new(path: &Path, first: &Packet, fps: f64) -> Result<Self> {
        let layout = first.layout;
        let format = pixel_format(layout)?;
        // ffmpeg may overwrite only this empty file, which is certainly ours.
        OpenOptions::new().write(true).create_new(true).open(path)?;
        let output = match format {
            "rgb24" | "bgr24" => "bgr0",
            gray => gray,
        };
        let size = format!("{}x{}", layout.width, layout.height);
        let fps = fps.to_string();
        let mut process = command("ffmpeg")
            .args(["-hide_banner", "-v", "error", "-nostats"])
            .args(["-progress", "pipe:1", "-stats_period", "0.25"])
            .args([
                "-f",
                "rawvideo",
                "-pixel_format",
                format,
                "-video_size",
                &size,
            ])
            .args(["-framerate", &fps, "-i", "pipe:0", "-an"])
            .args(["-c:v", "ffv1", "-level", "3", "-g", "1"])
            .args(["-threads", &threads(), "-slices", slices(layout)])
            .args(["-pix_fmt", output, "-flush_packets", "1", "-f", "avi", "-y"])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                CaptureError::new("ffmpeg-missing", format!("ffmpeg does not start: {error}"))
            })?;
        let muxed = Arc::new(AtomicU64::new(0));
        let progress = process.stdout.take().map(|out| {
            let muxed = muxed.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(out)
                    .lines()
                    .map_while(std::result::Result::ok)
                {
                    if let Some(count) = line.strip_prefix("frame=") {
                        muxed.store(count.trim().parse().unwrap_or(0), Ordering::Relaxed);
                    }
                }
            })
        });
        let errors = process.stderr.take().map(|err| {
            std::thread::spawn(move || {
                let lines = BufReader::new(err)
                    .lines()
                    .map_while(std::result::Result::ok);
                lines.last().unwrap_or_default().chars().take(300).collect()
            })
        });
        Ok(Self {
            path: path.to_owned(),
            layout,
            input: process.stdin.take(),
            process,
            muxed,
            progress,
            errors,
            submitted: 0,
            finished: false,
        })
    }

    /// Wait for ffmpeg, which ends when its input is closed.
    fn wait(&mut self) -> Result<()> {
        let end = Instant::now() + FINISH;
        let status = loop {
            if let Some(status) = self.process.try_wait()? {
                break status;
            }
            if Instant::now() >= end {
                return Err(CaptureError::new(
                    "ffmpeg-failed",
                    "ffmpeg did not complete the video.",
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if let Some(progress) = self.progress.take() {
            let _ = progress.join();
        }
        let errors = self.errors.take().and_then(|errors| errors.join().ok());
        if status.success() {
            return Ok(());
        }
        let errors = errors.unwrap_or_default();
        Err(CaptureError::new(
            "ffmpeg-failed",
            format!("ffmpeg could not write the video: {errors}"),
        ))
    }

    /// Frames and size of the finished file, as ffprobe sees them. It counts the packets, because
    /// decoding a long recording would take as long as recording it.
    fn probe(&self) -> Result<(u64, u64, u64)> {
        let output = command("ffprobe")
            .args(["-v", "error", "-count_packets", "-select_streams", "v:0"])
            .args([
                "-show_entries",
                "stream=width,height,nb_read_packets",
                "-of",
                "json",
            ])
            .arg(&self.path)
            .stdin(Stdio::null())
            .output()?;
        let report: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        let stream = &report["streams"][0];
        let packets = stream["nb_read_packets"]
            .as_str()
            .and_then(|count| count.parse().ok());
        match (packets, stream["width"].as_u64(), stream["height"].as_u64()) {
            (Some(packets), Some(width), Some(height)) => Ok((packets, width, height)),
            _ => Err(CaptureError::new(
                "ffmpeg-failed",
                "The finished video cannot be read.",
            )),
        }
    }
}

impl FrameWriter for AviWriter {
    fn write(&mut self, frame: &Packet) -> Result<()> {
        if frame.layout != self.layout {
            return Err(CaptureError::layout_changed());
        }
        let written = match &mut self.input {
            Some(input) => input.write_all(frame.data()),
            None => {
                return Err(CaptureError::new(
                    "io-error",
                    "The recording is already finished.",
                ));
            }
        };
        if let Err(error) = written {
            // ffmpeg has ended, and it knows better why.
            self.input = None;
            self.wait()?;
            return Err(error.into());
        }
        self.submitted += 1;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.input = None;
        self.wait()?;
        let found = self.probe()?;
        let size = (u64::from(self.layout.width), u64::from(self.layout.height));
        if found != (self.submitted, size.0, size.1) {
            return Err(CaptureError::new(
                "ffmpeg-failed",
                format!("The video has {} of {} frames.", found.0, self.submitted),
            ));
        }
        self.muxed.store(found.0, Ordering::Relaxed);
        self.finished = true;
        Ok(())
    }

    fn frames(&self) -> u64 {
        self.muxed.load(Ordering::Relaxed).min(self.submitted)
    }

    fn bytes(&self) -> u64 {
        fs::metadata(&self.path).map_or(0, |file| file.len())
    }
}

impl Drop for AviWriter {
    fn drop(&mut self) {
        if !matches!(self.process.try_wait(), Ok(Some(_))) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::tests::from_raw;
    use crate::ser::tests::pattern;
    use crate::testing::{Folder, decode};

    #[test]
    fn ffv1_loses_no_pixel_and_no_frame() {
        if !available() {
            eprintln!("skipped: ffmpeg is not installed");
            return;
        }
        let folder = Folder::new();
        let kinds = [
            (PixelFormat::Mono, 8, "gray"),
            (PixelFormat::Mono, 16, "gray16le"),
            (PixelFormat::Grbg, 16, "gray16le"),
            (PixelFormat::Rggb, 8, "gray"),
            (PixelFormat::Rgb, 8, "rgb24"),
            (PixelFormat::Bgr, 8, "bgr24"),
        ];
        let sizes = [(4, 4), (62, 90), (66, 70)];
        for ((format, depth, name), (width, height)) in kinds
            .into_iter()
            .flat_map(|kind| sizes.map(|size| (kind, size)))
        {
            let layout = Layout {
                width,
                height,
                depth,
                format,
            };
            let path = folder.join(&format!("{}{depth}-{width}.avi.partial", format.name()));
            let frame = |n| from_raw(width, height, depth, format, &pattern(layout, n));
            let mut writer = AviWriter::new(&path, &frame(0), 25.0).unwrap();
            let mut expected = Vec::new();
            for n in 0..4 {
                expected.extend(pattern(layout, n));
                writer.write(&frame(n)).unwrap();
            }
            writer.finish().unwrap();
            writer.finish().unwrap();
            assert_eq!(writer.frames(), 4);
            assert!(writer.bytes() > 0);
            assert!(decode(&path, name).unwrap() == expected, "{layout:?}");
        }
    }

    #[test]
    fn colour_with_16_bits_is_refused() {
        let frame = from_raw(2, 2, 16, PixelFormat::Rgb, &[0; 24]);
        assert_eq!(
            pixel_format(frame.layout).unwrap_err().reason,
            "unsupported-pixel-format"
        );
    }

    #[test]
    fn a_failing_ffmpeg_is_reported() {
        if !available() {
            return;
        }
        let folder = Folder::new();
        let frame = from_raw(4, 4, 8, PixelFormat::Mono, &[0; 16]);
        // An impossible rate makes ffmpeg end at once.
        let mut writer = AviWriter::new(&folder.join("x.avi"), &frame, -1.0).unwrap();
        let _ = writer.write(&frame);
        assert_eq!(writer.finish().unwrap_err().reason, "ffmpeg-failed");
    }
}
