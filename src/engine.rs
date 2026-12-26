// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/CaptureEngine.cs

//! Runs the camera and spreads its frames.
//!
//! One thread of its own receives the frames and packs them. It never waits for anybody: the writer
//! has a bounded queue, and the preview and the focus analysis take a frame only when they are idle.
//! What does not fit into the queue is lost, and counted.

use crate::disk;
use crate::error::{CaptureError, Result};
use crate::frame::{self, Layout, Packet, Pool};
use crate::histogram::Histogram;
use crate::paths::{self, Names, Output};
use crate::preview::preview;
use crate::settings::{CaptureSettings, Options, RecordingRequest};
use crate::sidecar;
use crate::source::{CameraInfo, Computer, Region, Source, Stream};
use crate::writer::{self, Format, FrameWriter, WriterOptions};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

/// Buffers beside those in the queue: one that is written, two each for preview and focus, and one
/// that is filled.
const SPARE_BUFFERS: usize = 6;
/// Seconds between two readings of the temperature.
const TEMPERATURE_EVERY: u64 = 5;
/// How long a camera may take for the next frame, beside its exposure.
const FRAME_WAIT: Duration = Duration::from_secs(10);

/// What the engine is doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    /// Nothing.
    #[default]
    Ready,
    /// The camera is about to start.
    Starting,
    /// Frames are shown and not kept.
    Previewing,
    /// Frames are written.
    Recording,
    /// The camera has stopped; the file is completed.
    Finishing,
    /// The last session failed.
    Error,
}

/// Numbers of a session that several threads change.
#[derive(Debug, Default)]
struct Counters {
    acquired: AtomicU64,
    accepted: AtomicU64,
    /// Lost between camera and plugin.
    camera_dropped: AtomicU64,
    host_dropped: AtomicU64,
    /// Lost because the queue was full.
    queue_dropped: AtomicU64,
    /// Frames the preview did not look at.
    preview_skipped: AtomicU64,
    written: AtomicU64,
    bytes: AtomicU64,
}

/// Temperature of the sensor during a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Temperature {
    /// At the start.
    pub start: Option<f64>,
    /// At the end.
    pub end: Option<f64>,
    /// Lowest.
    pub minimum: Option<f64>,
    /// Highest.
    pub maximum: Option<f64>,
    /// Mean of the readings.
    pub mean: Option<f64>,
    /// Number of readings.
    pub samples: u32,
}

impl Temperature {
    fn add(&mut self, value: Option<f64>) {
        self.end = value;
        let Some(value) = value else { return };
        if self.samples == 0 {
            self.start = Some(value);
        }
        self.minimum = Some(self.minimum.map_or(value, |low| low.min(value)));
        self.maximum = Some(self.maximum.map_or(value, |high| high.max(value)));
        let total = self.mean.unwrap_or(0.0) * f64::from(self.samples) + value;
        self.samples += 1;
        self.mean = Some(total / f64::from(self.samples));
    }
}

/// A recording that is about to start.
#[derive(Clone, Debug)]
pub struct Plan {
    /// What was asked for.
    pub request: RecordingRequest,
    /// File that is written; `.partial` until it is complete.
    pub path: PathBuf,
    writer: WriterOptions,
}

/// One run of the camera.
#[derive(Debug)]
pub struct Session {
    /// How the camera runs.
    pub settings: CaptureSettings,
    /// The camera at the start.
    pub camera: CameraInfo,
    /// The practice scene.
    pub practice: bool,
    /// The region in binned pixels.
    pub region: Option<Region>,
    /// The recording, or `None` for a preview.
    pub plan: Option<Plan>,
    /// Start in nanoseconds since 1970.
    pub started_ns: u64,
    started: Instant,
    capacity: usize,
    preview_fps: u32,
    counters: Counters,
    /// Ends the capture.
    cancel: CancellationToken,
    /// Cancelled when everything is over and the camera is free.
    done: CancellationToken,
}

impl Session {
    fn new(settings: CaptureSettings, camera: CameraInfo) -> Self {
        Self {
            settings,
            camera,
            practice: false,
            region: None,
            plan: None,
            started_ns: now_ns(),
            started: Instant::now(),
            capacity: 0,
            preview_fps: 1,
            counters: Counters::default(),
            cancel: CancellationToken::new(),
            done: CancellationToken::new(),
        }
    }
}

/// What is not needed for every frame.
#[derive(Default)]
struct Inner {
    state: State,
    session: Option<Arc<Session>>,
    /// Duration of the session, once it is over.
    seconds: Option<f64>,
    fps: f64,
    stop: Option<&'static str>,
    error: Option<CaptureError>,
    preview_error: Option<String>,
    sidecar_error: Option<String>,
    output: Option<Output>,
    path: Option<PathBuf>,
    free: Option<u64>,
    temperature: Temperature,
    preview: Option<Arc<Vec<u8>>>,
    preview_sequence: u64,
    histogram: Option<Arc<Histogram>>,
    /// Somebody waits for the next frame of the preview.
    wanted: Option<oneshot::Sender<Packet>>,
}

/// Status for routes, events and sidecars.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// What the engine is doing.
    pub state: State,
    /// The same with numbers, for people.
    pub text: String,
    /// Name of the camera of this or the last session.
    pub camera: Option<String>,
    /// How that camera ran.
    pub settings: Option<String>,
    /// Whether the frames come from the practice scene.
    pub practice: bool,
    /// Seconds since the start.
    pub elapsed_seconds: f64,
    /// Frames that arrived.
    pub acquired_frames: u64,
    /// Frames that went into the queue.
    pub accepted_frames: u64,
    /// Frames in the file.
    pub written_frames: u64,
    /// All frames that are missing in the recording.
    pub dropped_frames: u64,
    /// Those that were lost on the way from the camera.
    pub camera_dropped_frames: u64,
    /// The part of `camera_dropped_frames` that Ferrosky itself lost; the plugin was too slow for
    /// the rest.
    pub host_dropped_frames: u64,
    /// Those that were lost because the disk was too slow.
    pub queue_dropped_frames: u64,
    /// Frames the preview did not show.
    pub preview_skipped_frames: u64,
    /// Frames per second now.
    pub current_fps: f64,
    /// Frames per second on average.
    pub average_fps: f64,
    /// Size of the file.
    pub bytes_written: u64,
    /// Speed of writing.
    pub bytes_per_second: f64,
    /// Frames that wait for the disk.
    pub queued_frames: u64,
    /// Frames that can wait.
    pub queue_capacity: usize,
    /// Name of the file.
    pub file: Option<String>,
    /// Path of the file.
    pub path: Option<PathBuf>,
    /// Folder for recordings, and why it is not the chosen one.
    pub output: Option<Output>,
    /// Free space on the disk.
    pub free_bytes: Option<u64>,
    /// How far the recording is, from 0 to 1.
    pub progress: Option<f64>,
    /// Stable reason for the end.
    pub stop_reason: Option<&'static str>,
    /// What went wrong.
    pub error: Option<String>,
    /// Stable reason of the error.
    pub error_reason: Option<&'static str>,
    /// Why there is no preview.
    pub preview_error: Option<String>,
    /// Why the information beside the video is missing.
    pub sidecar_error: Option<String>,
    /// Number of the frame in the preview.
    pub preview_sequence: u64,
}

