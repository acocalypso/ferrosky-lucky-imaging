// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/SerWriter.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/SerRecovery.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/SerFrameReader.cs

//! SER version 3: raw frames, then a time for each of them.
//!
//! While a recording runs, the times go into a file beside it and the number of frames in the header
//! is brought up to date every two seconds. A recording that was interrupted can be copied into a
//! whole file with [`recover`].

use crate::disk;
use crate::error::{CaptureError, Result};
use crate::frame::{Layout, Packet, PixelFormat};
use crate::writer::FrameWriter;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const HEADER: usize = 178;
const MAGIC: &[u8; 14] = b"LUCAM-RECORDER";
const AT_COLOR: usize = 18;
const AT_WIDTH: usize = 26;
const AT_HEIGHT: usize = 30;
const AT_DEPTH: usize = 34;
const AT_COUNT: usize = 38;
const AT_OBSERVER: usize = 42;
const AT_INSTRUMENT: usize = 82;
const AT_LOCAL: usize = 162;
const AT_UTC: usize = 170;
/// Time between two checkpoints.
const CHECKPOINT: Duration = Duration::from_secs(2);
/// 1970 in steps of 100 ns since the year 1, as SER counts.
const UNIX_TICKS: u64 = 621_355_968_000_000_000;

/// A time as SER writes it.
fn ticks(unix_ns: u64) -> u64 {
    UNIX_TICKS + unix_ns / 100
}

/// The same moment on the clock of the wall.
fn local_ticks(utc_ticks: u64) -> u64 {
    let seconds = i64::try_from(utc_ticks.saturating_sub(UNIX_TICKS) / 10_000_000).unwrap_or(0);
    let offset = jiff::Timestamp::from_second(seconds).map_or(0, |time| {
        i64::from(jiff::tz::TimeZone::system().to_offset(time).seconds())
    });
    utc_ticks.saturating_add_signed(offset * 10_000_000)
}

fn color_id(format: PixelFormat) -> Result<u32> {
    Ok(match format {
        PixelFormat::Mono => 0,
        PixelFormat::Rggb => 8,
        PixelFormat::Grbg => 9,
        PixelFormat::Gbrg => 10,
        PixelFormat::Bggr => 11,
        PixelFormat::Rgb => 100,
        PixelFormat::Bgr => 101,
        PixelFormat::Unknown => {
            return Err(CaptureError::new(
                "unsupported-pixel-format",
                "The colour pattern of this camera cannot be written to a video.",
            ));
        }
    })
}

/// The file with the times of a recording that is not finished.
fn spool_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".timestamps.partial");
    name.into()
}

fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
}

/// Writes one SER file.
#[derive(Debug)]
pub struct SerWriter {
    path: PathBuf,
    output: File,
    /// The times; `None` once the file is finished.
    spool: Option<BufWriter<File>>,
    layout: Layout,
    reserve: u64,
    first_ticks: u64,
    frames: u64,
    bytes: u64,
    checkpoint: Instant,
}

impl SerWriter {
    /// Create `path` for frames like `first`. `reserve` bytes of the disk stay free.
    ///
    /// # Errors
    /// The file exists or cannot be created, or SER has no name for the colours.
    pub fn new(path: &Path, first: &Packet, camera: &str, reserve: u64) -> Result<Self> {
        let layout = first.layout;
        let mut header = [0; HEADER];
        header[..MAGIC.len()].copy_from_slice(MAGIC);
        put(&mut header, AT_COLOR, color_id(layout.format)?);
        // Offset 22 stays 0: every reader takes that as little-endian, whatever the document says.
        put(&mut header, AT_WIDTH, layout.width);
        put(&mut header, AT_HEIGHT, layout.height);
        put(&mut header, AT_DEPTH, u32::from(layout.depth));
        put_text(&mut header, AT_OBSERVER, "Ferrosky Lucky Imaging");
        put_text(&mut header, AT_INSTRUMENT, camera);
        // The local time stays 0 until the times of all frames are safe on the disk.
        header[AT_UTC..AT_UTC + 8].copy_from_slice(&ticks(first.time_ns).to_le_bytes());
        let mut output = create(path)?;
        let spool = create(&spool_of(path))?;
        output.write_all(&header)?;
        Ok(Self {
            path: path.to_owned(),
            output,
            spool: Some(BufWriter::new(spool)),
            layout,
            reserve,
            first_ticks: 0,
            frames: 0,
            bytes: HEADER as u64,
            checkpoint: Instant::now(),
        })
    }

