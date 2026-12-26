// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/FocusWorkspace.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/FocusContracts.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/FocusApi.cs

//! Helps to focus: measures the sharpness of the preview and finds the best position of the focuser.

pub mod focuser;
pub mod metric;
pub mod practice;

use crate::engine::{Engine, State, Tap, now_ns};
use crate::error::{CaptureError, Result};
use crate::frame::Packet;
use crate::source::Region;
use focuser::{Focuser, cancelled, disconnected};
use metric::{Method, Metric, Request, Target, measure};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Measurements that are kept.
const HISTORY: usize = 512;
/// Longest time for one job.
const JOB_LIMIT: Duration = Duration::from_mins(15);

/// How the focus is measured and searched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FocusSettings {
    /// Whether the sharpness of the preview is measured.
    pub enabled: bool,
    /// What is in the picture.
    pub target: Target,
    /// How to measure.
    pub method: Method,
    /// Part of the sensor in binned pixels: left, top, width, height. Without it the whole frame.
    pub region: Option<Region>,
    /// Frames per second that are measured.
    pub sample_fps: u32,
    /// Larger frames are made smaller first.
    pub max_pixels: u32,
    /// Good frames for each position.
    pub frames_per_point: usize,
    /// Positions of a search; an odd number.
    pub points: i64,
    /// Steps between two positions.
    pub step: i64,
    /// The focuser never moves further from its start than this.
    pub max_displacement: i64,
    /// Pause after a move, for vibrations and frames that are still on their way.
    pub settle_ms: u32,
    /// Longest time for one position.
    pub point_timeout_seconds: u32,
    /// Share of the sharpest frames that decides; the air blurs the others.
    pub best_fraction: f64,
    /// Largest spread of the scores at one position.
    pub maximum_spread: f64,
    /// How far the peak must stand out.
    pub minimum_prominence: f64,
}

impl Default for FocusSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            target: Target::Moon,
            method: Method::Auto,
            region: None,
            sample_fps: 20,
            max_pixels: 65_536,
            frames_per_point: 50,
            points: 7,
            step: 25,
            max_displacement: 150,
            settle_ms: 750,
            point_timeout_seconds: 30,
            best_fraction: 0.25,
            maximum_spread: 0.5,
            minimum_prominence: 0.03,
        }
    }
}

impl FocusSettings {
    /// Check the ranges.
    ///
    /// # Errors
    /// A value is out of range.
    pub fn check(&self) -> Result<()> {
        let fits = (1..=30).contains(&self.sample_fps)
            && (1024..=262_144).contains(&self.max_pixels)
            && (5..=500).contains(&self.frames_per_point)
            && matches!(self.points, 5 | 7 | 9)
            && (1..=1000).contains(&self.step)
            && (2..=5000).contains(&self.max_displacement)
            && (100..=10_000).contains(&self.settle_ms)
            && (2..=120).contains(&self.point_timeout_seconds)
            && (0.1..=1.0).contains(&self.best_fraction)
            && (0.01..=2.0).contains(&self.maximum_spread)
            && (0.001..=0.5).contains(&self.minimum_prominence)
            && self
                .region
                .is_none_or(|region| region.2 >= 16 && region.3 >= 16);
        if !fits {
            return Err(CaptureError::new(
                "invalid-input",
                "A value of the focus settings is out of range.",
            ));
        }
        if self.points / 2 * self.step > self.max_displacement {
            return Err(CaptureError::new(
                "focuser-limit",
                format!(
                    "{} positions with {} steps between them reach further than the allowed {} steps.",
                    self.points, self.step, self.max_displacement
                ),
            ));
        }
        Ok(())
    }

    fn request(&self) -> Request {
        Request {
            target: self.target,
            method: self.method,
            region: self.region,
            max_pixels: self.max_pixels,
        }
    }
}

/// What the user confirmed before something real moves.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Consent {
    /// The focuser may move.
    pub acknowledge_motion: bool,
    /// A proper solar filter is mounted.
    pub solar_filter: bool,
}

/// Sharpness at one position.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Point {
    /// Position of the focuser.
    pub position: i64,
    /// Median of the sharpest frames.
    pub score: f64,
    /// Spread of the scores.
    pub spread: f64,
    /// Frames that could not be measured.
    pub rejected: usize,
    /// Mean brightness.
    pub mean: f64,
}

