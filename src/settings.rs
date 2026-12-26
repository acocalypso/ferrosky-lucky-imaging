// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/CameraContracts.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/CaptureEngine.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/NinaStandardCameraAdapter.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/RoiAcquisition.cs

//! What can be set: the camera for a session, a recording, and the section in the settings of
//! Ferrosky.

use crate::error::{CaptureError, Result};
use crate::finder::{self, Object};
use crate::paths;
use crate::source::CameraInfo;
use crate::writer::Format;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

/// Regions start at a multiple of this: many cameras move them only in such steps.
const REGION_STEP: u32 = 8;
/// The region that is no region.
pub const WHOLE_SENSOR: &str = "Whole sensor";
/// What the form sends when the region stays as it is.
pub const AS_BEFORE: &str = "As before";
/// Sizes that the page offers, largest first.
pub const SIZES: [(u32, u32); 6] = [
    (1920, 1080),
    (1280, 960),
    (1024, 768),
    (800, 600),
    (640, 480),
    (320, 240),
];

fn invalid(text: impl Into<String>) -> CaptureError {
    CaptureError::new("invalid-input", text)
}

/// How the camera runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CaptureSettings {
    /// Exposure time in milliseconds.
    pub exposure_ms: f64,
    /// Gain; without it the camera keeps the one it has.
    pub gain: Option<i32>,
    /// Offset; without it the camera keeps the one it has.
    pub offset: Option<i32>,
    /// USB limit; without it the camera keeps the one it has.
    pub usb_limit: Option<i32>,
    /// Binning.
    pub binning: u8,
    /// `Whole sensor` or a size like `640 x 480` in binned pixels.
    pub region: String,
    /// Left edge of the region; without it the region is in the middle.
    pub left: Option<u32>,
    /// Top edge of the region.
    pub top: Option<u32>,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            exposure_ms: 10.0,
            gain: None,
            offset: None,
            usb_limit: None,
            binning: 1,
            region: WHOLE_SENSOR.to_owned(),
            left: None,
            top: None,
        }
    }
}

impl CaptureSettings {
    /// The exposure time.
    pub fn exposure(&self) -> Duration {
        Duration::try_from_secs_f64(self.exposure_ms / 1000.0).unwrap_or_default()
    }

    /// One line for people.
    pub fn summary(&self) -> String {
        let gain = self
            .gain
            .map_or("gain as set in Ferrosky".to_owned(), |gain| {
                format!("gain {gain}")
            });
        let offset = self
            .offset
            .map_or(String::new(), |offset| format!(", offset {offset}"));
        let place = match (self.left, self.top) {
            (None, None) => String::new(),
            (left, top) => {
                let show =
                    |edge: Option<u32>| edge.map_or("middle".to_owned(), |edge| edge.to_string());
                format!(" at {}, {}", show(left), show(top))
            }
        };
        let binning = if self.binning > 1 {
            format!(", binning {}", self.binning)
        } else {
            String::new()
        };
        format!(
            "{} ms, {gain}{offset}, {}{place}{binning}",
            self.exposure_ms, self.region
        )
    }

