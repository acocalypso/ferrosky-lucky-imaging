// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/SimulatedLuckyCaptureCamera.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/SimulationImage.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/FocusActuator.cs

//! The practice scene: a drawn Moon, Sun or planet whose sharpness follows a focuser that exists only
//! in memory. It is no model of real optics.

use crate::error::{CaptureError, Result};
use crate::focus::metric::Target;
use crate::frame::{Layout, PixelFormat};
use crate::settings::CaptureSettings;
use crate::source::{CameraInfo, Shot};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// Position at which the practice focuser starts.
pub const START: i64 = 25_000;
/// Last position of the practice focuser.
pub const TRAVEL: i64 = 50_000;
/// Exposure at which the scene has its natural brightness.
const EXPOSURE_S: f64 = 0.01;
/// Pictures of the scene that are kept, one for each blur.
const CACHED: usize = 8;

/// A fault of the practice focuser.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fault {
    /// It works.
    #[default]
    None,
    /// It is not there.
    Disconnect,
    /// It never arrives.
    Stall,
    /// It stops beside the target.
    Readback,
}

/// The practice scene.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PracticeSettings {
    /// What is drawn.
    pub target: Target,
    /// Width and height in pixels.
    pub size: u32,
    /// Bits per value: 8 or 16.
    pub bit_depth: u8,
    /// Frames per second.
    pub fps: f64,
    /// Position with the sharpest picture.
    pub best_position: i64,
    /// Blur in pixels for each step away from it.
    pub defocus_scale: f64,
    /// Blur of the air that changes from frame to frame.
    pub seeing: f64,
    /// Noise of the camera.
    pub noise: f64,
    /// Size of the target as a share of the picture.
    pub target_scale: f64,
    /// Start of the random numbers.
    pub seed: u64,
    /// Fault of the focuser.
    pub fault: Fault,
}

impl Default for PracticeSettings {
    fn default() -> Self {
        Self {
            target: Target::Moon,
            size: 512,
            bit_depth: 16,
            fps: 20.0,
            best_position: 25_060,
            defocus_scale: 0.025,
            seeing: 0.2,
            noise: 0.002,
            target_scale: 0.65,
            seed: 42,
            fault: Fault::None,
        }
    }
}

impl PracticeSettings {
    /// Check the ranges.
    ///
    /// # Errors
    /// A value is out of range.
    pub fn check(&self) -> Result<()> {
        let fits = (64..=1024).contains(&self.size)
            && matches!(self.bit_depth, 8 | 16)
            && (1.0..=60.0).contains(&self.fps)
            && (0..=TRAVEL).contains(&self.best_position)
            && (0.0..=0.2).contains(&self.defocus_scale)
            && (0.0..=5.0).contains(&self.seeing)
            && (0.0..=0.1).contains(&self.noise)
            && (0.2..=0.9).contains(&self.target_scale);
        if fits {
            Ok(())
        } else {
            Err(CaptureError::new(
                "invalid-input",
                "A value of the practice scene is out of range.",
            ))
        }
    }
}

/// The practice focuser.
#[derive(Debug)]
pub struct Motor {
    position: AtomicI64,
    moving: AtomicBool,
}

impl Motor {
    /// Where it is.
    pub fn position(&self) -> i64 {
        self.position.load(Relaxed)
    }

    /// Whether it moves.
    pub fn moving(&self) -> bool {
        self.moving.load(Relaxed)
    }

    /// Move to `target`. Dropping the future stops the motor.
    ///
    /// # Errors
    /// The target is out of reach, or the fault that was asked for.
    pub async fn move_to(&self, target: i64, fault: Fault) -> Result<()> {
        if fault == Fault::Disconnect {
            return Err(CaptureError::new(
                "focuser-disconnected",
                "The practice focuser is not connected.",
            ));
        }
        if !(0..=TRAVEL).contains(&target) {
            return Err(CaptureError::new(
                "focuser-limit",
                "The practice focuser goes from 0 to 50000.",
            ));
        }
        if self.moving.swap(true, Relaxed) {
            return Err(CaptureError::new(
                "focuser-busy",
                "The practice focuser is already moving.",
            ));
        }
        // Also reset when the future is dropped.
        let _moving = Moving(&self.moving);
        if fault == Fault::Stall {
            std::future::pending::<()>().await;
        }
        while self.position() != target {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let position = self.position();
            self.position
                .store(position + (target - position).clamp(-100, 100), Relaxed);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        if fault == Fault::Readback {
            return Err(CaptureError::new(
                "focuser-position",
                "The practice focuser did not reach its target.",
            ));
        }
        Ok(())
    }
}

struct Moving<'a>(&'a AtomicBool);