/// Where the engine sends frames for the focus analysis.
#[derive(Clone, Debug)]
pub struct Tap {
    /// Takes a frame when the analysis is idle.
    pub frames: SyncSender<Packet>,
    /// Frames per second it wants; 0 for none.
    pub fps: Arc<AtomicU32>,
}

struct Shared {
    inner: Mutex<Inner>,
    /// Only one start or stop at a time.
    transition: tokio::sync::Mutex<()>,
    changes: watch::Sender<u64>,
    tap: Tap,
    /// The focus job needs the preview as it is.
    held: AtomicBool,
    free: fn(&Path) -> std::io::Result<u64>,
    /// Size of the queue in the tests.
    queue: Option<usize>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn changed(&self) {
        self.changes.send_modify(|revision| *revision += 1);
    }

    /// Note why the session ends; the first reason counts.
    fn stop(&self, session: &Session, reason: &'static str) {
        self.lock().stop.get_or_insert(reason);
        session.cancel.cancel();
    }
}

/// The capture engine. Cloning is cheap.
#[derive(Clone)]
pub struct Engine(Arc<Shared>);

impl Engine {
    /// An engine that offers frames to `tap`.
    pub fn new(tap: Tap) -> Self {
        Self::build(tap, disk::free, None)
    }

    fn build(tap: Tap, free: fn(&Path) -> std::io::Result<u64>, queue: Option<usize>) -> Self {
        Self(Arc::new(Shared {
            inner: Mutex::default(),
            transition: tokio::sync::Mutex::default(),
            changes: watch::Sender::new(0),
            tap,
            held: AtomicBool::new(false),
            free,
            queue,
        }))
    }

    /// Follow changes of the status.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.0.changes.subscribe()
    }

    /// What it is doing.
    pub fn state(&self) -> State {
        self.0.lock().state
    }

    /// Whether the camera or a file is in use.
    pub fn is_active(&self) -> bool {
        !matches!(self.state(), State::Ready | State::Error)
    }

    /// Keep the preview as it is while the focus is being searched.
    pub fn hold(&self, held: bool) {
        self.0.held.store(held, Relaxed);
    }

    /// The last preview as PNG.
    pub fn preview(&self) -> Option<Arc<Vec<u8>>> {
        self.0.lock().preview.clone()
    }

    /// The histogram of that preview.
    pub fn histogram(&self) -> Option<Arc<Histogram>> {
        self.0.lock().histogram.clone()
    }

    /// Whether a preview runs with exactly these settings.
    pub fn previews(&self, settings: &CaptureSettings) -> bool {
        let inner = self.0.lock();
        inner.state == State::Previewing
            && inner
                .session
                .as_ref()
                .is_some_and(|session| session.settings == *settings)
    }

    /// The next frame that the preview shows.
    ///
    /// # Errors
    /// The camera sends none.
    pub async fn next_frame(&self) -> Result<Packet> {
        let (sender, frame) = oneshot::channel();
        let exposure = {
            let mut inner = self.0.lock();
            inner.wanted = Some(sender);
            inner.session.as_ref().map(|s| s.settings.exposure())
        };
        let limit = FRAME_WAIT + exposure.unwrap_or_default();
        tokio::select! {
            biased;
            frame = frame => frame.ok(),
            () = self.finished() => None,
            () = tokio::time::sleep(limit) => None,
        }
        .ok_or_else(|| {
            let error = self.0.lock().error.clone();
            error
                .unwrap_or_else(|| CaptureError::new("camera-error", "The camera sent no picture."))
        })
    }

    /// Show frames without keeping them.
    ///
    /// # Errors
    /// The camera is in use or cannot do this.
    pub async fn start_preview(
        &self,
        source: &Source,
        settings: CaptureSettings,
        options: &Options,
        computer: &Computer,
    ) -> Result<()> {
        self.start(source, settings, None, options, computer, &[])
            .await
    }

    /// Write frames to a file. A running preview ends first.
    ///
    /// # Errors
    /// The camera is in use or cannot do this, or the file cannot be written.
    pub async fn start_recording(
        &self,
        source: &Source,
        settings: CaptureSettings,
        request: RecordingRequest,
        options: &Options,
        computer: &Computer,
        folders: &[PathBuf],
    ) -> Result<()> {
        self.start(source, settings, Some(request), options, computer, folders)
            .await
    }

    async fn start(
        &self,
        source: &Source,
        settings: CaptureSettings,
        request: Option<RecordingRequest>,
        options: &Options,
        computer: &Computer,
        folders: &[PathBuf],
    ) -> Result<()> {
        let shared = &self.0;
        let _transition = shared.transition.lock().await;
        if shared.held.load(Relaxed) {
            return Err(CaptureError::new(
                "focus-busy",
                "The best focus is being searched. Wait or stop that first.",
            ));
        }
        match self.state() {
            State::Ready | State::Error => {}
            State::Previewing if request.is_some() => self.end("replaced").await,
            _ => {
                return Err(CaptureError::new(
                    "recording-busy",
                    "The camera is already running. Stop it first.",
                ));
            }
        }
        *shared.lock() = Inner {
            state: State::Starting,
            ..Inner::default()
        };
        shared.changed();
        let started = self
            .begin(source, settings, request, options, computer, folders)
            .await;
        if let Err(error) = &started {
            let mut inner = shared.lock();
            inner.state = State::Error;
            inner.error = Some(error.clone());
            inner.path = None;
            drop(inner);
            shared.changed();
        }
        started
    }

    async fn begin(
        &self,
        source: &Source,
        settings: CaptureSettings,
        request: Option<RecordingRequest>,
        options: &Options,
        computer: &Computer,
        folders: &[PathBuf],
    ) -> Result<()> {
        let shared = self.0.clone();
        let camera = source.info().await?;
        if !camera.connected {
            return Err(CaptureError::new(
                "camera-disconnected",
                "Connect the camera in Ferrosky first.",
            ));
        }
        let mut session = Session::new(settings, camera);
        session.preview_fps = options.preview_fps.max(1);
        session.practice = source.is_practice();
        session.region = if session.practice {
            None
        } else {
            session.settings.check(&session.camera)?
        };
        let (width, height) = session.camera.size(&session.settings, session.region);
        let pixels = u64::from(width) * u64::from(height);
        frame::ensure_fits(pixels, computer.memory)?;
        let frame_bytes = pixels * if session.camera.bit_depth > 8 { 2 } else { 1 };
        session.capacity = shared
            .queue
            .unwrap_or_else(|| frame::queue_capacity(frame_bytes, computer.memory));
        if let Some(request) = request {
            request.check()?;
            let (camera, options) = (session.camera.name.clone(), options.clone());
            let (folders, free) = (folders.to_vec(), shared.free);
            // Folders on a network or a sleeping disk can take their time.
            let prepared = tokio::task::spawn_blocking(move || {
                prepare(request, camera, &options, &folders, frame_bytes, free)
            });
            let prepared = prepared
                .await
                .map_err(|error| CaptureError::new("io-error", error.to_string()))?;
            let (plan, output, free) = prepared?;
            let mut inner = shared.lock();
            (inner.output, inner.free) = (Some(output), Some(free));
            session.plan = Some(plan);
        }
        let stream = source.open(&session.settings, session.region).await?;
        session.started = Instant::now();
        session.started_ns = now_ns();
        let session = Arc::new(session);
        {
            let mut inner = shared.lock();
            inner.temperature.add(session.camera.temperature());
            inner.path = session.plan.as_ref().map(|plan| plan.path.clone());
            inner.state = if session.plan.is_some() {
                State::Recording
            } else {
                State::Previewing
            };
            inner.session = Some(session.clone());
        }
        shared.changed();
        let handle = Handle::current();
        let run = Run {
            shared,
            session: session.clone(),
            source: source.clone(),
            handle: handle.clone(),
        };
        handle.spawn(watch_over(run.shared.clone(), session, source.clone()));
        std::thread::Builder::new()
            .name("capture".to_owned())
            .spawn(move || run.run(stream))?;
        Ok(())
    }

    /// End the session and wait until the file is complete and the camera free.
    pub async fn stop(&self, reason: &'static str) {
        let _transition = self.0.transition.lock().await;
        self.end(reason).await;
    }

    async fn end(&self, reason: &'static str) {
        let session = self.0.lock().session.clone();
        if let Some(session) = session.filter(|session| !session.done.is_cancelled()) {
            self.0.stop(&session, reason);
            session.done.cancelled().await;
        }
    }

    /// Wait until the session of now is over.
    pub async fn finished(&self) {
        let session = self.0.lock().session.clone();
        if let Some(session) = session {
            session.done.cancelled().await;
        }
    }

    /// Save the last preview as a picture.
    ///
    /// # Errors
    /// There is no preview yet, or the file cannot be written.
    pub async fn snapshot(
        &self,
        options: &Options,
        folders: &[PathBuf],
        target: &str,
    ) -> Result<PathBuf> {
        let Some(image) = self.preview() else {
            return Err(CaptureError::new(
                "preview-unavailable",
                "There is no picture yet. Start the preview first.",
            ));
        };
        let camera = self
            .0
            .lock()
            .session
            .as_ref()
            .map(|session| session.camera.name.clone());
        let names = Names {
            camera: camera.unwrap_or_default(),
            target: target.to_owned(),
            filter: String::new(),
        };
        let (options, folders) = (options.clone(), folders.to_vec());
        let write = move || {
            let output = paths::resolve(&options.output_folder, &folders)?;
            let partial = paths::partial(&output.folder, &options.file_name, &names, "png")?;
            std::fs::write(&partial, image.as_slice())?;
            finish_file(&partial)
        };
        let written = tokio::task::spawn_blocking(write).await;
        written.map_err(|error| CaptureError::new("io-error", error.to_string()))?
    }

    /// The status of now.
    pub fn status(&self) -> Status {
        let inner = self.0.lock();
        status(&inner)
    }
}