    /// Check everything against the camera. Returns the region in binned pixels, or `None` for the
    /// whole sensor.
    ///
    /// # Errors
    /// The camera cannot do this.
    pub fn check(&self, camera: &CameraInfo) -> Result<Option<(u32, u32, u32, u32)>> {
        let seconds = self.exposure_ms / 1000.0;
        // The rounding of the driver must not refuse the shortest exposure itself.
        let (min, max) = (camera.exposure.0 * 0.999, camera.exposure.1 * 1.001);
        if !(seconds > 0.0 && (min..=max).contains(&seconds)) {
            return Err(CaptureError::new(
                "invalid-exposure",
                format!(
                    "This camera exposes from {} to {} ms.",
                    camera.exposure.0 * 1000.0,
                    camera.exposure.1 * 1000.0
                ),
            ));
        }
        if let (Some(gain), Some((low, high))) = (self.gain, camera.gain)
            && !(low..=high).contains(&gain)
        {
            return Err(CaptureError::new(
                "invalid-gain",
                format!("The gain of this camera goes from {low} to {high}."),
            ));
        }
        for (value, range, name) in [
            (self.offset, camera.offset, "offset"),
            (self.usb_limit, camera.usb_limit, "USB limit"),
        ] {
            let text = match (value, range) {
                (Some(_), None) => format!("The {name} of this camera cannot be set."),
                (Some(value), Some((low, high))) if !(low..=high).contains(&value) => {
                    format!("The {name} of this camera goes from {low} to {high}.")
                }
                _ => continue,
            };
            return Err(invalid(text));
        }
        if !camera.binnings.contains(&self.binning) {
            return Err(CaptureError::new(
                "invalid-binning",
                format!("This camera can bin by {:?}.", camera.binnings),
            ));
        }
        self.region(camera)
    }

    /// The same for the whole sensor.
    pub fn whole(&self) -> Self {
        Self {
            region: WHOLE_SENSOR.to_owned(),
            left: None,
            top: None,
            ..self.clone()
        }
    }

    /// The same with a region around `object`. The size stays when the object fits well; otherwise
    /// it is the smallest offered one with room for bad air and some drift.
    ///
    /// # Errors
    /// The object is too large for a region on this sensor of binned pixels.
    pub fn around(&self, object: &Object, sensor: (u32, u32)) -> Result<Self> {
        let room = |size: u32| size + size / 2 + 32;
        let needed = (room(object.size.0), room(object.size.1));
        let fits = |size: &(u32, u32)| {
            (needed.0..=sensor.0).contains(&size.0) && (needed.1..=sensor.1).contains(&size.1)
        };
        let size = parse_region(&self.region)?
            .filter(fits)
            .or_else(|| SIZES.into_iter().rev().find(fits))
            .ok_or_else(finder::too_large)?;
        Ok(self.placed(object.middle, size, sensor))
    }

    /// Keep the middle of the region of `before` when the size or the binning changes. Without a
    /// position of its own the region stays in the middle of the sensor.
    pub fn keep_middle(&mut self, before: &Self, camera: &CameraInfo) {
        let changed = self.region != before.region || self.binning != before.binning;
        if !changed || (before.left, before.top) == (None, None) {
            return;
        }
        (self.left, self.top) = (None, None);
        let old = before.region(camera).ok().flatten();
        let new = parse_region(&self.region).ok().flatten();
        let (Some(old), Some(size)) = (old, new) else {
            return;
        };
        let (from, to) = (
            u32::from(before.binning.max(1)),
            u32::from(self.binning.max(1)),
        );
        let middle = (
            (old.0 + old.2 / 2) * from / to,
            (old.1 + old.3 / 2) * from / to,
        );
        *self = self.placed(middle, size, (camera.width / to, camera.height / to));
    }

    /// With a region of this size around `middle`, as far as the sensor allows.
    fn placed(&self, middle: (u32, u32), size: (u32, u32), sensor: (u32, u32)) -> Self {
        let edge = |middle: u32, size: u32, sensor: u32| {
            let last = sensor.saturating_sub(size);
            Some(middle.saturating_sub(size / 2).min(last) / REGION_STEP * REGION_STEP)
        };
        Self {
            region: format!("{} x {}", size.0, size.1),
            left: edge(middle.0, size.0, sensor.0),
            top: edge(middle.1, size.1, sensor.1),
            ..self.clone()
        }
    }