/// What a job does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    /// There was no job yet.
    #[default]
    Idle,
    /// The focuser moves.
    Moving,
    /// Frames are measured.
    Sampling,
    /// The result is checked with new frames.
    Validating,
    /// Back to the start after a failure.
    Returning,
    /// Done.
    Complete,
    /// Stopped by the user.
    Cancelled,
    /// Failed.
    Error,
}

/// A move or a search.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    /// Number since the start of the plugin.
    pub id: u64,
    /// What it does.
    pub phase: Phase,
    /// The same for people.
    pub text: String,
    /// Stable reason of a failure.
    pub reason: Option<&'static str>,
    /// Position at the start.
    pub start: i64,
    /// The best position that was found.
    pub best: Option<i64>,
    /// The positions that were measured.
    pub points: Vec<Point>,
    /// Whether the focuser went back to the start after a failure.
    pub returned: Option<bool>,
}

struct Inner {
    settings: FocusSettings,
    history: VecDeque<Metric>,
    /// Changes with the settings; measurements with older ones are thrown away.
    generation: u64,
    job: Job,
    cancel: CancellationToken,
}

struct Shared {
    inner: Mutex<Inner>,
    fps: Arc<AtomicU32>,
    /// Where the focuser is, for the measurements.
    position: AtomicI64,
    busy: AtomicBool,
    changes: watch::Sender<u64>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn changed(&self) {
        self.changes.send_modify(|revision| *revision += 1);
    }

    /// The analysis thread. It ends with the engine.
    fn analyse(&self, frames: &Receiver<Packet>) {
        for frame in frames {
            let (request, generation) = {
                let inner = self.lock();
                (inner.settings.request(), inner.generation)
            };
            let metric = measure(&frame, &request, self.position.load(Relaxed));
            let mut inner = self.lock();
            if inner.generation != generation {
                continue;
            }
            // Numbers start again with every session.
            if inner
                .history
                .back()
                .is_some_and(|last| last.sequence >= metric.sequence)
            {
                inner.history.clear();
            }
            if inner.history.len() == HISTORY {
                inner.history.pop_front();
            }
            inner.history.push_back(metric);
            drop(inner);
            self.changed();
        }
    }
}

/// The focus workspace. Cloning is cheap.
#[derive(Clone)]
pub struct Focus(Arc<Shared>);

/// Lets the engine and the next job go on when a job ends, however it ends.
struct Busy(Arc<Shared>, Engine);

impl Drop for Busy {
    fn drop(&mut self) {
        self.1.hold(false);
        self.0.busy.store(false, Relaxed);
        self.0.changed();
    }
}

impl Focus {
    /// The workspace and what the engine needs for it.
    ///
    /// # Errors
    /// No thread could be started.
    pub fn new(settings: FocusSettings) -> std::io::Result<(Self, Tap)> {
        let (tap, frames) = sync_channel(1);
        let fps = Arc::new(AtomicU32::new(0));
        let focus = Self(Arc::new(Shared {
            inner: Mutex::new(Inner {
                settings: FocusSettings::default(),
                history: VecDeque::with_capacity(HISTORY),
                generation: 0,
                job: Job::default(),
                cancel: CancellationToken::new(),
            }),
            fps: fps.clone(),
            position: AtomicI64::new(0),
            busy: AtomicBool::new(false),
            changes: watch::Sender::new(0),
        }));
        // Broken settings on the disk are no reason not to start.
        let _ = focus.configure(settings);
        let shared = focus.0.clone();
        std::thread::Builder::new()
            .name("focus".to_owned())
            .spawn(move || shared.analyse(&frames))?;
        Ok((focus, Tap { frames: tap, fps }))
    }