    fn end(&self) -> u64 {
        HEADER as u64 + self.frames * self.layout.bytes() as u64
    }

    /// Bring everything so far to the disk, so that a crash loses at most what follows.
    ///
    /// # Errors
    /// The disk failed.
    pub fn save(&mut self) -> Result<()> {
        let count = u32::try_from(self.frames).unwrap_or(u32::MAX);
        self.output.seek(SeekFrom::Start(AT_COUNT as u64))?;
        self.output.write_all(&count.to_le_bytes())?;
        self.output.seek(SeekFrom::Start(self.end()))?;
        if let Some(spool) = &mut self.spool {
            spool.flush()?;
            spool.get_ref().sync_data()?;
        }
        self.output.sync_data()?;
        self.checkpoint = Instant::now();
        Ok(())
    }
}

impl FrameWriter for SerWriter {
    fn write(&mut self, frame: &Packet) -> Result<()> {
        let Some(spool) = &mut self.spool else {
            return Err(CaptureError::new(
                "io-error",
                "The recording is already finished.",
            ));
        };
        if frame.layout != self.layout {
            return Err(CaptureError::layout_changed());
        }
        if self.frames >= i32::MAX as u64 {
            return Err(CaptureError::new(
                "io-error",
                "A SER file cannot hold more frames.",
            ));
        }
        let time = ticks(frame.time_ns);
        self.output.write_all(frame.data())?;
        spool.write_all(&time.to_le_bytes())?;
        if self.frames == 0 {
            self.first_ticks = time;
        }
        self.frames += 1;
        self.bytes = self.end();
        if self.checkpoint.elapsed() >= CHECKPOINT {
            self.save()?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if self.spool.is_none() {
            return Ok(());
        }
        // Take back what an earlier attempt to finish may have left, and half a frame.
        self.output.seek(SeekFrom::Start(AT_LOCAL as u64))?;
        self.output.write_all(&[0; 8])?;
        self.output.set_len(self.end())?;
        self.save()?;
        let folder = self.path.parent().unwrap_or(Path::new("."));
        if disk::free(folder)?.saturating_sub(self.reserve) < self.frames * 8 {
            return Err(CaptureError::new(
                "disk-space-low",
                "The disk is too full for the times of the frames. The unfinished recording is kept.",
            ));
        }
        if let Some(spool) = &mut self.spool {
            let times = spool.get_mut();
            times.set_len(self.frames * 8)?;
            times.rewind()?;
            io::copy(times, &mut self.output)?;
        }
        self.output.sync_data()?;
        self.bytes = self.end() + self.frames * 8;
        if self.frames > 0 {
            // Only now the header says that there are times.
            self.output.seek(SeekFrom::Start(AT_LOCAL as u64))?;
            self.output
                .write_all(&local_ticks(self.first_ticks).to_le_bytes())?;
            self.output.write_all(&self.first_ticks.to_le_bytes())?;
            self.output.sync_all()?;
        }
        self.spool = None;
        fs::remove_file(spool_of(&self.path))?;
        Ok(())
    }

    fn frames(&self) -> u64 {
        self.frames
    }

    fn bytes(&self) -> u64 {
        self.bytes
    }

    fn has_times(&self) -> bool {
        self.spool.is_none() && self.frames > 0
    }
}

fn put(header: &mut [u8; HEADER], at: usize, value: u32) {
    header[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_text(header: &mut [u8; HEADER], at: usize, text: &str) {
    let printable = text.bytes().filter(|b| (b' '..=b'~').contains(b));
    for (to, from) in header[at..at + 40].iter_mut().zip(printable) {
        *to = from;
    }
}

/// What the header of a SER file says.
struct Header {
    raw: [u8; HEADER],
    layout: Layout,
    count: u64,
    timed: bool,
}

impl Header {
    fn read(file: &mut File) -> Result<Self> {
        let invalid = || CaptureError::new("invalid-ser", "This is no SER file that can be read.");
        let mut raw = [0; HEADER];
        file.read_exact(&mut raw).map_err(|_| invalid())?;
        let get = |at: usize| u32::from_le_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]]);
        let format = match get(AT_COLOR) {
            0 => PixelFormat::Mono,
            8 => PixelFormat::Rggb,
            9 => PixelFormat::Grbg,
            10 => PixelFormat::Gbrg,
            11 => PixelFormat::Bggr,
            100 => PixelFormat::Rgb,
            101 => PixelFormat::Bgr,
            _ => return Err(invalid()),
        };
        let layout = Layout {
            width: get(AT_WIDTH),
            height: get(AT_HEIGHT),
            depth: u8::try_from(get(AT_DEPTH)).unwrap_or(0),
            format,
        };
        let side = 1..=65_536;
        if raw[..MAGIC.len()] != MAGIC[..]
            || !side.contains(&layout.width)
            || !side.contains(&layout.height)
            || !(8..=16).contains(&layout.depth)
        {
            return Err(invalid());
        }
        Ok(Self {
            layout,
            count: u64::from(get(AT_COUNT)),
            timed: raw[AT_LOCAL..AT_LOCAL + 8].iter().any(|byte| *byte != 0),
            raw,
        })
    }
}

