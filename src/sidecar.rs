// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/CaptureEngine.cs

//! What was recorded, beside the video: as JSON for programs and as text for people.

use crate::engine::{Session, Status, Temperature, Written, now_ns};
use crate::error::{CaptureError, Result};
use crate::source::CameraInfo;
use crate::writer::Format;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

const TIME_MEANING: &str = "Start of the exposure as Ferrosky reports it, in UTC. If the clock of the \
computer was set during the recording, the times go on without the step.";

fn time(ns: u64) -> String {
    jiff::Timestamp::from_nanosecond(i128::from(ns))
        .map_or_else(|_| String::new(), |time| time.to_string())
}

fn show(value: Option<impl ToString>) -> String {
    value.map_or("Unavailable".to_owned(), |value| value.to_string())
}

/// Write `video.json` and `video.txt` beside `video.ser`.
///
/// # Errors
/// The files exist or cannot be written. The video is not affected.
pub fn save(
    video: &Path,
    session: &Session,
    written: &Written,
    camera_end: Option<&CameraInfo>,
    status: &Status,
    temperature: Temperature,
) -> Result<()> {
    let Some(plan) = &session.plan else {
        return Ok(());
    };
    let (request, settings, camera) = (&plan.request, &session.settings, &session.camera);
    let ended = now_ns();
    let span = written.last_ns.saturating_sub(written.first_ns) as f64 / 1e9;
    let frames = status.written_frames;
    let fps = (frames > 1 && span > 0.0).then(|| (frames - 1) as f64 / span);
    let avi = request.format == Format::Avi;
    let image = written.image.map(|(layout, origin)| {
        json!({
            "width": layout.width,
            "height": layout.height,
            "bitDepth": layout.depth,
            "pixelFormat": layout.format.name(),
            "pixelEndianness": "little",
            "binning": settings.binning,
            "left": origin.0,
            "top": origin.1,
        })
    });
    let bayer = written
        .image
        .is_some_and(|(layout, _)| layout.format.mosaic().is_some());
    let facts = json!({
        "plugin": "lucky-imaging",
        "pluginVersion": env!("CARGO_PKG_VERSION"),
        "simulation": session.practice,
        "camera": camera,
        "cameraEnd": camera_end,
        "sensorTemperature": temperature,
        "settings": settings,
        "image": image,
        "format": request.format,
        "codec": if avi { "FFV1" } else { "raw" },
        "bayerInVideo": (avi && bayer).then_some("The mosaic is stored as a grey picture; image.pixelFormat names its pattern."),
        "target": request.target,
        "filter": request.filter,
        "startedUtc": time(session.started_ns),
        "endedUtc": time(ended),
        "firstFrameUtc": time(written.first_ns),
        "lastFrameUtc": time(written.last_ns),
        "recordedSeconds": span,
        "recordedFps": fps,
        "timestampsInVideo": written.has_times,
        "timestampMeaning": TIME_MEANING,
        "statistics": status,
    });
    let text = text(video, &facts, session, status, temperature);
    // An unfinished video keeps its `.partial`, but the names beside it do not need it.
    let video = if video.extension().is_some_and(|end| end == "partial") {
        video.with_extension("")
    } else {
        video.to_owned()
    };
    write(
        &video.with_extension("json"),
        &serde_json::to_vec_pretty(&facts)?,
    )?;
    write(&video.with_extension("txt"), text.as_bytes())
}

fn write(path: &Path, content: &[u8]) -> Result<()> {
    if path.exists() {
        return Err(CaptureError::new(
            "output-exists",
            format!("{} already exists.", path.display()),
        ));
    }
    let partial = path.with_added_extension("partial");
    fs::write(&partial, content)?;
    Ok(fs::rename(partial, path)?)
}

/// The same facts for people.
fn text(
    video: &Path,
    facts: &Value,
    session: &Session,
    status: &Status,
    temperature: Temperature,
) -> String {
    let (settings, camera) = (&session.settings, &session.camera);
    let word = |name: &str| facts[name].as_str().unwrap_or_default().to_owned();
    let state = camera.status.as_ref();
    let mut text = format!("Ferrosky Lucky Imaging {}\n\n", env!("CARGO_PKG_VERSION"));
    let lines = [
        (
            "File",
            show(video.file_name().map(|name| name.to_string_lossy())),
        ),
        ("Camera", camera.name.clone()),
        ("Driver version", show(camera.driver.as_ref())),
        ("Target", word("target")),
        ("Filter", word("filter")),
        ("Capture start (UTC)", word("startedUtc")),
        ("Capture end (UTC)", word("endedUtc")),
        ("First recorded frame (UTC)", word("firstFrameUtc")),
        ("Last recorded frame (UTC)", word("lastFrameUtc")),
        ("Recorded frames", status.written_frames.to_string()),
        ("Recorded average FPS", show(facts["recordedFps"].as_f64())),
        (
            "Recorded frame span (s)",
            facts["recordedSeconds"].to_string(),
        ),
        ("Exposure (ms)", settings.exposure_ms.to_string()),
        (
            "Gain",
            show(settings.gain.or(state.and_then(|state| state.gain))),
        ),
        (
            "Offset",
            show(settings.offset.or(state.and_then(|state| state.offset))),
        ),
        (
            "USB limit",
            show(
                settings
                    .usb_limit
                    .or(state.and_then(|state| state.usb_limit)),
            ),
        ),
        ("Binning", settings.binning.to_string()),
        ("Region", settings.region.clone()),
        ("Image layout", facts["image"].to_string()),
        ("Stop reason", show(status.stop_reason)),
        ("Lost frames", status.dropped_frames.to_string()),
        (
            "Lost on the way from the camera",
            status.camera_dropped_frames.to_string(),
        ),
        (
            "Lost on the way because Ferrosky was too slow",
            status.host_dropped_frames.to_string(),
        ),
        (
            "Lost because the disk was slow",
            status.queue_dropped_frames.to_string(),
        ),
        ("Times in the video", facts["timestampsInVideo"].to_string()),
        ("Sensor temperature start (C)", show(temperature.start)),
        ("Sensor temperature end (C)", show(temperature.end)),
        ("Sensor temperature min (C)", show(temperature.minimum)),
        ("Sensor temperature max (C)", show(temperature.maximum)),
        ("Sensor temperature mean (C)", show(temperature.mean)),
        ("Timestamp meaning", TIME_MEANING.to_owned()),
    ];
    for (name, value) in lines {
        let _ = writeln!(text, "{name}={value}");
    }
    text
}