impl Drop for Moving<'_> {
    fn drop(&mut self) {
        self.0.store(false, Relaxed);
    }
}

/// The scene and its focuser. Cloning shares both.
#[derive(Clone, Debug)]
pub struct Practice {
    settings: Arc<Mutex<PracticeSettings>>,
    /// The focuser.
    pub motor: Arc<Motor>,
}

impl Default for Practice {
    fn default() -> Self {
        Self {
            settings: Arc::default(),
            motor: Arc::new(Motor {
                position: AtomicI64::new(START),
                moving: AtomicBool::new(false),
            }),
        }
    }
}

impl Practice {
    fn lock(&self) -> MutexGuard<'_, PracticeSettings> {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The scene of now.
    pub fn settings(&self) -> PracticeSettings {
        self.lock().clone()
    }

    /// Change the scene of the next start.
    ///
    /// # Errors
    /// A value is out of range.
    pub fn configure(&self, settings: PracticeSettings) -> Result<()> {
        settings.check()?;
        *self.lock() = settings;
        Ok(())
    }

    /// The scene as a camera.
    pub fn info(&self) -> CameraInfo {
        let settings = self.settings();
        CameraInfo {
            connected: true,
            name: "Practice scene".to_owned(),
            width: settings.size,
            height: settings.size,
            bit_depth: settings.bit_depth,
            exposure: (0.000_001, 0.5),
            binnings: vec![1],
            ..CameraInfo::default()
        }
    }

    /// Start the scene. Only the exposure of `capture` counts.
    pub fn start(&self, capture: &CaptureSettings) -> PracticeStream {
        let settings = self.settings();
        PracticeStream {
            scene: scene(&settings),
            blurred: HashMap::new(),
            pixels: Vec::new(),
            brightness: capture.exposure().as_secs_f64() / EXPOSURE_S,
            motor: self.motor.clone(),
            sequence: 0,
            next: Instant::now(),
            time_ns: 0,
            settings,
        }
    }
}

/// Frames of the practice scene.
#[derive(Debug)]
pub struct PracticeStream {
    settings: PracticeSettings,
    scene: Vec<f64>,
    blurred: HashMap<u32, Vec<f64>>,
    pixels: Vec<u16>,
    brightness: f64,
    motor: Arc<Motor>,
    sequence: u64,
    next: Instant,
    time_ns: u64,
}

impl PracticeStream {
    /// The next frame. Can be cancelled.
    pub async fn next(&mut self) -> Shot<'_> {
        tokio::time::sleep_until(self.next).await;
        self.next = Instant::now() + Duration::from_secs_f64(1.0 / self.settings.fps);
        self.sequence += 1;
        self.time_ns = crate::engine::now_ns();
        self.draw();
        Shot {
            layout: Layout {
                width: self.settings.size,
                height: self.settings.size,
                depth: self.settings.bit_depth,
                format: PixelFormat::Mono,
            },
            time_ns: self.time_ns,
            origin: (0, 0),
            pixels: &self.pixels,
        }
    }

    fn draw(&mut self) {
        let settings = &self.settings;
        let mut random = Random(settings.seed.wrapping_mul(397) ^ self.sequence);
        let defocus = (self.motor.position() - settings.best_position).unsigned_abs() as f64;
        let sigma = 0.45 + defocus * settings.defocus_scale + settings.seeing * random.next();
        // Tenths of a pixel are fine enough, and the same few pictures come again and again.
        let key = (sigma * 10.0).round().clamp(0.0, 90.0) as u32;
        if self.blurred.len() >= CACHED && !self.blurred.contains_key(&key) {
            self.blurred.clear();
        }
        let blurred = self
            .blurred
            .entry(key)
            .or_insert_with(|| blur(&self.scene, settings.size as usize, f64::from(key) / 10.0));
        let maximum = f64::from(u16::MAX >> (16 - settings.bit_depth));
        self.pixels.clear();
        self.pixels.extend(blurred.iter().map(|value| {
            let signal = value * self.brightness;
            let noise = (random.next() + random.next() + random.next() - 1.5)
                * settings.noise
                * (0.2 + signal.sqrt());
            ((signal + noise) * maximum).round().clamp(0.0, maximum) as u16
        }));
    }
}