    /// Follow changes.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.0.changes.subscribe()
    }

    /// The settings.
    pub fn settings(&self) -> FocusSettings {
        self.0.lock().settings.clone()
    }

    /// The last job.
    pub fn job(&self) -> Job {
        self.0.lock().job.clone()
    }

    /// Whether a job runs.
    pub fn busy(&self) -> bool {
        self.0.busy.load(Relaxed)
    }

    /// The measurements, oldest first.
    pub fn metrics(&self) -> Vec<Metric> {
        self.0.lock().history.iter().cloned().collect()
    }

    /// Refuse when a job runs.
    ///
    /// # Errors
    /// A job runs.
    pub fn ensure_idle(&self) -> Result<()> {
        if self.busy() {
            return Err(CaptureError::new(
                "focus-busy",
                "The focuser is at work. Wait or stop it first.",
            ));
        }
        Ok(())
    }

    /// Change the settings. The measurements start again.
    ///
    /// # Errors
    /// A job runs or a value is out of range.
    pub fn configure(&self, settings: FocusSettings) -> Result<()> {
        self.ensure_idle()?;
        settings.check()?;
        self.0.fps.store(
            if settings.enabled {
                settings.sample_fps
            } else {
                0
            },
            Relaxed,
        );
        let mut inner = self.0.lock();
        inner.settings = settings;
        inner.history.clear();
        inner.generation += 1;
        drop(inner);
        self.0.changed();
        Ok(())
    }

    /// Note where the focuser is while nothing moves it.
    pub fn note_position(&self, position: i64) {
        if !self.busy() {
            self.0.position.store(position, Relaxed);
        }
    }

    /// Stop the job. The focuser stops too.
    pub fn stop(&self) {
        self.0.lock().cancel.cancel();
    }

    /// Wait until no job runs.
    pub async fn finished(&self) {
        let mut changes = self.changes();
        while self.busy() && changes.changed().await.is_ok() {}
    }

    /// Move the focuser by `value` steps, or to `value`.
    ///
    /// # Errors
    /// The move is not allowed now.
    pub async fn start_move(
        &self,
        engine: &Engine,
        focuser: Focuser,
        value: i64,
        relative: bool,
        consent: Consent,
    ) -> Result<()> {
        let work = self.begin(engine, focuser, consent).await?;
        let target = if relative {
            work.start.saturating_add(value)
        } else {
            value
        };
        work.check(target).await?;
        tokio::spawn(async move {
            work.phase(Phase::Moving, format!("Moving to {target}"));
            let moved = work.focuser.move_to(target, &work.cancel).await;
            work.end(
                moved.map(|()| (None, format!("The focuser is at {target}"))),
                None,
            )
            .await;
        });
        Ok(())
    }

    /// Search the best focus around the position of now. The preview must run.
    ///
    /// # Errors
    /// The search is not possible now.
    pub async fn start_search(
        &self,
        engine: &Engine,
        focuser: Focuser,
        consent: Consent,
    ) -> Result<()> {
        if engine.state() != State::Previewing || !self.settings().enabled {
            return Err(no_frames(
                "Start the preview first: the focus is measured in its pictures.",
            ));
        }
        let work = self.begin(engine, focuser, consent).await?;
        let span = work.settings.points / 2 * work.settings.step;
        work.check(work.start - span).await?;
        work.check(work.start + span).await?;
        tokio::spawn(async move {
            let found = tokio::time::timeout(JOB_LIMIT, work.search()).await;
            let found =
                found.unwrap_or_else(|_| Err(no_frames("The search took longer than 15 minutes.")));
            let returned = match &found {
                Err(error) if error.reason != "cancelled" => Some(work.go_back().await),
                _ => None,
            };
            let found = found.map(|best| (Some(best), format!("The best focus is at {best}")));
            work.end(found, returned).await;
        });
        Ok(())
    }

    async fn begin(&self, engine: &Engine, focuser: Focuser, consent: Consent) -> Result<Work> {
        if self.0.busy.swap(true, Relaxed) {
            return Err(CaptureError::new(
                "focus-busy",
                "The focuser is already at work.",
            ));
        }
        let busy = Busy(self.0.clone(), engine.clone());
        engine.hold(true);
        let settings = self.settings();
        let device = focuser.read().await?;
        if !device.connected {
            return Err(disconnected());
        }
        if device.real {
            if !consent.acknowledge_motion {
                return Err(CaptureError::new(
                    "motion-not-confirmed",
                    "Confirm that the focuser may move.",
                ));
            }
            if settings.target.is_sun() && !consent.solar_filter {
                return Err(CaptureError::new(
                    "solar-filter-not-confirmed",
                    "Confirm that a proper solar filter is mounted. The plugin cannot check that.",
                ));
            }
        }
        self.0.position.store(device.position, Relaxed);
        let cancel = CancellationToken::new();
        let mut inner = self.0.lock();
        inner.cancel = cancel.clone();
        inner.job = Job {
            id: inner.job.id + 1,
            start: device.position,
            ..Job::default()
        };
        drop(inner);
        Ok(Work {
            engine: engine.clone(),
            focuser,
            settings,
            start: device.position,
            maximum: device.maximum,
            cancel,
            busy,
        })
    }
}

