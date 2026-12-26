// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/ILuckyCaptureCamera.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/CameraContracts.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/CaptureSourceRouter.cs

//! Where the frames come from: the camera of Ferrosky or the practice scene.

use crate::error::{CaptureError, Result};
use crate::focus::practice::{Practice, PracticeStream};
use crate::frame::{Layout, PixelFormat};
use crate::settings::CaptureSettings;
use ferrosky_plugin::proto::camera::CameraStatusDto;
use ferrosky_plugin::proto::device::CameraStateDto;
use ferrosky_plugin::proto::platform::SystemMetricsDto;
use ferrosky_plugin::{Frame, FrameRequest, FrameStream, Host};
use serde::Serialize;
use std::path::PathBuf;

/// A region in binned pixels: left, top, width, height.
pub type Region = (u32, u32, u32, u32);

/// What the plugin has to know about a camera.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CameraInfo {
    /// Whether it can be used.
    pub connected: bool,
    /// Name.
    pub name: String,
    /// Version of the driver.
    pub driver: Option<String>,
    /// Name of the sensor.
    pub sensor: Option<String>,
    /// Width of the sensor.
    pub width: u32,
    /// Height of the sensor.
    pub height: u32,
    /// Significant bits.
    pub bit_depth: u8,
    /// Whether it has a colour mosaic.
    pub bayer: bool,
    /// Shortest and longest exposure in seconds.
    pub exposure: (f64, f64),
    /// Smallest and largest gain.
    pub gain: Option<(i32, i32)>,
    /// Smallest and largest offset.
    pub offset: Option<(i32, i32)>,
    /// Smallest and largest USB limit.
    pub usb_limit: Option<(i32, i32)>,
    /// Possible binnings.
    pub binnings: Vec<u8>,
    /// Whether it can read a part of the sensor.
    pub can_subframe: bool,
    /// What the camera says about itself now.
    pub status: Option<CameraStatusDto>,
}

impl CameraInfo {
    /// Pixels of a frame with these settings.
    pub fn size(&self, settings: &CaptureSettings, region: Option<Region>) -> (u32, u32) {
        let binning = u32::from(settings.binning.max(1));
        region.map_or((self.width / binning, self.height / binning), |r| {
            (r.2, r.3)
        })
    }

    /// Temperature of the sensor.
    pub fn temperature(&self) -> Option<f64> {
        self.status
            .as_ref()?
            .temperature_c
            .filter(|value| value.is_finite())
    }
}

/// What the plugin has to know about the computer.
#[derive(Clone, Debug, Default)]
pub struct Computer {
    /// All of its memory.
    pub memory: Option<u64>,
    /// The image folder of the active profile.
    pub images: Option<PathBuf>,
}

impl Computer {
    /// Ask Ferrosky. Nothing is known when it does not answer.
    pub async fn read(host: &Host) -> Self {
        let metrics: Option<SystemMetricsDto> = host.api().get("/system/metrics").await.ok();
        metrics.map_or_else(Self::default, |metrics| Self {
            memory: metrics.host_total_memory_bytes,
            images: metrics.images.map(|images| images.directory.into()),
        })
    }
}

/// A source of frames.
#[derive(Clone, Debug)]
pub enum Source {
    /// The imaging camera of Ferrosky.
    Camera(Host),
    /// The practice scene.
    Practice(Practice),
    /// A camera of the tests.
    #[cfg(test)]
    Fake(std::sync::Arc<crate::engine::tests::FakeCamera>),
}

impl Source {
    /// Whether this is the practice scene.
    pub fn is_practice(&self) -> bool {
        matches!(self, Self::Practice(_))
    }

    /// The camera as it is now.
    ///
    /// # Errors
    /// Ferrosky does not answer.
    pub async fn info(&self) -> Result<CameraInfo> {
        match self {
            Self::Camera(host) => {
                let state: CameraStateDto =
                    host.api().get("/devices/camera").await.map_err(|error| {
                        CaptureError::new(
                            "camera-error",
                            format!("The camera cannot be read: {error}"),
                        )
                    })?;
                Ok(info_from(state))
            }
            Self::Practice(practice) => Ok(practice.info()),
            #[cfg(test)]
            Self::Fake(camera) => Ok(camera.info()),
        }
    }