/// Small random numbers (`SplitMix64`); the scene must only look the same for the same seed.
struct Random(u64);

impl Random {
    /// From 0 to 1.
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1_u64 << 53) as f64
    }
}

/// Draw the target without blur.
fn scene(settings: &PracticeSettings) -> Vec<f64> {
    let mut random = Random(settings.seed);
    let craters: Vec<[f64; 3]> = (0..55)
        .map(|_| {
            [
                random.next() * 1.7 - 0.85,
                random.next() * 1.7 - 0.85,
                0.025 + random.next() * 0.12,
            ]
        })
        .collect();
    let size = f64::from(settings.size);
    let shrink = if settings.target == Target::Saturn {
        0.45
    } else {
        1.0
    };
    let radius = size * settings.target_scale * 0.5 * shrink;
    let mut image = Vec::with_capacity((settings.size * settings.size) as usize);
    for y in 0..settings.size {
        for x in 0..settings.size {
            let (nx, ny) = (
                (f64::from(x) - size * 0.5) / radius,
                (f64::from(y) - size * 0.5) / radius,
            );
            image.push(brightness(settings.target, nx, ny, &craters).clamp(0.0, 0.94));
        }
    }
    image
}

/// Brightness at a point; the disk of the target has the radius 1.
fn brightness(target: Target, nx: f64, ny: f64, craters: &[[f64; 3]]) -> f64 {
    let hill = |x: f64, power: i32| (-x.powi(power)).exp();
    let r2 = nx * nx + ny * ny;
    if target == Target::Saturn {
        let ring = (nx * nx / 2.2 + ny * ny / 0.18).sqrt();
        if ring > 1.0 && ring < 1.55 && (ny > 0.0 || r2 > 1.0) {
            return 0.3 + 0.08 * (ring * 100.0).cos();
        }
    }
    if r2 >= 1.0 {
        return 0.001;
    }
    let limb = (1.0 - r2).sqrt();
    let texture = (nx * 170.0 + (ny * 31.0).sin()).sin() * (ny * 137.0 + (nx * 27.0).cos()).sin();
    match target {
        Target::Moon => {
            let ground = 0.38 + 0.06 * texture + 0.04 * (nx * 35.0).sin() * (ny * 29.0).cos();
            let light = 0.25 + 0.75 * ((nx + 0.3) * 5.0).clamp(0.0, 1.0);
            let relief: f64 = craters
                .iter()
                .map(|[x, y, r]| {
                    let distance = (nx - x).hypot(ny - y);
                    0.25 * hill((distance - r) / 0.009, 2) - 0.12 * hill(distance / (r * 0.7), 4)
                })
                .sum();
            ground * light + relief
        }
        Target::SolarWhite | Target::SolarHa => {
            let surface = (0.48 + 0.13 * texture + 0.04 * (nx * 71.0 + ny * 83.0).cos())
                * (0.55 + 0.45 * limb);
            if target == Target::SolarHa {
                return surface - 0.22 * hill((ny - 0.25 * (nx * 10.0).sin()) / 0.025, 2);
            }
            let spot = (nx + 0.25).hypot(ny - 0.15);
            let rays = ((ny - 0.15).atan2(nx + 0.25) * 35.0).sin();
            surface - 0.35 * hill(spot / 0.15, 4) + 0.06 * rays * hill((spot - 0.17) / 0.035, 2)
        }
        Target::Planet | Target::Saturn => {
            let bands =
                0.43 + 0.11 * (ny * 34.0 + 0.25 * (nx * 30.0).sin()).sin() + 0.035 * texture;
            let red_spot = 0.15 * (-((nx - 0.3) / 0.2).powi(2) - ((ny - 0.2) / 0.09).powi(2)).exp();
            bands * (0.45 + 0.55 * limb) - red_spot
        }
    }
}