fn no_frames(text: impl Into<String>) -> CaptureError {
    CaptureError::new("no-focus-frames", text)
}

fn unsure(text: &str) -> CaptureError {
    CaptureError::new("low-focus-confidence", text)
}

/// A running job.
struct Work {
    engine: Engine,
    focuser: Focuser,
    settings: FocusSettings,
    start: i64,
    maximum: Option<i64>,
    cancel: CancellationToken,
    busy: Busy,
}

impl Work {
    fn shared(&self) -> &Shared {
        &self.busy.0
    }

    fn phase(&self, phase: Phase, text: String) {
        let mut inner = self.shared().lock();
        (inner.job.phase, inner.job.text) = (phase, text);
        drop(inner);
        self.shared().changed();
    }

    /// Refuse a move that is too far or comes at the wrong time.
    async fn check(&self, target: i64) -> Result<()> {
        if matches!(
            self.engine.state(),
            State::Starting | State::Recording | State::Finishing
        ) {
            return Err(CaptureError::new(
                "recording-busy",
                "The focuser must not move during a recording.",
            ));
        }
        if self.focuser.sequence_runs().await {
            return Err(CaptureError::new(
                "sequence-busy",
                "A sequence is running and may move the focuser itself.",
            ));
        }
        let far = target.abs_diff(self.start) > self.settings.max_displacement.unsigned_abs();
        if far || target < 0 || self.maximum.is_some_and(|maximum| target > maximum) {
            return Err(CaptureError::new(
                "focuser-limit",
                format!(
                    "Position {target} is out of reach. The focuser may move {} steps from {}.",
                    self.settings.max_displacement, self.start
                ),
            ));
        }
        if self.focuser.read().await?.moving {
            return Err(CaptureError::new(
                "focuser-busy",
                "The focuser is already moving.",
            ));
        }
        Ok(())
    }

    async fn go(&self, target: i64) -> Result<()> {
        self.check(target).await?;
        self.phase(Phase::Moving, format!("Moving to {target}"));
        self.focuser.move_to(target, &self.cancel).await?;
        self.shared().position.store(target, Relaxed);
        Ok(())
    }

    async fn go_back(&self) -> bool {
        self.phase(Phase::Returning, format!("Moving back to {}", self.start));
        let back = tokio::time::timeout(Duration::from_secs(30), async {
            self.check(self.start).await?;
            self.focuser.move_to(self.start, &self.cancel).await
        });
        matches!(back.await, Ok(Ok(())))
    }

    async fn end(self, result: Result<(Option<i64>, String)>, returned: Option<bool>) {
        if let Ok(device) = self.focuser.read().await {
            self.shared().position.store(device.position, Relaxed);
        }
        let mut inner = self.shared().lock();
        let job = &mut inner.job;
        job.returned = returned;
        match result {
            Ok((best, text)) => (job.phase, job.best, job.text) = (Phase::Complete, best, text),
            Err(error) => {
                job.phase = if error.reason == "cancelled" {
                    Phase::Cancelled
                } else {
                    Phase::Error
                };
                job.reason = Some(error.reason);
                job.text = match returned {
                    Some(true) => {
                        format!("{} The focuser is back at {}.", error.message, self.start)
                    }
                    Some(false) => format!(
                        "{} The focuser did not go back to {}.",
                        error.message, self.start
                    ),
                    None => error.message,
                };
            }
        }
    }