fn status(inner: &Inner) -> Status {
    let session = inner.session.as_deref();
    let count = |counter: fn(&Counters) -> &AtomicU64| {
        session.map_or(0, |session| counter(&session.counters).load(Relaxed))
    };
    let request = session.and_then(|session| Some(&session.plan.as_ref()?.request));
    let seconds = inner
        .seconds
        .or(session.map(|session| session.started.elapsed().as_secs_f64()))
        .unwrap_or(0.0);
    let (acquired, accepted) = (count(|c| &c.acquired), count(|c| &c.accepted));
    let (written, bytes) = (count(|c| &c.written), count(|c| &c.bytes));
    let (camera_dropped, queue_dropped) =
        (count(|c| &c.camera_dropped), count(|c| &c.queue_dropped));
    let progress = request.and_then(|request| {
        let frames = request
            .frame_limit()
            .map(|limit| accepted as f64 / limit as f64);
        let time = request.time_limit().map(|limit| seconds / limit);
        let furthest = frames.unwrap_or(0.0).max(time.unwrap_or(0.0));
        frames.or(time).map(|_| furthest.min(1.0))
    });
    let mut status = Status {
        state: inner.state,
        text: String::new(),
        camera: session.map(|session| session.camera.name.clone()),
        settings: session.map(|session| session.settings.summary()),
        practice: session.is_some_and(|session| session.practice),
        elapsed_seconds: seconds,
        acquired_frames: acquired,
        accepted_frames: accepted,
        written_frames: written,
        dropped_frames: camera_dropped + queue_dropped,
        camera_dropped_frames: camera_dropped,
        host_dropped_frames: count(|c| &c.host_dropped),
        queue_dropped_frames: queue_dropped,
        preview_skipped_frames: count(|c| &c.preview_skipped),
        current_fps: inner.fps,
        average_fps: acquired as f64 / seconds.max(0.001),
        bytes_written: bytes,
        bytes_per_second: bytes as f64 / seconds.max(0.001),
        queued_frames: if matches!(inner.state, State::Ready | State::Error) {
            0
        } else {
            accepted.saturating_sub(written)
        },
        queue_capacity: session.map_or(0, |session| session.capacity),
        file: inner
            .path
            .as_ref()
            .and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned())),
        path: inner.path.clone(),
        output: inner.output.clone(),
        free_bytes: inner.free,
        progress,
        stop_reason: inner.stop,
        error: inner.error.as_ref().map(|error| error.message.clone()),
        error_reason: inner.error.as_ref().map(|error| error.reason),
        preview_error: inner.preview_error.clone(),
        sidecar_error: inner.sidecar_error.clone(),
        preview_sequence: inner.preview_sequence,
    };
    status.text = describe(&status, request.is_some());
    status
}