    /// Start the camera.
    ///
    /// # Errors
    /// Ferrosky refused.
    pub async fn open(&self, settings: &CaptureSettings, region: Option<Region>) -> Result<Stream> {
        match self {
            Self::Camera(host) => {
                let request = FrameRequest {
                    gain: settings.gain,
                    offset: settings.offset,
                    usb_limit: settings.usb_limit,
                    binning: Some(settings.binning),
                    region,
                    ..FrameRequest::new(settings.exposure())
                };
                let stream = host.open_frames(request).await;
                stream.map(Stream::Camera).map_err(|error| {
                    CaptureError::new("camera-error", format!("The camera did not start: {error}"))
                })
            }
            Self::Practice(practice) => Ok(Stream::Practice(Box::new(practice.start(settings)))),
            #[cfg(test)]
            Self::Fake(camera) => camera.open().map(Stream::Fake),
        }
    }
}

fn info_from(state: CameraStateDto) -> CameraInfo {
    let Some(caps) = state.capabilities.filter(|_| state.connected) else {
        return CameraInfo::default();
    };
    let device = state.device;
    CameraInfo {
        connected: true,
        driver: device
            .as_ref()
            .and_then(|device| device.driver_version.clone()),
        name: device.map_or("Camera".to_owned(), |device| device.display_name),
        sensor: caps.sensor_name,
        width: caps.width_px,
        height: caps.height_px,
        bit_depth: caps.bit_depth,
        bayer: !caps.sensor_type.eq_ignore_ascii_case("mono"),
        exposure: (caps.exposure_min_s, caps.exposure_max_s),
        gain: caps.gain.can_set.then_some((caps.gain.min, caps.gain.max)),
        offset: (caps.offset.can_set).then_some((caps.offset.min, caps.offset.max)),
        usb_limit: (caps.usb_limit.can_set).then_some((caps.usb_limit.min, caps.usb_limit.max)),
        binnings: caps
            .binning_modes
            .iter()
            .filter_map(|mode| u8::try_from(*mode).ok())
            .collect(),
        can_subframe: caps.can_subframe,
        status: state.status,
    }
}

/// A frame as it arrives.
#[derive(Clone, Copy, Debug)]
pub struct Shot<'a> {
    /// Its shape.
    pub layout: Layout,
    /// Start of the exposure, nanoseconds since 1970.
    pub time_ns: u64,
    /// Left and top edge on the sensor in binned pixels.
    pub origin: (u32, u32),
    /// The pixels.
    pub pixels: &'a [u16],
}

impl<'a> From<Frame<'a>> for Shot<'a> {
    fn from(frame: Frame<'a>) -> Self {
        let info = frame.info;
        Self {
            layout: Layout {
                width: info.width,
                height: info.height,
                depth: info.bit_depth,
                format: PixelFormat::from_sensor(info.sensor_type, info.bayer_offset),
            },
            time_ns: info.timestamp_ns,
            origin: (info.roi_x, info.roi_y),
            pixels: frame.pixels,
        }
    }
}

/// Running camera. Dropping it gives the camera back; that needs a tokio runtime.
#[derive(Debug)]
pub enum Stream {
    /// Frames from Ferrosky.
    Camera(FrameStream),
    /// The practice scene.
    Practice(Box<PracticeStream>),
    /// A camera of the tests.
    #[cfg(test)]
    Fake(crate::engine::tests::FakeStream),
}

impl Stream {
    /// The next frame, or `None` when the stream ended. Can be cancelled.
    pub async fn next(&mut self) -> Option<Shot<'_>> {
        match self {
            Self::Camera(stream) => stream.next().await.map(Shot::from),
            Self::Practice(stream) => Some(stream.next().await),
            #[cfg(test)]
            Self::Fake(stream) => stream.next().await,
        }
    }

    /// Frames that were lost before they arrived here: because the plugin was too slow, and in
    /// Ferrosky itself.
    pub fn dropped(&self) -> (u64, u64) {
        match self {
            Self::Camera(stream) => (stream.missed(), stream.lost()),
            Self::Practice(_) => (0, 0),
            #[cfg(test)]
            Self::Fake(_) => (0, 0),
        }
    }

    /// Give the camera back and wait until others can use it.
    pub async fn close(self) {
        if let Self::Camera(stream) = self
            && let Err(error) = stream.close().await
        {
            eprintln!("the camera was not given back in order: {error}");
        }
    }

    /// Why the stream ended.
    pub fn error(&self) -> Option<String> {
        match self {
            Self::Camera(stream) => stream.error(),
            Self::Practice(_) => None,
            #[cfg(test)]
            Self::Fake(stream) => stream.error(),
        }
    }
}