    fn region(&self, camera: &CameraInfo) -> Result<Option<(u32, u32, u32, u32)>> {
        let Some((width, height)) = parse_region(&self.region)? else {
            return Ok(None);
        };
        let binning = u32::from(self.binning.max(1));
        let sensor = (camera.width / binning, camera.height / binning);
        let wrong = |text: String| Err(CaptureError::new("invalid-region", text));
        if width > sensor.0 || height > sensor.1 {
            return wrong(format!(
                "The region is larger than the sensor with {} x {} pixels.",
                sensor.0, sensor.1
            ));
        }
        if (width, height) == sensor {
            return Ok(None);
        }
        if !camera.can_subframe {
            return wrong(
                "This camera cannot read a part of its sensor. Choose the whole sensor.".to_owned(),
            );
        }
        let centre = |sensor: u32, size: u32| (sensor - size) / 2 / REGION_STEP * REGION_STEP;
        let left = self.left.unwrap_or(centre(sensor.0, width));
        let top = self.top.unwrap_or(centre(sensor.1, height));
        if left.saturating_add(width) > sensor.0 || top.saturating_add(height) > sensor.1 {
            return wrong("The region reaches over the edge of the sensor.".to_owned());
        }
        // A binned colour sensor delivers no mosaic any more.
        if camera.bayer && binning == 1 && [left, top, width, height].iter().any(|n| n % 2 != 0) {
            return wrong(
                "Position and size of the region must be even for a colour camera.".to_owned(),
            );
        }
        Ok(Some((left, top, width, height)))
    }
}

fn parse_region(text: &str) -> Result<Option<(u32, u32)>> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("whole sensor") {
        return Ok(None);
    }
    let size = text.split_once(['x', 'X']).and_then(|(width, height)| {
        Some((width.trim().parse().ok()?, height.trim().parse().ok()?))
    });
    match size {
        Some((width, height)) if width >= 16 && height >= 16 => Ok(Some((width, height))),
        _ => Err(CaptureError::new(
            "invalid-region",
            "Write the region as width x height, for example 640 x 480, or Whole sensor.",
        )),
    }
}

/// What to record.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RecordingRequest {
    /// Format of the file.
    pub format: Format,
    /// Stop after so many frames; 0 is no limit.
    pub frames: u64,
    /// Stop after so many seconds; 0 is no limit.
    pub duration_seconds: f64,
    /// Name of the target for the file.
    pub target: String,
    /// Name of the filter for the file.
    pub filter: String,
}

impl Default for RecordingRequest {
    fn default() -> Self {
        Self {
            format: Format::Ser,
            frames: 0,
            duration_seconds: 0.0,
            target: String::new(),
            filter: String::new(),
        }
    }
}

impl RecordingRequest {
    /// Check the limits.
    ///
    /// # Errors
    /// A limit is out of range or a text too long.
    pub fn check(&self) -> Result<()> {
        if self.frames > 100_000_000 {
            return Err(invalid("A recording can have at most 100 million frames."));
        }
        if !(0.0..=86_400.0).contains(&self.duration_seconds) {
            return Err(invalid("A recording can take at most 86400 seconds."));
        }
        if self.target.len() > 128 || self.filter.len() > 128 {
            return Err(invalid("The name of the target or filter is too long."));
        }
        Ok(())
    }

    /// The limit in frames.
    pub fn frame_limit(&self) -> Option<u64> {
        (self.frames > 0).then_some(self.frames)
    }

    /// The limit in seconds.
    pub fn time_limit(&self) -> Option<f64> {
        (self.duration_seconds > 0.0).then_some(self.duration_seconds)
    }
}

/// The section in the settings of Ferrosky.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Options {
    /// Folder for recordings; empty for the image folder of the profile.
    pub output_folder: String,
    /// Template for file names.
    pub file_name: String,
    /// Space on the disk that stays free, in GB.
    pub reserve_gb: f64,
    /// Pictures per second in the preview.
    pub preview_fps: u32,
    /// Speed at which players show an AVI.
    pub playback_fps: f64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            output_folder: String::new(),
            file_name: "{date}_{time}_{target}_{filter}_{camera}_{sequence}".to_owned(),
            reserve_gb: 2.0,
            preview_fps: 5,
            playback_fps: 25.0,
        }
    }
}