/// What [`recover`] saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovered {
    /// Whole frames in the new file.
    pub frames: u64,
    /// Bytes behind the last whole frame that were left out.
    pub discarded: u64,
}

/// Copy the whole frames of an interrupted recording into a new file, with their times when the file
/// with the times is still there. The source is never changed.
///
/// # Errors
/// The source is no SER file or has no whole frame, or `target` exists.
pub fn recover(source: &Path, target: &Path) -> Result<Recovered> {
    let nothing = || CaptureError::new("invalid-ser", "The recording has no whole frame.");
    if target.exists() {
        return Err(CaptureError::new(
            "output-exists",
            format!("{} already exists.", target.display()),
        ));
    }
    let mut input = File::open(source)?;
    let mut header = Header::read(&mut input)?;
    let frame = header.layout.bytes() as u64;
    let data = input.metadata()?.len() - HEADER as u64;
    let mut spool = match File::open(spool_of(source)) {
        Ok(spool) if !header.timed => Some(spool),
        _ => None,
    };
    let mut frames = if header.timed {
        header.count
    } else {
        data / frame
    };
    if let Some(spool) = &spool {
        // Behind the last known time there may be times that were being added, and no pixels.
        frames = frames.min(spool.metadata()?.len() / 8);
    }
    let count = u32::try_from(frames)
        .ok()
        .filter(|count| *count > 0)
        .ok_or_else(nothing)?;
    let trailer = if header.timed { frames * 8 } else { 0 };
    let used = frames
        .checked_mul(frame)
        .and_then(|bytes| bytes.checked_add(trailer));
    let discarded = used
        .and_then(|used| data.checked_sub(used))
        .ok_or_else(nothing)?;
    if let Some(spool) = &mut spool {
        let mut first = [0; 8];
        spool.read_exact(&mut first)?;
        spool.rewind()?;
        let local = local_ticks(u64::from_le_bytes(first));
        header.raw[AT_LOCAL..AT_LOCAL + 8].copy_from_slice(&local.to_le_bytes());
        header.raw[AT_UTC..AT_UTC + 8].copy_from_slice(&first);
    }
    put(&mut header.raw, AT_COUNT, count);

    let mut partial = target.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    let mut output = create(&partial)?;
    output.write_all(&header.raw)?;
    let copied = io::copy(&mut Read::take(&mut input, frames * frame), &mut output)?;
    let expected = if header.timed || spool.is_some() {
        frames * 8
    } else {
        0
    };
    // A finished file has the times right behind the frames.
    let times: &mut dyn Read = match &mut spool {
        Some(spool) => spool,
        None => &mut input,
    };
    let stamped = io::copy(&mut Read::take(times, expected), &mut output)?;
    if copied != frames * frame || stamped != expected {
        return Err(nothing());
    }
    output.sync_all()?;
    drop(output);
    fs::rename(&partial, target)?;
    Ok(Recovered { frames, discarded })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::frame::tests::{from_raw, from_values};
    use crate::testing::{Folder, decode};

    /// Reads finished files, as a stacking program does.
    pub struct SerReader {
        header: Header,
        input: File,
        big_endian: bool,
    }

    impl SerReader {
        pub fn open(path: &Path) -> Result<Self> {
            let mut input = File::open(path)?;
            let header = Header::read(&mut input)?;
            let expected = HEADER as u64 + header.count * header.layout.bytes() as u64;
            let length = input.metadata()?.len();
            if header.count == 0 || (length != expected && length != expected + header.count * 8) {
                return Err(CaptureError::new("invalid-ser", "truncated"));
            }
            Ok(Self {
                big_endian: header.raw[22] == 1,
                header,
                input,
            })
        }

        pub fn layout(&self) -> Layout {
            self.header.layout
        }

        pub fn frames(&self) -> u64 {
            self.header.count
        }

        pub fn frame(&mut self, index: u64) -> Vec<u16> {
            let mut bytes = vec![0; self.header.layout.bytes()];
            let at = HEADER as u64 + index * bytes.len() as u64;
            self.input.seek(SeekFrom::Start(at)).unwrap();
            self.input.read_exact(&mut bytes).unwrap();
            if !self.header.layout.wide() {
                return bytes.into_iter().map(u16::from).collect();
            }
            let pairs = bytes.as_chunks::<2>().0.iter();
            if self.big_endian {
                pairs.map(|pair| u16::from_be_bytes(*pair)).collect()
            } else {
                pairs.map(|pair| u16::from_le_bytes(*pair)).collect()
            }
        }

        /// The times in ticks.
        pub fn times(&mut self) -> Vec<u64> {
            let at = HEADER as u64 + self.header.count * self.header.layout.bytes() as u64;
            self.input.seek(SeekFrom::Start(at)).unwrap();
            let mut bytes = Vec::new();
            self.input.read_to_end(&mut bytes).unwrap();
            bytes
                .as_chunks::<8>()
                .0
                .iter()
                .map(|time| u64::from_le_bytes(*time))
                .collect()
        }
    }

    /// Different pixels for every frame.
    pub fn pattern(layout: Layout, sequence: u32) -> Vec<u8> {
        let values = (0..layout.samples() as u32)
            .map(|i| (i * 137 + sequence * 31) % (u32::from(layout.maximum()) + 1));
        if layout.wide() {
            values
                .flat_map(|value| (value as u16).to_le_bytes())
                .collect()
        } else {
            values.map(|value| value as u8).collect()
        }
    }

    const FORMATS: [PixelFormat; 7] = [
        PixelFormat::Mono,
        PixelFormat::Rggb,
        PixelFormat::Grbg,
        PixelFormat::Gbrg,
        PixelFormat::Bggr,
        PixelFormat::Rgb,
        PixelFormat::Bgr,
    ];

    fn number(file: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(file[at..at + 4].try_into().unwrap())
    }

    fn long(file: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(file[at..at + 8].try_into().unwrap())
    }

    #[test]
    fn every_layout_has_the_right_header_and_decodes_elsewhere() {
        let folder = Folder::new();
        for (format, depth) in FORMATS.into_iter().flat_map(|f| [(f, 8), (f, 16), (f, 12)]) {
            let layout = Layout {
                width: 4,
                height: 4,
                depth,
                format,
            };
            let path = folder.join(&format!("{}{depth}.ser", format.name()));
            let frame = |n| from_raw(4, 4, depth, format, &pattern(layout, n));
            let mut writer = SerWriter::new(&path, &frame(0), "Test camera", 0).unwrap();
            let mut expected = Vec::new();
            for n in 0..4 {
                expected.extend(pattern(layout, n));
                writer.write(&frame(n)).unwrap();
            }
            writer.finish().unwrap();
            assert_eq!(writer.frames(), 4);
            let file = fs::read(&path).unwrap();
            assert_eq!(&file[..14], MAGIC);
            assert_eq!(number(&file, 18), color_id(format).unwrap());
            assert_eq!(
                [22, 26, 30, 34, 38].map(|at| number(&file, at)),
                [0, 4, 4, u32::from(depth), 4]
            );
            assert!(long(&file, 162) > 0);
            assert_eq!(file[178..178 + expected.len()], expected);
            assert_eq!(file.len(), 178 + expected.len() + 4 * 8);
            let wide = layout.wide();
            let name = match format {
                PixelFormat::Mono if wide => "gray16le".to_owned(),
                PixelFormat::Mono => "gray".to_owned(),
                PixelFormat::Rgb if wide => "rgb48le".to_owned(),
                PixelFormat::Rgb => "rgb24".to_owned(),
                PixelFormat::Bgr if wide => "bgr48le".to_owned(),
                PixelFormat::Bgr => "bgr24".to_owned(),
                bayer => format!(
                    "bayer_{}{}",
                    bayer.name().to_lowercase(),
                    if wide { "16le" } else { "8" }
                ),
            };
            if let Some(decoded) = decode(&path, &name) {
                assert_eq!(decoded, expected, "{name}");
            }
        }
    }

    #[test]
    fn both_byte_orders_are_read_back() {
        let folder = Folder::new();
        for format in FORMATS {
            let values: Vec<u16> = (0..32 * 24 * format.channels() as u32)
                .map(|i| (i * 21) as u16)
                .collect();
            let frame = from_values((32, 24, 16), format, &values).unwrap();
            let path = folder.join(&format!("{}.ser", format.name()));
            let mut writer = SerWriter::new(&path, &frame, "", 0).unwrap();
            writer.write(&frame).unwrap();
            writer.finish().unwrap();
            let mut reader = SerReader::open(&path).unwrap();
            assert_eq!((reader.layout(), reader.frames()), (frame.layout, 1));
            assert_eq!(reader.frame(0), values);
            let mut bytes = fs::read(&path).unwrap();
            bytes[22] = 1;
            bytes[178..]
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .for_each(|pair| pair.reverse());
            fs::write(&path, bytes).unwrap();
            assert_eq!(SerReader::open(&path).unwrap().frame(0), values);
        }
        let bad = folder.join("bad.ser");
        fs::write(&bad, [0; 178]).unwrap();
        assert!(SerReader::open(&bad).is_err());
    }

    #[test]
    fn a_layout_must_not_change_and_files_are_never_overwritten() {
        let folder = Folder::new();
        let path = folder.join("test.ser");
        let frame = from_raw(4, 4, 8, PixelFormat::Mono, &[0; 16]);
        let mut writer = SerWriter::new(&path, &frame, "", 0).unwrap();
        writer.write(&frame).unwrap();
        let other = from_raw(2, 2, 8, PixelFormat::Mono, &[0; 4]);
        assert_eq!(
            writer.write(&other).unwrap_err().reason,
            "frame-layout-changed"
        );
        writer.finish().unwrap();
        assert!(SerWriter::new(&path, &frame, "", 0).is_err());
        assert_eq!(fs::metadata(&path).unwrap().len(), 202);
        let unknown = from_raw(2, 2, 8, PixelFormat::Unknown, &[0; 4]);
        let error = SerWriter::new(&folder.join("x.ser"), &unknown, "", 0).unwrap_err();
        assert_eq!(error.reason, "unsupported-pixel-format");
    }

    #[test]
    fn a_large_colour_frame_is_written_without_cropping() {
        let (width, height) = (6224_u32, 4168_u32);
        let folder = Folder::new();
        let path = folder.join("large.ser");
        let mut values = vec![0_u16; (width * height) as usize];
        values[0] = 123;
        *values.last_mut().unwrap() = 65535;
        let frame = from_values((width, height, 16), PixelFormat::Rggb, &values).unwrap();
        let mut writer = SerWriter::new(&path, &frame, "", 0).unwrap();
        writer.write(&frame).unwrap();
        writer.finish().unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            178 + u64::from(width * height) * 2 + 8
        );
        let read = SerReader::open(&path).unwrap().frame(0);
        assert_eq!((read[0], read.last().copied()), (123, Some(65535)));
    }

    #[test]
    fn the_trailer_has_exact_times_with_the_real_cadence() {
        let folder = Folder::new();
        let path = folder.join("timed.ser");
        let start = "2026-10-21T14:30:00+02:00"
            .parse::<jiff::Timestamp>()
            .unwrap();
        let start = u64::try_from(start.as_nanosecond()).unwrap();
        let mut frame = from_raw(2, 2, 8, PixelFormat::Mono, &[1, 2, 3, 4]);
        frame.time_ns = start;
        let mut writer = SerWriter::new(&path, &frame, "Test camera", 0).unwrap();
        for n in 0..3 {
            frame.time_ns = start + n * 40_000_000;
            writer.write(&frame).unwrap();
        }
        writer.finish().unwrap();
        writer.finish().unwrap();
        assert_eq!(writer.bytes(), 178 + 12 + 24);
        let bytes = fs::read(&path).unwrap();
        // 21 October 2026, 12:30 UTC.
        assert_eq!(long(&bytes, 170), 639_281_826_000_000_000);
        assert_eq!(long(&bytes, 162), local_ticks(639_281_826_000_000_000));
        let times = SerReader::open(&path).unwrap().times();
        assert_eq!(
            times,
            [0, 400_000, 800_000].map(|more| 639_281_826_000_000_000 + more)
        );
        assert!(!spool_of(&path).exists());
        let copy = folder.join("copy.ser");
        assert_eq!(recover(&path, &copy).unwrap().frames, 3);
        assert_eq!(fs::read(&copy).unwrap(), bytes);
    }

    fn append(path: &Path, bytes: &[u8]) {
        OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    #[test]
    fn a_checkpoint_and_a_copy_save_the_whole_frames() {
        let folder = Folder::new();
        let (source, target) = (folder.join("cut.ser.partial"), folder.join("saved.ser"));
        let pixels: Vec<u8> = (0..16).collect();
        let frame = from_raw(4, 4, 8, PixelFormat::Mono, &pixels);
        let mut writer = SerWriter::new(&source, &frame, "", 0).unwrap();
        writer.write(&frame).unwrap();
        writer.save().unwrap();
        writer.write(&frame).unwrap();
        // The program ends without `finish`: the header still counts one frame.
        drop(writer);
        append(&source, &[0; 7]);
        let original = fs::read(&source).unwrap();
        assert_eq!(number(&original, 38), 1);
        let saved = recover(&source, &target).unwrap();
        assert_eq!(
            saved,
            Recovered {
                frames: 2,
                discarded: 7
            }
        );
        assert_eq!(fs::read(&source).unwrap(), original);
        let bytes = fs::read(&target).unwrap();
        assert_eq!((bytes.len(), number(&bytes, 38)), (178 + 32 + 16, 2));
        assert_eq!(bytes[178..210], pixels.repeat(2));
        assert_eq!(
            recover(&source, &target).unwrap_err().reason,
            "output-exists"
        );
    }

    #[test]
    fn a_full_disk_keeps_the_recording_and_its_times() {
        let folder = Folder::new();
        let path = folder.join("full.ser.partial");
        let frame = from_raw(2, 2, 8, PixelFormat::Mono, &[0; 4]);
        let mut writer = SerWriter::new(&path, &frame, "", u64::MAX).unwrap();
        writer.write(&frame).unwrap();
        assert_eq!(writer.finish().unwrap_err().reason, "disk-space-low");
        assert!(!writer.has_times());
        drop(writer);
        let bytes = fs::read(&path).unwrap();
        assert_eq!((long(&bytes, 162), bytes.len()), (0, 178 + 4));
        assert!(spool_of(&path).exists());
        let target = folder.join("saved.ser");
        assert_eq!(recover(&path, &target).unwrap().frames, 1);
        assert_eq!(fs::metadata(&target).unwrap().len(), 178 + 4 + 8);
    }

    #[test]
    fn a_copy_without_known_times_invents_none() {
        let folder = Folder::new();
        let (source, copy) = (folder.join("old.ser.partial"), folder.join("copy.ser"));
        let frame = from_raw(4, 4, 8, PixelFormat::Mono, &[0; 16]);
        SerWriter::new(&source, &frame, "", 0)
            .unwrap()
            .write(&frame)
            .unwrap();
        fs::remove_file(spool_of(&source)).unwrap();
        append(&source, &[0; 3]);
        assert_eq!(
            recover(&source, &copy).unwrap(),
            Recovered {
                frames: 1,
                discarded: 3
            }
        );
        let bytes = fs::read(&copy).unwrap();
        assert_eq!((bytes.len(), long(&bytes, 162)), (178 + 16, 0));
    }

    #[test]
    fn times_behind_the_frames_are_not_taken_for_tiny_frames() {
        let folder = Folder::new();
        let (source, copy) = (folder.join("cut.ser.partial"), folder.join("copy.ser"));
        let frame = from_raw(1, 1, 8, PixelFormat::Mono, &[42]);
        let mut writer = SerWriter::new(&source, &frame, "", 0).unwrap();
        writer.write(&frame).unwrap();
        writer.write(&frame).unwrap();
        drop(writer);
        let times = fs::read(spool_of(&source)).unwrap();
        append(&source, &times);
        assert_eq!(recover(&source, &copy).unwrap().frames, 2);
        let bytes = fs::read(&copy).unwrap();
        assert_eq!(
            (&bytes[178..180], &bytes[180..]),
            (&[42, 42][..], &times[..])
        );
    }
}