    /// Measure at `position` with frames that were exposed after now.
    async fn collect(&self, position: i64, phase: Phase, text: String) -> Result<Point> {
        self.phase(phase, text);
        let settings = &self.settings;
        let after = now_ns() + u64::from(settings.settle_ms) * 1_000_000;
        let mut changes = self.shared().changes.subscribe();
        let limit = tokio::time::sleep(Duration::from_secs(settings.point_timeout_seconds.into()));
        tokio::pin!(limit);
        let (mut accepted, mut rejected, mut last) = (Vec::<Metric>::new(), 0, 0);
        while accepted.len() < settings.frames_per_point {
            if self.engine.state() != State::Previewing {
                return Err(no_frames("The preview ended during the search."));
            }
            {
                let inner = self.shared().lock();
                let fresh = inner
                    .history
                    .iter()
                    .filter(|m| m.time_ns > after && m.time_ns > last && m.position == position);
                for metric in fresh.take(settings.frames_per_point - accepted.len()) {
                    if metric.valid {
                        accepted.push(metric.clone());
                    } else {
                        rejected += 1;
                    }
                }
                last = inner.history.back().map_or(last, |metric| metric.time_ns);
            }
            if accepted.len() >= settings.frames_per_point {
                break;
            }
            tokio::select! {
                () = self.cancel.cancelled() => return Err(cancelled()),
                () = &mut limit => return Err(no_frames(format!(
                    "Only {} of {} frames could be measured, {rejected} were not good enough.",
                    accepted.len(), settings.frames_per_point
                ))),
                _ = changes.changed() => {}
                // Without frames there are no changes, but the preview may have ended.
                () = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
        let device = self.focuser.read().await?;
        if !device.connected {
            return Err(disconnected());
        }
        if device.position != position || device.moving {
            return Err(CaptureError::new(
                "focuser-position",
                "Something else moved the focuser during the search.",
            ));
        }
        point(position, &accepted, rejected, settings)
    }

    async fn search(&self) -> Result<i64> {
        let settings = &self.settings;
        let baseline = self
            .collect(
                self.start,
                Phase::Sampling,
                "Measuring the start".to_owned(),
            )
            .await?;
        let mut points = Vec::new();
        let half = settings.points / 2;
        for i in -half..=half {
            let position = self.start + i * settings.step;
            self.go(position).await?;
            let text = format!(
                "Measuring at {position}, {} of {}",
                points.len() + 1,
                settings.points
            );
            let point = self.collect(position, Phase::Sampling, text).await?;
            if !(baseline.mean * 0.7..=baseline.mean * 1.3).contains(&point.mean) {
                return Err(unsure(
                    "The brightness of the target changed during the search. Are there clouds?",
                ));
            }
            points.push(point);
            self.shared().lock().job.points.clone_from(&points);
        }
        let best = fit_peak(&points, settings.minimum_prominence)?;
        let beside = (settings.step / 4).max(1);
        let mut checks = Vec::new();
        for position in [best - beside, best + beside, best] {
            self.go(position).await?;
            let text = format!("Checking the result at {position}");
            checks.push(self.collect(position, Phase::Validating, text).await?.score);
        }
        let top = points.iter().map(|point| point.score).fold(0.0, f64::max);
        if checks[2] < checks[0].max(checks[1]) * 0.95
            || checks[2] < baseline.score * 0.97
            || checks[2] < top * 0.8
        {
            return Err(unsure(
                "New pictures at the best position were not sharper.",
            ));
        }
        Ok(best)
    }
}

/// One position from its good frames.
fn point(
    position: i64,
    metrics: &[Metric],
    rejected: usize,
    settings: &FocusSettings,
) -> Result<Point> {
    let mut scores: Vec<f64> = metrics.iter().map(|metric| metric.score).collect();
    scores.sort_unstable_by(f64::total_cmp);
    let count = scores.len();
    let best = ((count as f64 * settings.best_fraction).ceil() as usize)
        .max(3)
        .min(count);
    let sharpest = &scores[count - best..];
    let spread =
        (scores[(count - 1) * 9 / 10] - scores[(count - 1) / 10]) / scores[count / 2].max(1e-9);
    if spread > settings.maximum_spread {
        return Err(unsure(
            "The air is too unsteady: the sharpness changes too much from frame to frame.",
        ));
    }
    Ok(Point {
        position,
        score: sharpest[sharpest.len() / 2],
        spread,
        rejected,
        mean: metrics.iter().map(|metric| metric.mean).sum::<f64>() / count as f64,
    })
}

/// The top of the parabola through the best point and its neighbours. It must lie between them:
/// a guess outside of what was measured could send the focuser anywhere.
///
/// # Errors
/// The curve has no clear peak.
pub fn fit_peak(points: &[Point], prominence: f64) -> Result<i64> {
    let mut points: Vec<&Point> = points.iter().collect();
    points.sort_by_key(|point| point.position);
    if points.len() < 5
        || points
            .windows(2)
            .any(|pair| pair[0].position == pair[1].position)
    {
        return Err(unsure("There are too few different positions."));
    }
    let score = |i: usize| points[i].score;
    let last = points.len() - 1;
    let best = (0..=last)
        .max_by(|a, b| score(*a).total_cmp(&score(*b)))
        .unwrap_or(0);
    let peak = score(best);
    let lowest = points
        .iter()
        .map(|point| point.score)
        .fold(f64::INFINITY, f64::min);
    let clear = peak > 0.0 && (peak - lowest) / peak >= prominence;
    let high = |i: usize| score(i) >= peak * (1.0 - prominence);
    if clear && high(0) != high(last) {
        return Err(unsure(&format!(
            "The sharpest position is near {}, at the end of the searched range. Move the focuser there and search again.",
            points[best].position
        )));
    }
    if !clear || high(0) {
        return Err(unsure(
            "The curve has no clear peak. Focus by hand as well as you can and search again, or use a larger step.",
        ));
    }
    let second = |i: usize| {
        i.abs_diff(best) > 1
            && score(i) > peak * 0.95
            && score(i) > score(i - 1)
            && score(i) > score(i + 1)
    };
    if (1..last).any(second) {
        return Err(unsure("The curve has several peaks."));
    }
    let at = |i: usize| points[i].position as f64;
    let (left, centre, right) = (at(best - 1), at(best), at(best + 1));
    let rise = (score(best) - score(best - 1)) / (centre - left);
    let fall = (score(best + 1) - score(best)) / (right - centre);
    let a = (fall - rise) / (right - left);
    let b = fall - a * (right - centre);
    let top = centre - b / (2.0 * a);
    if a >= 0.0 || !(left..=right).contains(&top) {
        return Err(unsure("The curve has no peak."));
    }
    Ok(top.round() as i64)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::engine::tests::tap;
    use crate::settings::{CaptureSettings, Options};
    use crate::source::{Computer, Source};
    use focuser::Device;
    use practice::{Practice, PracticeSettings};

    /// Looks like a real focuser.
    #[derive(Debug, Default)]
    pub struct FakeFocuser {
        position: AtomicI64,
        /// Never arrives.
        stuck: bool,
        /// Stops so many steps beside the target.
        error: i64,
        moves: AtomicU32,
        halts: AtomicU32,
    }

    impl FakeFocuser {
        pub fn read(&self) -> Device {
            Device {
                connected: true,
                name: "fake".to_owned(),
                position: self.position.load(Relaxed),
                moving: false,
                maximum: None,
                real: true,
            }
        }

        pub async fn go(&self, target: i64) -> Result<()> {
            self.moves.fetch_add(1, Relaxed);
            if self.stuck {
                std::future::pending::<()>().await;
            }
            self.position.store(target + self.error, Relaxed);
            Ok(())
        }

        pub fn halt(&self) {
            self.halts.fetch_add(1, Relaxed);
        }
    }

    fn fake(change: impl FnOnce(&mut FakeFocuser)) -> (Arc<FakeFocuser>, Focuser) {
        let mut fake = FakeFocuser {
            position: 25_000.into(),
            ..FakeFocuser::default()
        };
        change(&mut fake);
        let fake = Arc::new(fake);
        (fake.clone(), Focuser::Fake(fake))
    }

    const MOTION: Consent = Consent {
        acknowledge_motion: true,
        solar_filter: false,
    };

    /// Focus and engine on the practice scene, with a quick search.
    async fn practising(scene: PracticeSettings) -> (Focus, Engine, Practice) {
        let settings = FocusSettings {
            frames_per_point: 7,
            points: 5,
            step: 30,
            max_displacement: 100,
            settle_ms: 100,
            sample_fps: 30,
            point_timeout_seconds: 5,
            best_fraction: 0.5,
            ..FocusSettings::default()
        };
        let (focus, tap) = Focus::new(settings).unwrap();
        let (engine, practice) = (Engine::new(tap), Practice::default());
        practice.configure(scene).unwrap();
        let source = Source::Practice(practice.clone());
        engine
            .start_preview(
                &source,
                CaptureSettings::default(),
                &Options::default(),
                &Computer::default(),
            )
            .await
            .unwrap();
        (focus, engine, practice)
    }

    fn small() -> PracticeSettings {
        PracticeSettings {
            size: 128,
            best_position: 25_020,
            seeing: 0.05,
            noise: 0.0002,
            fps: 60.0,
            ..PracticeSettings::default()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_search_finds_the_sharpest_position() {
        let (focus, engine, practice) = practising(small()).await;
        let focuser = || Focuser::Practice(practice.clone());
        focus
            .start_search(&engine, focuser(), Consent::default())
            .await
            .unwrap();
        // One thing at a time.
        let refused = focus
            .start_move(&engine, focuser(), 10, true, Consent::default())
            .await;
        assert_eq!(refused.unwrap_err().reason, "focus-busy");
        assert_eq!(
            focus
                .configure(FocusSettings::default())
                .unwrap_err()
                .reason,
            "focus-busy"
        );
        let source = Source::Practice(practice.clone());
        let refused = engine
            .start_recording(
                &source,
                CaptureSettings::default(),
                crate::settings::RecordingRequest::default(),
                &Options::default(),
                &Computer::default(),
                &[],
            )
            .await;
        assert_eq!(refused.unwrap_err().reason, "focus-busy");
        focus.finished().await;
        let job = focus.job();
        assert_eq!(job.phase, Phase::Complete, "{job:?}");
        let best = job.best.unwrap();
        assert!((best - 25_020).abs() <= 15, "{job:?}");
        assert_eq!((practice.motor.position(), job.points.len()), (best, 5));
        engine.stop("manual").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_search_goes_back_to_the_start() {
        // The best focus is out of reach, so there is no peak.
        let (focus, engine, practice) = practising(PracticeSettings {
            best_position: 25_250,
            ..small()
        })
        .await;
        focus
            .start_search(
                &engine,
                Focuser::Practice(practice.clone()),
                Consent::default(),
            )
            .await
            .unwrap();
        focus.finished().await;
        let job = focus.job();
        assert_eq!(
            (job.phase, job.reason, job.returned),
            (Phase::Error, Some("low-focus-confidence"), Some(true))
        );
        assert_eq!(practice.motor.position(), practice::START);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_can_be_stopped_and_needs_a_preview() {
        let (focus, engine, practice) = practising(small()).await;
        let focuser = || Focuser::Practice(practice.clone());
        focus
            .start_search(&engine, focuser(), Consent::default())
            .await
            .unwrap();
        focus.stop();
        focus.finished().await;
        assert_eq!(
            (focus.job().phase, focus.job().reason),
            (Phase::Cancelled, Some("cancelled"))
        );
        engine.stop("manual").await;
        let error = focus
            .start_search(&engine, focuser(), Consent::default())
            .await
            .unwrap_err();
        assert_eq!(error.reason, "no-focus-frames");
    }

    #[tokio::test]
    async fn a_real_focuser_moves_only_with_consent_and_not_far() {
        let ((focus, _), engine) = (
            Focus::new(FocusSettings::default()).unwrap(),
            Engine::new(tap().0),
        );
        let (fake, focuser) = fake(|_| {});
        let start = async |value, relative, consent| {
            let started = focus
                .start_move(&engine, focuser.clone(), value, relative, consent)
                .await;
            focus.finished().await;
            started.map_err(|error| error.reason)
        };
        assert_eq!(
            start(25, true, Consent::default()).await,
            Err("motion-not-confirmed")
        );
        assert_eq!(start(25_200, false, MOTION).await, Err("focuser-limit"));
        assert_eq!(start(i64::MAX, true, MOTION).await, Err("focuser-limit"));
        assert_eq!(fake.moves.load(Relaxed), 0);
        assert_eq!(start(25, true, MOTION).await, Ok(()));
        assert_eq!(
            (focus.job().phase, fake.position.load(Relaxed)),
            (Phase::Complete, 25_025)
        );
        // The Sun needs a filter.
        focus
            .configure(FocusSettings {
                target: Target::SolarWhite,
                ..FocusSettings::default()
            })
            .unwrap();
        assert_eq!(
            start(10, true, MOTION).await,
            Err("solar-filter-not-confirmed")
        );
        let filter = Consent {
            solar_filter: true,
            ..MOTION
        };
        assert_eq!(start(10, true, filter).await, Ok(()));
        assert_eq!(fake.moves.load(Relaxed), 2);
    }

    #[tokio::test]
    async fn stopping_halts_the_own_move_once() {
        let ((focus, _), engine) = (
            Focus::new(FocusSettings::default()).unwrap(),
            Engine::new(tap().0),
        );
        let (fake, focuser) = fake(|fake| fake.stuck = true);
        focus
            .start_move(&engine, focuser, 25, true, MOTION)
            .await
            .unwrap();
        while fake.moves.load(Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
        focus.stop();
        focus.finished().await;
        assert_eq!(
            (focus.job().phase, fake.halts.load(Relaxed)),
            (Phase::Cancelled, 1)
        );
    }

    #[tokio::test]
    async fn a_focuser_beside_its_target_is_an_error() {
        let ((focus, _), engine) = (
            Focus::new(FocusSettings::default()).unwrap(),
            Engine::new(tap().0),
        );
        let (_, focuser) = fake(|fake| fake.error = -1);
        focus
            .start_move(&engine, focuser, 25, true, MOTION)
            .await
            .unwrap();
        focus.finished().await;
        assert_eq!(
            (focus.job().phase, focus.job().reason),
            (Phase::Error, Some("focuser-position"))
        );
    }

    #[test]
    fn unclear_curves_never_give_a_position() {
        let curve = |scores: &[(i64, f64)]| {
            let points: Vec<Point> = scores
                .iter()
                .map(|(position, score)| Point {
                    position: *position,
                    score: *score,
                    spread: 0.0,
                    rejected: 0,
                    mean: 0.5,
                })
                .collect();
            fit_peak(&points, 0.03)
        };
        for (name, scores) in [
            ("flat", [1.0; 5]),
            ("edge", [1.0, 2.0, 3.0, 4.0, 5.0]),
            ("valley", [5.0, 2.0, 1.0, 2.0, 5.0]),
        ] {
            let scores: Vec<_> = (0..).step_by(10).zip(scores).collect();
            assert_eq!(
                curve(&scores).unwrap_err().reason,
                "low-focus-confidence",
                "{name}"
            );
        }
        let edge = curve(&[(0, 1.0), (10, 2.0), (20, 3.0), (30, 5.0), (40, 4.95)]).unwrap_err();
        assert!(edge.message.contains("near 30"), "{}", edge.message);
        assert!(curve(&[(0, 1.0), (0, 2.0), (0, 3.0), (0, 2.0), (0, 1.0)]).is_err());
        assert!(
            curve(&[
                (0, 1.0),
                (10, 4.9),
                (20, 2.0),
                (30, 5.0),
                (40, 4.0),
                (50, 1.0)
            ])
            .is_err(),
            "two peaks"
        );
        let peak = [(0, 1.0), (10, 4.0), (20, 5.0), (30, 4.5), (40, 1.0)];
        assert_eq!(curve(&peak).unwrap(), 22);
    }

    #[test]
    fn settings_are_checked() {
        let check = |change: &dyn Fn(&mut FocusSettings)| {
            let mut settings = FocusSettings::default();
            change(&mut settings);
            settings.check().map_err(|error| error.reason)
        };
        assert_eq!(check(&|_| {}), Ok(()));
        assert_eq!(check(&|s| s.points = 6), Err("invalid-input"));
        assert_eq!(check(&|s| s.best_fraction = f64::NAN), Err("invalid-input"));
        assert_eq!(
            check(&|s| s.region = Some((0, 0, 8, 100))),
            Err("invalid-input")
        );
        assert_eq!(check(&|s| s.step = 100), Err("focuser-limit"));
    }
}