impl Options {
    /// The values from the settings section.
    ///
    /// # Errors
    /// A value is out of range.
    pub fn from_value(value: &Value) -> Result<Self> {
        let options: Self = if value.is_null() {
            Self::default()
        } else {
            serde_json::from_value(value.clone())?
        };
        let fits = (1..=15).contains(&options.preview_fps)
            && options.playback_fps > 0.0
            && options.playback_fps <= 240.0
            && (0.0..=100_000.0).contains(&options.reserve_gb);
        if !fits {
            return Err(invalid(
                "A value in the settings of the plugin is out of range.",
            ));
        }
        paths::check_template(&options.file_name)?;
        Ok(options)
    }

    /// The reserve in bytes.
    pub fn reserve(&self) -> u64 {
        (self.reserve_gb * 1e9) as u64
    }
}

/// `base` with the fields that `body` has. A field that is `null` or missing keeps its value.
///
/// # Errors
/// The body is no object or a value has the wrong type.
pub fn overlay<T: Serialize + DeserializeOwned>(base: &T, body: &[u8]) -> Result<T> {
    let mut merged = serde_json::to_value(base)?;
    if let (Some(fields), Some(merged)) = (object(body)?.as_object(), merged.as_object_mut()) {
        for (name, value) in fields.iter().filter(|(_, value)| !value.is_null()) {
            if let Some(field) = merged.get_mut(name) {
                *field = value.clone();
            }
        }
    }
    Ok(serde_json::from_value(merged)?)
}

/// The settings that a form asks for. Its region can be `As before`, and `width` with `height` stand
/// for a size of their own. Without a new position the region keeps its middle.
///
/// # Errors
/// The body is no object or a value has the wrong type.
pub fn from_form(
    base: &CaptureSettings,
    body: &[u8],
    camera: &CameraInfo,
) -> Result<CaptureSettings> {
    let mut form = object(body)?;
    if let Some(fields) = form.as_object_mut() {
        if fields
            .get("region")
            .is_some_and(|region| region == AS_BEFORE)
        {
            fields.remove("region");
        }
        match (fields.remove("width"), fields.remove("height")) {
            (None, None) => {}
            (Some(width), Some(height)) => {
                fields.insert("region".to_owned(), format!("{width} x {height}").into());
            }
            _ => return Err(invalid("Give both the width and the height of the region.")),
        }
    }
    let mut capture = overlay(base, &serde_json::to_vec(&form)?)?;
    if form["left"].is_null() && form["top"].is_null() {
        capture.keep_middle(base, camera);
    }
    Ok(capture)
}

/// The object in a body; an empty body is an empty object. Fields that are `null` are left out.
///
/// # Errors
/// The body is something else.
pub fn object(body: &[u8]) -> Result<Value> {
    if body.trim_ascii().is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    match serde_json::from_slice(body)? {
        Value::Null => Ok(Value::Object(serde_json::Map::new())),
        Value::Object(mut fields) => {
            fields.retain(|_, value| !value.is_null());
            Ok(Value::Object(fields))
        }
        _ => Err(invalid("The body must be an object.")),
    }
}

/// Read what [`save`] wrote; the defaults when there is nothing useful.
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    let text = std::fs::read(path).unwrap_or_default();
    serde_json::from_slice(&text).unwrap_or_default()
}