/// The status in words.
fn describe(status: &Status, recording: bool) -> String {
    let lost = match status.dropped_frames {
        0 => "none lost".to_owned(),
        // Most of them did not fit into the queue: say what helps.
        lost if status.queue_dropped_frames * 2 > lost => {
            let avi = status
                .file
                .as_deref()
                .is_some_and(|name| name.contains(".avi"));
            let slow = if avi {
                "this computer is too slow for AVI"
            } else {
                "the disk is too slow"
            };
            format!("{lost} lost because {slow}")
        }
        lost => format!("{lost} lost"),
    };
    let frames = format!(
        "{} frames in {:.0} s, {:.1} per second, {lost}",
        status.written_frames, status.elapsed_seconds, status.average_fps
    );
    match status.state {
        State::Starting => "The camera is starting".to_owned(),
        State::Previewing => format!("Preview with {:.1} frames per second", status.current_fps),
        State::Recording => format!(
            "Recording: {} frames, {:.1} per second, {lost}",
            status.accepted_frames, status.current_fps
        ),
        State::Finishing if recording => "Completing the file".to_owned(),
        State::Finishing => "The camera is stopping".to_owned(),
        State::Error => format!("Error: {}", status.error.as_deref().unwrap_or("unknown")),
        State::Ready if recording && status.stop_reason == Some("disk-low") => {
            format!("Stopped because the disk is almost full: {frames}")
        }
        State::Ready if recording => format!("Recorded {frames}"),
        State::Ready => "Ready".to_owned(),
    }
}

/// Find the folder and the name for a recording and check the space. Returns the free space too.
fn prepare(
    request: RecordingRequest,
    camera: String,
    options: &Options,
    folders: &[PathBuf],
    frame_bytes: u64,
    free: fn(&Path) -> std::io::Result<u64>,
) -> Result<(Plan, Output, u64)> {
    writer::check(request.format)?;
    let output = paths::resolve(&options.output_folder, folders)?;
    let (free, reserve) = (free(&output.folder)?, options.reserve());
    // SER has a known size: the frames, and 8 bytes for each time in the file and beside it.
    let frames = request
        .frame_limit()
        .filter(|_| request.format == Format::Ser)
        .unwrap_or(0);
    let needed = frames.saturating_mul(frame_bytes + 16);
    if free < reserve.saturating_add(needed) {
        return Err(CaptureError::new(
            "disk-space-low",
            format!(
                "{} has {:.1} GB left. The recording needs {:.1} GB, and {:.1} GB must stay free.",
                output.folder.display(),
                free as f64 / 1e9,
                needed as f64 / 1e9,
                reserve as f64 / 1e9
            ),
        ));
    }
    let names = Names {
        camera: camera.clone(),
        target: request.target.clone(),
        filter: request.filter.clone(),
    };
    let path = paths::partial(
        &output.folder,
        &options.file_name,
        &names,
        request.format.extension(),
    )?;
    let writer = WriterOptions {
        format: request.format,
        camera,
        reserve,
        playback_fps: options.playback_fps,
    };
    Ok((
        Plan {
            request,
            path,
            writer,
        },
        output,
        free,
    ))
}

/// Take `.partial` off a complete file.
fn finish_file(partial: &Path) -> Result<PathBuf> {
    let path = partial.with_extension("");
    if path.exists() {
        return Err(CaptureError::new(
            "output-exists",
            format!("{} already exists.", path.display()),
        ));
    }
    std::fs::rename(partial, &path)?;
    Ok(path)
}

/// Nanoseconds since 1970.
pub fn now_ns() -> u64 {
    u64::try_from(jiff::Timestamp::now().as_nanosecond()).unwrap_or(0)
}

/// Once per second: speed, space on the disk and temperature.
async fn watch_over(shared: Arc<Shared>, session: Arc<Session>, source: Source) {
    let (mut before, mut last) = (0, Instant::now());
    for second in 1_u64.. {
        tokio::select! {
            () = session.done.cancelled() => return,
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        let acquired = session.counters.acquired.load(Relaxed);
        let fps = (acquired - before) as f64 / last.elapsed().as_secs_f64().max(0.001);
        (before, last) = (acquired, Instant::now());
        shared.lock().fps = fps;
        if let Some(plan) = &session.plan {
            let (free, folder) = (
                shared.free,
                plan.path.parent().unwrap_or(Path::new(".")).to_owned(),
            );
            let left = tokio::task::spawn_blocking(move || free(&folder)).await;
            if let Ok(Ok(left)) = left {
                shared.lock().free = Some(left);
                let trailer = session.counters.written.load(Relaxed) * 8;
                if left < plan.writer.reserve.saturating_add(trailer) {
                    shared.stop(&session, "disk-low");
                }
            }
        }
        if second.is_multiple_of(TEMPERATURE_EVERY)
            && let Ok(camera) = source.info().await
        {
            shared.lock().temperature.add(camera.temperature());
        }
        shared.changed();
    }
}

/// What a writer leaves behind.
#[derive(Debug, Default)]
pub struct Written {
    /// Shape and place of the frames.
    pub image: Option<(Layout, (u32, u32))>,
    /// Time of the first frame, nanoseconds since 1970.
    pub first_ns: u64,
    /// Time of the last frame.
    pub last_ns: u64,
    /// Whether the file has the times.
    pub has_times: bool,
    path: Option<PathBuf>,
    error: Option<CaptureError>,
}

/// The file for a recording.
#[cfg_attr(
    not(test),
    expect(unused_variables, reason = "only the tests bring their own writer")
)]
fn create(source: &Source, plan: &Plan, first: &Packet) -> Result<Box<dyn FrameWriter>> {
    #[cfg(test)]
    if let Source::Fake(camera) = source
        && let Some(writer) = camera.writer(&plan.path)
    {
        return Ok(writer);
    }
    writer::create(&plan.path, first, &plan.writer)
}

/// The threads of a session.
struct Run {
    shared: Arc<Shared>,
    session: Arc<Session>,
    source: Source,
    handle: Handle,
}

impl Run {
    fn run(self, mut stream: Stream) {
        // Whatever happens here, nobody waits forever for the end.
        let _done = self.session.done.clone().drop_guard();
        let _runtime = self.handle.enter();
        let (queue, waiting) = sync_channel(self.session.capacity);
        let (samples, sampled) = sync_channel(1);
        let (run, session) = (&self, &*self.session);
        let (ended, written) = std::thread::scope(|scope| {
            let writer = session
                .plan
                .as_ref()
                .map(|plan| scope.spawn(move || run.write(plan, waiting)));
            scope.spawn(move || run.sample(&sampled));
            let ended = run
                .handle
                .block_on(run.capture(&mut stream, queue, samples));
            let mut inner = run.shared.lock();
            inner.state = State::Finishing;
            // Completing the file does not count.
            inner.seconds = Some(session.started.elapsed().as_secs_f64());
            drop(inner);
            run.shared.changed();
            // The camera is free before the file is complete.
            run.handle.block_on(stream.close());
            let broken = || Written {
                error: Some(CaptureError::new("writer-error", "Writing crashed.")),
                ..Written::default()
            };
            (
                ended,
                writer.map(|writer| writer.join().unwrap_or_else(|_| broken())),
            )
        });
        let camera = self.handle.block_on(self.source.info()).ok();
        self.finish(ended, written.as_ref(), camera.as_ref());
    }