/// Blur a square picture.
fn blur(source: &[f64], size: usize, sigma: f64) -> Vec<f64> {
    if sigma < 0.15 {
        return source.to_vec();
    }
    let radius = (sigma * 2.5).ceil().clamp(1.0, 24.0) as usize;
    let weight = |k: usize| {
        let distance = k as f64 - radius as f64;
        (-distance * distance / (2.0 * sigma * sigma)).exp() / (sigma * (2.0 * PI).sqrt())
    };
    let weights: Vec<f64> = (0..=radius * 2).map(weight).collect();
    let total: f64 = weights.iter().sum();
    let edge = |i: usize, k: usize| (i + k).saturating_sub(radius).min(size - 1);
    let sum = |value: &dyn Fn(usize) -> f64| {
        weights
            .iter()
            .enumerate()
            .map(|(k, w)| w * value(k))
            .sum::<f64>()
            / total
    };
    let each = |value: &dyn Fn(usize, usize) -> f64| -> Vec<f64> {
        (0..size * size)
            .map(|i| value(i % size, i / size))
            .collect()
    };
    let rows = each(&|x, y| sum(&|k| source[y * size + edge(x, k)]));
    each(&|x, y| sum(&|k| rows[edge(y, k) * size + x]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::focus::metric::{measure, tests::request};
    use crate::frame::Pool;

    fn practice(change: impl FnOnce(&mut PracticeSettings)) -> Practice {
        let practice = Practice::default();
        let mut settings = PracticeSettings {
            size: 192,
            seeing: 0.0,
            noise: 0.0,
            fps: 60.0,
            best_position: START,
            ..PracticeSettings::default()
        };
        change(&mut settings);
        practice.configure(settings).unwrap();
        practice
    }

    fn exposure(ms: f64) -> CaptureSettings {
        CaptureSettings {
            exposure_ms: ms,
            ..CaptureSettings::default()
        }
    }

    async fn score(stream: &mut PracticeStream, target: Target) -> f64 {
        let shot = stream.next().await;
        let packet = Pool::new(1).pack(shot.layout, (1, shot.time_ns), shot.origin, shot.pixels);
        let metric = measure(&packet.unwrap().unwrap(), &request(target), 0);
        assert!(metric.valid, "{target:?}: {metric:?}");
        metric.score
    }

    #[tokio::test]
    async fn every_target_is_sharpest_in_focus() {
        for target in [
            Target::Moon,
            Target::Planet,
            Target::Saturn,
            Target::SolarWhite,
            Target::SolarHa,
        ] {
            let practice = practice(|settings| settings.target = target);
            let mut stream = practice.start(&exposure(10.0));
            let sharp = score(&mut stream, target).await;
            practice
                .motor
                .move_to(START + 200, Fault::None)
                .await
                .unwrap();
            let soft = score(&mut stream, target).await;
            assert!(sharp > soft * 1.2, "{target:?}: {sharp} and {soft}");
        }
    }

    #[tokio::test]
    async fn seeing_noise_and_exposure_do_not_hide_the_focus() {
        for seed in [11, 42, 91] {
            let practice = practice(|settings| {
                (settings.size, settings.seed) = (128, seed);
                (settings.seeing, settings.noise) = (0.4, 0.001);
            });
            let median = async |ms| {
                let mut stream = practice.start(&exposure(ms));
                let mut scores = Vec::new();
                for _ in 0..9 {
                    scores.push(score(&mut stream, Target::Moon).await);
                }
                scores.sort_by(f64::total_cmp);
                scores[4]
            };
            let (sharp, darker) = (median(10.0).await, median(5.0).await);
            practice
                .motor
                .move_to(START + 200, Fault::None)
                .await
                .unwrap();
            let soft = median(10.0).await;
            assert!(
                (0.8..1.2).contains(&(darker / sharp)),
                "{seed}: {darker} and {sharp}"
            );
            assert!(sharp > soft * 1.2, "{seed}: {sharp} and {soft}");
        }
    }

    #[tokio::test]
    async fn the_faults_of_the_focuser_can_be_practised() {
        let motor = Practice::default().motor;
        let reason = async |fault| motor.move_to(START + 10, fault).await.unwrap_err().reason;
        assert_eq!(reason(Fault::Disconnect).await, "focuser-disconnected");
        assert_eq!(reason(Fault::Readback).await, "focuser-position");
        motor.move_to(START, Fault::None).await.unwrap();
        let stalled = motor.move_to(START + 10, Fault::Stall);
        assert!(
            tokio::time::timeout(Duration::from_millis(80), stalled)
                .await
                .is_err()
        );
        assert_eq!((motor.position(), motor.moving()), (START, false));
        assert_eq!(
            motor
                .move_to(TRAVEL + 1, Fault::None)
                .await
                .unwrap_err()
                .reason,
            "focuser-limit"
        );
    }
}