/// Keep something for the next start.
///
/// # Errors
/// The disk failed.
pub fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    let partial = path.with_extension("partial");
    std::fs::write(&partial, serde_json::to_vec_pretty(value)?)?;
    Ok(std::fs::rename(partial, path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn camera() -> CameraInfo {
        CameraInfo {
            width: 3840,
            height: 2160,
            bayer: true,
            can_subframe: true,
            exposure: (0.000_032, 2.0),
            gain: Some((0, 500)),
            offset: Some((0, 80)),
            binnings: vec![1, 2],
            ..CameraInfo::default()
        }
    }

    fn with(region: &str, left: Option<u32>, top: Option<u32>) -> CaptureSettings {
        CaptureSettings {
            region: region.to_owned(),
            left,
            top,
            ..CaptureSettings::default()
        }
    }

    #[test]
    fn regions_are_centred_and_stay_on_the_sensor() {
        let camera = camera();
        let region = |text, left, top| with(text, left, top).check(&camera);
        assert_eq!(region("Whole sensor", None, None), Ok(None));
        assert_eq!(region("3840 x 2160", None, None), Ok(None));
        assert_eq!(
            region("640 x 480", None, None),
            Ok(Some((1600, 840, 640, 480)))
        );
        assert_eq!(
            region("1000X1000", None, Some(0)),
            Ok(Some((1416, 0, 1000, 1000)))
        );
        for (text, left, top) in [
            ("640", None, None),
            ("8 x 8", None, None),
            ("4000 x 480", None, None),
            ("640 x 480", Some(3201), None),
            ("640 x 480", Some(u32::MAX), None),
            // Odd positions would change the order of the colours.
            ("640 x 480", Some(101), None),
            ("641 x 480", None, None),
        ] {
            let error = region(text, left, top).unwrap_err();
            assert_eq!(error.reason, "invalid-region", "{text} {left:?} {top:?}");
        }
        let mono = CameraInfo {
            bayer: false,
            ..camera.clone()
        };
        assert_eq!(
            with("641 x 480", Some(101), Some(3)).check(&mono),
            Ok(Some((101, 3, 641, 480)))
        );
        let binned = CaptureSettings {
            binning: 2,
            ..with("1920 x 1080", None, None)
        };
        assert_eq!(binned.check(&camera), Ok(None));
        let whole = CameraInfo {
            can_subframe: false,
            ..camera
        };
        assert_eq!(
            with("640 x 480", None, None)
                .check(&whole)
                .unwrap_err()
                .reason,
            "invalid-region"
        );
    }

    #[test]
    fn a_region_goes_around_the_object() {
        let sensor = (3840, 2160);
        let object = |middle, size| Object { middle, size };
        let around = |region, middle, size| {
            let settings = with(region, None, None).around(&object(middle, size), sensor)?;
            settings.check(&camera())
        };
        // The smallest size with room, at a multiple of 8.
        assert_eq!(
            around("Whole sensor", (1003, 1007), (120, 110)),
            Ok(Some((840, 880, 320, 240)))
        );
        assert_eq!(
            around("Whole sensor", (1000, 1000), (300, 290)),
            Ok(Some((680, 760, 640, 480)))
        );
        // A size of the user stays, unless the object does not fit.
        assert_eq!(
            around("700 x 500", (1000, 1000), (120, 110)),
            Ok(Some((648, 744, 700, 500)))
        );
        assert_eq!(
            around("320 x 240", (1000, 1000), (300, 290)),
            Ok(Some((680, 760, 640, 480)))
        );
        // It stays on the sensor.
        assert_eq!(
            around("640 x 480", (3830, 5), (40, 10)),
            Ok(Some((3200, 0, 640, 480)))
        );
        let moon = around("Whole sensor", (1900, 1000), (1800, 1800));
        assert_eq!(moon.unwrap_err().reason, "object-too-large");
    }

    #[test]
    fn a_form_keeps_the_region_and_its_middle() {
        let base = with("640 x 480", Some(1000), Some(200));
        let form = |body: &str| from_form(&base, body.as_bytes(), &camera());
        let kept = form(r#"{"region": "As before", "exposureMs": 5}"#).unwrap();
        assert_eq!((kept.region.as_str(), kept.exposure_ms), ("640 x 480", 5.0));
        assert_eq!((kept.left, kept.top), (Some(1000), Some(200)));
        assert_eq!(
            form(r#"{"region": "320 x 240"}"#).unwrap(),
            with("320 x 240", Some(1160), Some(320))
        );
        assert_eq!(
            form(r#"{"region": "As before", "width": 700, "height": 500}"#).unwrap(),
            with("700 x 500", Some(968), Some(184))
        );
        assert_eq!(
            form(r#"{"region": "Whole sensor"}"#).unwrap(),
            with("Whole sensor", None, None)
        );
        assert_eq!(
            form(r#"{"binning": 2}"#).unwrap(),
            CaptureSettings {
                binning: 2,
                ..with("640 x 480", Some(336), Some(0))
            }
        );
        assert_eq!(
            form(r#"{"region": "320 x 240", "left": 8, "top": 16}"#).unwrap(),
            with("320 x 240", Some(8), Some(16))
        );
        assert_eq!(
            form(r#"{"width": 700}"#).unwrap_err().reason,
            "invalid-input"
        );
        // A region in the middle of the sensor stays there.
        let middle = with("640 x 480", None, None);
        assert_eq!(
            from_form(&middle, br#"{"region": "320 x 240"}"#, &camera()).unwrap(),
            with("320 x 240", None, None)
        );
    }

    #[test]
    fn exposure_gain_and_binning_are_checked() {
        let camera = camera();
        let check = |change: &dyn Fn(&mut CaptureSettings)| {
            let mut settings = CaptureSettings::default();
            change(&mut settings);
            settings.check(&camera).map_err(|error| error.reason)
        };
        assert_eq!(check(&|s| s.exposure_ms = 0.032), Ok(None));
        for wrong in [0.0, -1.0, 0.03, 2100.0, f64::NAN, f64::INFINITY] {
            assert_eq!(check(&|s| s.exposure_ms = wrong), Err("invalid-exposure"));
        }
        assert_eq!(check(&|s| s.gain = Some(500)), Ok(None));
        assert_eq!(check(&|s| s.gain = Some(501)), Err("invalid-gain"));
        assert_eq!(check(&|s| s.binning = 3), Err("invalid-binning"));
        assert_eq!(check(&|s| s.offset = Some(80)), Ok(None));
        assert_eq!(check(&|s| s.offset = Some(81)), Err("invalid-input"));
        // This camera has no USB limit.
        assert_eq!(check(&|s| s.usb_limit = Some(1)), Err("invalid-input"));
    }

    #[test]
    fn limits_and_options_are_checked() {
        let request = |value| serde_json::from_value::<RecordingRequest>(value);
        let good = request(json!({ "format": "AVI", "durationSeconds": 30 })).unwrap();
        assert!(good.check().is_ok());
        assert_eq!((good.frame_limit(), good.time_limit()), (None, Some(30.0)));
        for wrong in [
            json!({ "frames": 100_000_001 }),
            json!({ "durationSeconds": 86_401 }),
            json!({ "durationSeconds": -1 }),
        ] {
            assert!(request(wrong).unwrap().check().is_err());
        }
        assert_eq!(Options::from_value(&Value::Null), Ok(Options::default()));
        for wrong in [
            json!({ "previewFps": 16 }),
            json!({ "playbackFps": 0 }),
            json!({ "reserveGb": -1 }),
            json!({ "fileName": "{x}" }),
        ] {
            assert!(Options::from_value(&wrong).is_err());
        }
    }

    #[test]
    fn a_body_changes_only_what_it_names() {
        let base = CaptureSettings {
            gain: Some(120),
            ..CaptureSettings::default()
        };
        let changed = overlay(
            &base,
            br#"{"exposureMs": 5, "gain": null, "format": "SER"}"#,
        )
        .unwrap();
        assert_eq!(
            changed,
            CaptureSettings {
                exposure_ms: 5.0,
                ..base.clone()
            }
        );
        assert_eq!(overlay(&base, b" ").unwrap(), base);
        assert_eq!(overlay(&base, b"null").unwrap(), base);
        assert_eq!(overlay(&base, b"[1]").unwrap_err().reason, "invalid-input");
        assert_eq!(
            overlay(&base, br#"{"binning": "x"}"#).unwrap_err().reason,
            "invalid-input"
        );
    }
}