    /// Take frames until something ends it. Returns why the camera failed.
    async fn capture(
        &self,
        stream: &mut Stream,
        queue: SyncSender<Packet>,
        samples: SyncSender<Packet>,
    ) -> Result<()> {
        let (shared, session, counters) = (&*self.shared, &*self.session, &self.session.counters);
        let recording = session.plan.as_ref().map(|plan| &plan.request);
        let frame_limit = recording
            .and_then(RecordingRequest::frame_limit)
            .unwrap_or(u64::MAX);
        let time_limit = async {
            match recording.and_then(RecordingRequest::time_limit) {
                Some(seconds) => tokio::time::sleep(Duration::from_secs_f64(seconds)).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(time_limit);
        let exposure = session.settings.exposure();
        let mut clock = crate::clock::SessionClock::new(session.started_ns, session.started);
        let mut pool = Pool::new(session.capacity + SPARE_BUFFERS);
        let (mut next_preview, mut next_focus) = (session.started, session.started);
        let preview_pause = Duration::from_secs(1) / session.preview_fps;
        loop {
            let shot = tokio::select! {
                biased;
                () = session.cancel.cancelled() => return Ok(()),
                () = &mut time_limit => {
                    shared.stop(session, "duration-limit");
                    return Ok(());
                }
                shot = stream.next() => shot,
            };
            let Some(shot) = shot else {
                let text = stream
                    .error()
                    .unwrap_or_else(|| "The camera stopped sending frames.".to_owned());
                return Err(CaptureError::new("camera-error", text));
            };
            let arrival = Instant::now();
            let sequence = counters.acquired.fetch_add(1, Relaxed) + 1;
            let time = clock.exposure_start(shot.time_ns, exposure, arrival);
            let packet = pool.pack(shot.layout, (sequence, time), shot.origin, shot.pixels)?;
            let (missed, lost) = stream.dropped();
            counters.camera_dropped.store(missed + lost, Relaxed);
            counters.host_dropped.store(lost, Relaxed);
            let Some(packet) = packet else {
                counters.queue_dropped.fetch_add(1, Relaxed);
                continue;
            };
            let focus_fps = shared.tap.fps.load(Relaxed);
            if focus_fps > 0 && arrival >= next_focus {
                next_focus = arrival + Duration::from_secs(1) / focus_fps;
                let _ = shared.tap.frames.try_send(packet.clone());
            }
            if arrival >= next_preview && samples.try_send(packet.clone()).is_ok() {
                next_preview = arrival + preview_pause;
            } else {
                counters.preview_skipped.fetch_add(1, Relaxed);
            }
            if recording.is_none() {
                continue;
            }
            match queue.try_send(packet) {
                Ok(()) => {
                    if counters.accepted.fetch_add(1, Relaxed) + 1 >= frame_limit {
                        shared.stop(session, "frame-limit");
                        return Ok(());
                    }
                }
                Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                    counters.queue_dropped.fetch_add(1, Relaxed);
                }
            }
        }
    }

    /// The writer thread.
    fn write(&self, plan: &Plan, frames: Receiver<Packet>) -> Written {
        let mut written = Written::default();
        let mut file = None;
        let mut result = self.write_all(plan, &frames, &mut file, &mut written);
        // From here on every frame counts as lost.
        drop(frames);
        if result.is_err() {
            self.shared.stop(&self.session, "writer-error");
        }
        if let Some(mut file) = file {
            // After an error, what is there may still make a whole file.
            let finished = file.finish();
            self.count(&*file);
            written.has_times = file.has_times();
            drop(file);
            if result.is_ok() {
                result = finished;
            }
            written.path = Some(plan.path.clone());
            if result.is_ok() {
                match finish_file(&plan.path) {
                    Ok(path) => written.path = Some(path),
                    Err(error) => result = Err(error),
                }
            }
        }
        written.error = result.err().map(|error| match plan.path.parent() {
            Some(folder) if !folder.is_dir() => CaptureError::new(
                "folder-lost",
                format!("{} is no longer there. Was the drive removed? The recording may be incomplete.", folder.display()),
            ),
            _ => error,
        });
        written
    }

    fn write_all(
        &self,
        plan: &Plan,
        frames: &Receiver<Packet>,
        file: &mut Option<Box<dyn FrameWriter>>,
        written: &mut Written,
    ) -> Result<()> {
        for frame in frames {
            let file = if let Some(file) = file {
                file
            } else {
                (written.image, written.first_ns) =
                    (Some((frame.layout, frame.origin)), frame.time_ns);
                file.insert(create(&self.source, plan, &frame)?)
            };
            file.write(&frame)?;
            written.last_ns = frame.time_ns;
            self.count(&**file);
        }
        Ok(())
    }

    fn count(&self, file: &dyn FrameWriter) {
        self.session.counters.written.store(file.frames(), Relaxed);
        self.session.counters.bytes.store(file.bytes(), Relaxed);
    }

    /// The preview thread.
    fn sample(&self, frames: &Receiver<Packet>) {
        for frame in frames {
            let histogram = Histogram::of(&frame);
            let image = preview(&frame, &histogram);
            let mut inner = self.shared.lock();
            if let Some(wanted) = inner.wanted.take() {
                let _ = wanted.send(frame.clone());
            }
            match image {
                Ok(image) => {
                    inner.preview = Some(Arc::new(image));
                    inner.preview_sequence = frame.sequence;
                    inner.histogram = Some(Arc::new(histogram));
                    inner.preview_error = None;
                }
                Err(error) => inner.preview_error = Some(error.message),
            }
            drop(inner);
            self.shared.changed();
        }
    }

    /// Settle the numbers, write the information beside the video and tell everybody.
    fn finish(&self, ended: Result<()>, written: Option<&Written>, camera: Option<&CameraInfo>) {
        let counters = &self.session.counters;
        let mut inner = self.shared.lock();
        inner.fps = 0.0;
        inner
            .temperature
            .add(camera.and_then(CameraInfo::temperature));
        if let Err(error) = ended {
            let connected = camera.is_some_and(|camera| camera.connected);
            inner.stop.get_or_insert(if connected {
                "camera-error"
            } else {
                "camera-disconnected"
            });
            inner.error = Some(error);
        }
        if let Some(written) = written {
            // Frames that were in the queue when the disk failed are lost too.
            let missing = counters
                .acquired
                .load(Relaxed)
                .saturating_sub(counters.written.load(Relaxed));
            counters.queue_dropped.store(missing, Relaxed);
            inner.path.clone_from(&written.path);
            if written.error.is_some() {
                inner.error.clone_from(&written.error);
                inner.stop = Some("writer-error");
            }
        }
        let next = if inner.error.is_some() {
            State::Error
        } else {
            State::Ready
        };
        let facts = (
            Status {
                state: next,
                ..status(&inner)
            },
            inner.temperature,
        );
        drop(inner);
        let mut sidecar = Ok(());
        if let Some((written, path)) =
            written.and_then(|written| Some((written, written.path.as_ref()?)))
            && counters.written.load(Relaxed) > 0
        {
            sidecar = sidecar::save(path, &self.session, written, camera, &facts.0, facts.1);
        }
        let mut inner = self.shared.lock();
        inner.sidecar_error = sidecar.err().map(|error| error.message);
        inner.state = next;
        drop(inner);
        self.shared.changed();
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::frame::PixelFormat;
    use crate::ser::tests::SerReader;
    use crate::source::Shot;
    use crate::testing::Folder;
    use serde_json::Value;
    use std::fs;
    use std::sync::mpsc;

    /// A camera with 8 x 8 pixels that sends a frame every 2 ms.
    #[derive(Debug)]
    pub struct FakeCamera {
        pub connected: AtomicBool,
        pub calls: AtomicU64,
        pub opened: AtomicU64,
        pub closed: AtomicU64,
        pub temperature: Option<f64>,
        /// Refuse so many starts, as a camera that somebody else uses.
        pub refusals: AtomicU64,
        /// Fail before the first frame.
        pub broken: bool,
        /// A writer that needs this time per frame and fails after so many frames.
        pub slow_writer: Option<(Duration, u64)>,
    }

    impl Default for FakeCamera {
        fn default() -> Self {
            Self {
                connected: true.into(),
                calls: AtomicU64::default(),
                opened: AtomicU64::default(),
                closed: AtomicU64::default(),
                temperature: None,
                refusals: AtomicU64::default(),
                broken: false,
                slow_writer: None,
            }
        }
    }

    impl FakeCamera {
        pub fn info(&self) -> CameraInfo {
            let mut info = CameraInfo {
                connected: self.connected.load(Relaxed),
                name: "fake".to_owned(),
                width: 8,
                height: 8,
                bit_depth: 16,
                exposure: (0.001, 1.0),
                binnings: vec![1],
                ..CameraInfo::default()
            };
            if let Some(start) = self.temperature {
                let status = serde_json::json!({
                    "state": "idle", "temperatureC": start + self.calls.load(Relaxed) as f64,
                    "temperatureRamp": { "active": false }, "binning": 1,
                });
                info.status = Some(serde_json::from_value(status).unwrap());
            }
            info
        }

        pub fn open(self: &Arc<Self>) -> Result<FakeStream> {
            if self.refusals.load(Relaxed) > 0 {
                self.refusals.fetch_sub(1, Relaxed);
                return Err(CaptureError::new("camera-error", "in use"));
            }
            self.opened.fetch_add(1, Relaxed);
            Ok(FakeStream(self.clone()))
        }

        pub fn writer(&self, path: &Path) -> Option<Box<dyn FrameWriter>> {
            let (delay, limit) = self.slow_writer?;
            fs::write(path, "").unwrap();
            Some(Box::new(FakeWriter {
                delay,
                limit,
                frames: 0,
            }))
        }
    }

    #[derive(Debug)]
    pub struct FakeStream(Arc<FakeCamera>);

    impl FakeStream {
        pub async fn next(&mut self) -> Option<Shot<'_>> {
            tokio::time::sleep(Duration::from_millis(2)).await;
            if self.0.broken || !self.0.connected.load(Relaxed) {
                return None;
            }
            self.0.calls.fetch_add(1, Relaxed);
            Some(Shot {
                layout: Layout {
                    width: 8,
                    height: 8,
                    depth: 16,
                    format: PixelFormat::Mono,
                },
                time_ns: now_ns(),
                origin: (0, 0),
                pixels: &[1234; 64],
            })
        }

        pub fn error(&self) -> Option<String> {
            self.0
                .broken
                .then(|| "rejected before the first frame".to_owned())
        }
    }

    impl Drop for FakeStream {
        fn drop(&mut self) {
            self.0.closed.fetch_add(1, Relaxed);
        }
    }

    struct FakeWriter {
        delay: Duration,
        limit: u64,
        frames: u64,
    }

    impl FrameWriter for FakeWriter {
        fn write(&mut self, _frame: &Packet) -> Result<()> {
            if self.frames == self.limit {
                return Err(CaptureError::new("io-error", "injected"));
            }
            std::thread::sleep(self.delay);
            self.frames += 1;
            Ok(())
        }

        fn finish(&mut self) -> Result<()> {
            Ok(())
        }

        fn frames(&self) -> u64 {
            self.frames
        }

        fn bytes(&self) -> u64 {
            self.frames * 128
        }
    }

    /// An engine without focus analysis.
    pub fn tap() -> (Tap, Receiver<Packet>) {
        let (frames, taken) = mpsc::sync_channel(1);
        (
            Tap {
                frames,
                fps: Arc::default(),
            },
            taken,
        )
    }

    struct Bench {
        engine: Engine,
        camera: Arc<FakeCamera>,
        folder: Folder,
    }

    impl Bench {
        fn new(camera: FakeCamera, queue: Option<usize>) -> Self {
            let engine = Engine::build(tap().0, |_| Ok(u64::MAX), queue);
            Self {
                engine,
                camera: Arc::new(camera),
                folder: Folder::new(),
            }
        }

        fn source(&self) -> Source {
            Source::Fake(self.camera.clone())
        }

        async fn preview(&self) -> Result<()> {
            let settings = CaptureSettings::default();
            self.engine
                .start_preview(
                    &self.source(),
                    settings,
                    &Options::default(),
                    &Computer::default(),
                )
                .await
        }

        async fn start(&self, request: RecordingRequest, options: &Options) -> Result<()> {
            let folders = [self.folder.join("default")];
            let (settings, computer) = (CaptureSettings::default(), Computer::default());
            self.engine
                .start_recording(
                    &self.source(),
                    settings,
                    request,
                    options,
                    &computer,
                    &folders,
                )
                .await
        }

        async fn record(&self, request: RecordingRequest) -> Status {
            self.start(request, &Options::default()).await.unwrap();
            self.engine.finished().await;
            let status = self.engine.status();
            assert_eq!(
                self.camera.opened.load(Relaxed),
                self.camera.closed.load(Relaxed),
                "the camera is free"
            );
            status
        }

        async fn until_preview(&self) {
            let mut changes = self.engine.changes();
            while self.engine.preview().is_none() {
                changes.changed().await.unwrap();
            }
        }
    }

    fn frames(frames: u64) -> RecordingRequest {
        RecordingRequest {
            frames,
            ..RecordingRequest::default()
        }
    }

    #[tokio::test]
    async fn the_next_frame_of_the_preview_can_be_taken() {
        let bench = Bench::new(FakeCamera::default(), None);
        assert!(bench.engine.next_frame().await.is_err(), "nothing runs");
        bench.preview().await.unwrap();
        assert!(bench.engine.previews(&CaptureSettings::default()));
        let frame = bench.engine.next_frame().await.unwrap();
        assert_eq!((frame.layout.width, frame.sample(0)), (8, 1234));
        bench.camera.connected.store(false, Relaxed);
        let error = bench.engine.next_frame().await.unwrap_err();
        assert_eq!(error.reason, "camera-error");
        assert!(!bench.engine.previews(&CaptureSettings::default()));
    }

    #[tokio::test]
    async fn a_frame_limit_records_exactly_so_many_frames() {
        let bench = Bench::new(FakeCamera::default(), None);
        let status = bench.record(frames(40)).await;
        assert_eq!(
            (status.state, status.stop_reason),
            (State::Ready, Some("frame-limit"))
        );
        assert_eq!(
            (
                status.acquired_frames,
                status.accepted_frames,
                status.written_frames
            ),
            (40, 40, 40)
        );
        assert_eq!((status.dropped_frames, status.progress), (0, Some(1.0)));
        let mut video = SerReader::open(&status.path.unwrap()).unwrap();
        assert_eq!((video.frames(), video.frame(39)), (40, vec![1234; 64]));
        assert!(bench.engine.preview().is_some());
    }

    #[tokio::test]
    async fn a_full_queue_loses_frames_and_counts_them() {
        let camera = FakeCamera {
            slow_writer: Some((Duration::from_millis(20), u64::MAX)),
            ..FakeCamera::default()
        };
        let status = Bench::new(camera, Some(4)).record(frames(30)).await;
        assert_eq!(
            (status.accepted_frames, status.written_frames),
            (30, 30),
            "accepted frames are written"
        );
        assert!(status.dropped_frames > 0);
        assert_eq!(status.dropped_frames, status.acquired_frames - 30);
        assert_eq!(
            (status.queue_dropped_frames, status.camera_dropped_frames),
            (status.dropped_frames, 0)
        );
        assert!(
            status.text.ends_with("lost because the disk is too slow"),
            "{}",
            status.text
        );
    }

    #[tokio::test]
    async fn a_failing_disk_ends_the_recording() {
        let camera = FakeCamera {
            slow_writer: Some((Duration::from_millis(4), 3)),
            ..FakeCamera::default()
        };
        let status = Bench::new(camera, None).record(frames(100)).await;
        assert_eq!(
            (status.state, status.stop_reason),
            (State::Error, Some("writer-error"))
        );
        assert_eq!(
            (status.written_frames, status.error_reason),
            (3, Some("io-error"))
        );
        assert_eq!(status.dropped_frames, status.acquired_frames - 3);
    }

    #[tokio::test]
    async fn stop_and_duration_end_a_session() {
        let bench = Bench::new(FakeCamera::default(), None);
        bench.preview().await.unwrap();
        bench.until_preview().await;
        assert_eq!(bench.preview().await.unwrap_err().reason, "recording-busy");
        bench.engine.stop("manual").await;
        assert_eq!(
            (
                bench.engine.status().stop_reason,
                bench.camera.closed.load(Relaxed)
            ),
            (Some("manual"), 1)
        );
        let limits = RecordingRequest {
            duration_seconds: 0.08,
            ..frames(10_000)
        };
        let status = bench.record(limits).await;
        assert_eq!(
            (status.stop_reason, status.dropped_frames),
            (Some("duration-limit"), 0)
        );
        assert!((1..10_000).contains(&status.written_frames));
    }

    #[tokio::test]
    async fn a_recording_replaces_the_preview_but_not_a_recording_or_a_focus_job() {
        let bench = Bench::new(FakeCamera::default(), None);
        bench.preview().await.unwrap();
        bench.start(frames(0), &Options::default()).await.unwrap();
        assert_eq!(bench.engine.state(), State::Recording);
        assert_eq!(
            (
                bench.camera.opened.load(Relaxed),
                bench.camera.closed.load(Relaxed)
            ),
            (2, 1)
        );
        let error = bench
            .start(frames(1), &Options::default())
            .await
            .unwrap_err();
        assert_eq!(error.reason, "recording-busy");
        assert_eq!(bench.engine.state(), State::Recording);
        bench.engine.stop("manual").await;
        bench.engine.hold(true);
        assert_eq!(
            bench
                .start(frames(1), &Options::default())
                .await
                .unwrap_err()
                .reason,
            "focus-busy"
        );
    }

    #[tokio::test]
    async fn a_camera_in_use_is_refused_and_works_when_it_is_free() {
        let bench = Bench::new(FakeCamera::default(), None);
        bench.camera.refusals.store(1, Relaxed);
        assert_eq!(bench.preview().await.unwrap_err().reason, "camera-error");
        bench.preview().await.unwrap();
        assert_eq!(bench.record(frames(1)).await.written_frames, 1);
    }

    /// `cargo test --release speed -- --ignored --nocapture` shows how many frames per second the
    /// packing and writing can do on this computer.
    #[test]
    #[ignore = "a measurement"]
    fn speed() {
        let folder = Folder::new();
        for (width, height, depth) in [(640, 480, 8), (640, 480, 16), (1920, 1080, 16)] {
            let layout = Layout {
                width,
                height,
                depth,
                format: PixelFormat::Rggb,
            };
            let pixels: Vec<u16> = (0..layout.samples())
                .map(|i| (i * 7919) as u16 & layout.maximum())
                .collect();
            let mut pool = Pool::new(4);
            let count = 3_000_000_000 / layout.bytes() as u64 / 4;
            let start = Instant::now();
            for n in 0..count {
                assert!(
                    pool.pack(layout, (n, n), (0, 0), &pixels)
                        .unwrap()
                        .is_some()
                );
            }
            let packed = count as f64 / start.elapsed().as_secs_f64();
            let frame = pool.pack(layout, (0, 0), (0, 0), &pixels).unwrap().unwrap();
            let options = WriterOptions {
                format: Format::Ser,
                camera: String::new(),
                reserve: 0,
                playback_fps: 25.0,
            };
            let mut file = writer::create(
                &folder.join(&format!("{width}-{depth}.ser")),
                &frame,
                &options,
            )
            .unwrap();
            let start = Instant::now();
            for _ in 0..count {
                file.write(&frame).unwrap();
            }
            file.finish().unwrap();
            let written = count as f64 / start.elapsed().as_secs_f64();
            println!(
                "{width} x {height}, {depth} bits: packing {packed:.0}, writing {written:.0} frames per second"
            );
        }
    }

    #[tokio::test]
    async fn a_full_disk_stops_the_recording_in_time() {
        static PROBES: AtomicU64 = AtomicU64::new(0);
        let mut bench = Bench::new(FakeCamera::default(), None);
        let free = |_: &Path| {
            Ok(if PROBES.fetch_add(1, Relaxed) == 0 {
                u64::MAX
            } else {
                0
            })
        };
        bench.engine = Engine::build(tap().0, free, None);
        let status = bench.record(frames(100_000)).await;
        assert_eq!(
            (status.state, status.stop_reason),
            (State::Ready, Some("disk-low"))
        );
        assert!(status.written_frames > 0);
        // Now there is no space from the start.
        let error = bench
            .start(frames(1), &Options::default())
            .await
            .unwrap_err();
        assert_eq!(
            (error.reason, bench.engine.state()),
            ("disk-space-low", State::Error)
        );
    }

    #[tokio::test]
    async fn a_lost_or_broken_camera_is_reported() {
        let bench = Bench::new(FakeCamera::default(), None);
        bench.preview().await.unwrap();
        bench.until_preview().await;
        bench.camera.connected.store(false, Relaxed);
        bench.engine.finished().await;
        assert_eq!(
            bench.engine.status().stop_reason,
            Some("camera-disconnected")
        );
        assert_eq!(
            bench.preview().await.unwrap_err().reason,
            "camera-disconnected"
        );

        let status = Bench::new(
            FakeCamera {
                broken: true,
                ..FakeCamera::default()
            },
            None,
        )
        .record(frames(1))
        .await;
        assert_eq!(
            (status.state, status.stop_reason),
            (State::Error, Some("camera-error"))
        );
        assert_eq!(
            status.error.as_deref(),
            Some("rejected before the first frame")
        );
        assert_eq!((status.path, status.file), (None, None), "no file was made");
    }

    #[tokio::test]
    async fn the_information_beside_the_video_is_true() {
        for temperature in [Some(-12.5), None] {
            let bench = Bench::new(
                FakeCamera {
                    temperature,
                    ..FakeCamera::default()
                },
                None,
            );
            let request = RecordingRequest {
                target: "Moon".into(),
                filter: "IR".into(),
                ..frames(3)
            };
            let status = bench.record(request).await;
            assert_eq!(status.sidecar_error, None);
            let path = status.path.unwrap();
            let facts: Value =
                serde_json::from_slice(&fs::read(path.with_extension("json")).unwrap()).unwrap();
            let text = fs::read_to_string(path.with_extension("txt")).unwrap();
            assert_eq!(
                (&facts["target"], &facts["filter"]),
                (&"Moon".into(), &"IR".into())
            );
            assert_eq!(facts["timestampsInVideo"], true);
            assert!(text.contains("Target=Moon\n") && text.contains("Recorded frames=3\n"));
            let times = SerReader::open(&path).unwrap().times();
            let ticks = |name: &str| {
                let time: jiff::Timestamp = facts[name].as_str().unwrap().parse().unwrap();
                621_355_968_000_000_000 + u64::try_from(time.as_nanosecond() / 100).unwrap()
            };
            assert_eq!(
                (ticks("firstFrameUtc"), ticks("lastFrameUtc")),
                (times[0], times[2])
            );
            let fps = 2e7 / (times[2] - times[0]) as f64;
            assert!((facts["recordedFps"].as_f64().unwrap() - fps).abs() < 0.01 * fps);
            let sensor = &facts["sensorTemperature"];
            assert_eq!(sensor["start"].as_f64(), temperature);
            assert_eq!(
                sensor["end"].as_f64(),
                temperature.map(|start| start + bench.camera.calls.load(Relaxed) as f64)
            );
            assert_eq!(sensor["samples"], if temperature.is_some() { 2 } else { 0 });
            assert!(text.contains(if temperature.is_some() {
                "start (C)=-12.5"
            } else {
                "start (C)=Unavailable"
            }));
        }
    }

    #[tokio::test]
    async fn a_removed_drive_is_replaced_by_the_default_folder() {
        let bench = Bench::new(FakeCamera::default(), None);
        let removed = bench.folder.join("stick");
        let options = Options {
            output_folder: removed.to_str().unwrap().to_owned(),
            ..Options::default()
        };
        bench.start(frames(2), &options).await.unwrap();
        bench.engine.finished().await;
        let status = bench.engine.status();
        assert_eq!(
            status.path.unwrap().parent().unwrap(),
            bench.folder.join("default")
        );
        assert_eq!(status.output.unwrap().fallback, Some("missing"));
        assert!(!removed.exists());
        // The drive is back: a picture goes there.
        fs::create_dir(&removed).unwrap();
        let picture = bench.engine.snapshot(&options, &[], "Moon").await.unwrap();
        assert_eq!(picture.parent().unwrap(), removed);
        assert!(fs::read(picture).unwrap().starts_with(b"\x89PNG"));
    }

    #[tokio::test]
    async fn every_preview_is_announced() {
        let bench = Bench::new(FakeCamera::default(), None);
        let options = Options {
            preview_fps: 15,
            ..Options::default()
        };
        let settings = CaptureSettings::default();
        bench
            .engine
            .start_preview(&bench.source(), settings, &options, &Computer::default())
            .await
            .unwrap();
        let (mut changes, mut seen) = (bench.engine.changes(), std::collections::HashSet::new());
        let watch = async {
            while changes.changed().await.is_ok() {
                seen.insert(bench.engine.status().preview_sequence);
            }
        };
        let _ = tokio::time::timeout(Duration::from_millis(900), watch).await;
        bench.engine.stop("manual").await;
        assert!(seen.len() >= 5, "{seen:?}");
    }

    #[tokio::test]
    async fn a_busy_focus_analysis_does_not_hinder_a_recording() {
        let (tap, taken) = tap();
        tap.fps.store(30, Relaxed);
        let engine = Engine::build(tap, |_| Ok(u64::MAX), None);
        let bench = Bench {
            engine,
            ..Bench::new(FakeCamera::default(), None)
        };
        let status = bench.record(frames(100)).await;
        assert_eq!((status.written_frames, status.dropped_frames), (100, 0));
        assert_eq!(taken.try_iter().count(), 1, "nobody took the first frame");
    }
}
